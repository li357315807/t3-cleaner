//! 扫描各个智能体的数据目录，列出待清理的记录。扫描只读取，不改动任何文件。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use crate::{pb, t3};

/// 支持的智能体。
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub enum Agent {
    Claude,
    Codex,
    Pi,
    Antigravity,
}

impl Agent {
    pub fn name(self) -> &'static str {
        match self {
            Agent::Claude => "Claude",
            Agent::Codex => "Codex",
            Agent::Pi => "Pi",
            Agent::Antigravity => "Antigravity",
        }
    }
}

/// 对一条记录执行的处理。
#[derive(Clone, Debug)]
pub enum Action {
    /// 永久删除整个文件或目录。
    Delete,
    /// 删除 jsonl 文件中某个字段的值在 `ids` 里的行。
    JsonlLines { key: &'static str, ids: Vec<String> },
    /// 删除 sqlite 表中某些列的值在 `ids` 里的行。
    SqliteRows { table: String, cols: Vec<String>, ids: Vec<String> },
    /// 删除 protobuf 摘要文件中属于 `ids` 中会话的记录。
    Jetbox { ids: Vec<String> },
}

/// 一条待清理的记录。
#[derive(Clone, Debug)]
pub struct Item {
    pub agent: Agent,
    pub kind: &'static str,
    /// 文件、目录，或要改写的文件的路径。
    pub path: PathBuf,
    /// 所属智能体的数据目录，用于限制清理范围。
    pub root: PathBuf,
    pub action: Action,
    /// 在这项记录中实际匹配的原生会话。
    pub native_ids: Vec<String>,
    pub size: u64,
    /// 按行（条）计数的记录数量。
    pub lines: usize,
}

impl Item {
    fn deleted(agent: Agent, kind: &'static str, path: PathBuf, root: &Path, native_ids: Vec<String>) -> Item {
        let size = path_size(&path);
        Item { agent, kind, path, root: root.to_path_buf(), action: Action::Delete, native_ids, size, lines: 0 }
    }

    fn counted(agent: Agent, kind: &'static str, path: PathBuf, root: &Path, action: Action, matches: Matches) -> Item {
        Item { agent, kind, path, root: root.to_path_buf(), action, native_ids: matches.ids.into_iter().collect(), size: 0, lines: matches.lines }
    }

    /// 用于分组和界面上区分的键。
    pub fn group(&self) -> (Agent, &'static str) {
        (self.agent, self.kind)
    }
}

/// 各个数据目录的位置。
#[derive(Clone, Debug)]
pub struct Roots {
    pub t3_db: PathBuf,
    pub claude: PathBuf,
    pub codex: PathBuf,
    pub pi: PathBuf,
    /// T3 托管的 Antigravity 数据目录。
    pub antigravity: PathBuf,
    /// 未托管时 Antigravity CLI 自己的数据目录，即 `~/.gemini`。
    pub antigravity_user: PathBuf,
}

impl Roots {
    /// 这台机器上默认的位置。
    pub fn standard() -> Result<Roots, String> {
        let home = std::env::home_dir().ok_or("找不到用户目录")?;
        Ok(Roots {
            t3_db: home.join(".t3").join("userdata").join("statev2.sqlite"),
            claude: home.join(".claude"),
            codex: home.join(".codex"),
            pi: home.join(".pi").join("agent"),
            antigravity: home.join(".t3").join("userdata").join("providers").join("antigravity"),
            antigravity_user: home.join(".gemini"),
        })
    }
}

/// 一次扫描的结果。
#[derive(Debug)]
pub struct Plan {
    /// T3 中已删除的会话数。
    pub deleted: usize,
    /// 其父会话已删除、自身在 T3 中仍未删除的子会话数。
    pub orphans: usize,
    /// 是否把孤儿子会话计入。
    pub with_orphans: bool,
    /// 本工具不支持的智能体的原生会话数。
    pub unsupported: usize,
    /// 跳过某些记录的原因。
    pub notes: Vec<String>,
    pub items: Vec<Item>,
    /// T3 会话 ID -> T3 里的标题。
    pub titles: BTreeMap<String, Option<String>>,
    /// 原生会话在各智能体里的标题，预览时优先显示这些，而不是 T3 里已删除会话的标题。
    pub native_titles: BTreeMap<Agent, BTreeMap<String, String>>,
    pub native_threads: BTreeMap<Agent, IdMap>,
}

/// 原生会话 ID -> 使用它的 T3 会话。
type IdMap = BTreeMap<String, HashSet<String>>;

#[derive(Default)]
struct Matches {
    lines: usize,
    ids: HashSet<String>,
}

fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

fn has_extension(path: &Path, extension: &str) -> bool {
    path.extension().is_some_and(|e| e.to_string_lossy() == extension)
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|window| window == needle)
}

/// 把一行文字截短，供标题显示。
fn shorten(line: &str, max: usize) -> String {
    let mut title: String = line.chars().take(max).collect();
    if line.chars().count() > max {
        title.push('…');
    }
    title
}

/// 取第一行非空文字作为标题。
fn clip(text: &str, max: usize) -> Option<String> {
    text.lines().map(str::trim).find(|line| !line.is_empty()).map(|line| shorten(line, max))
}

/// 去掉技能调用包装的说明文字，只留下用户真正输入的内容。
fn without_skill_bridge(text: &str) -> String {
    let (open, close) = ("<skill-bridge>", "</skill-bridge>");
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(open) {
        out.push_str(&rest[..start]);
        let Some(end) = rest[start..].find(close) else { return out };
        rest = &rest[start + end + close.len()..];
    }
    out.push_str(rest);
    out
}

/// 用户输入的第一行文字，作为没有标题时的备选。
fn one_line(text: &str, max: usize) -> Option<String> {
    let text = without_skill_bridge(text);
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('<'))
        .map(|line| shorten(line, max))
}

/// 一条消息里的纯文本。
fn message_text(value: &Value, max: usize) -> Option<String> {
    match &value["message"]["content"] {
        Value::String(text) => one_line(text, max),
        Value::Array(parts) => {
            let text: Vec<&str> = parts.iter().filter_map(|part| part["text"].as_str()).collect();
            one_line(&text.join("\n"), max)
        }
        _ => None,
    }
}

fn text_field(value: &Value, key: &str, max: usize) -> Option<String> {
    value.get(key).and_then(Value::as_str).and_then(|text| clip(text, max))
}

fn entries(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = match fs::read_dir(dir) {
        Ok(list) => list.flatten().map(|e| e.path()).collect(),
        Err(_) => Vec::new(),
    };
    out.sort();
    out
}

/// 逐个访问目录下的文件，最多进入 `depth` 层子目录。
fn walk(dir: &Path, depth: u32, visit: &mut impl FnMut(&Path)) {
    for path in entries(dir) {
        if path.is_dir() {
            if depth > 0 {
                walk(&path, depth - 1, visit);
            }
        } else {
            visit(&path);
        }
    }
}

/// 文件的大小，或目录内全部文件的大小。
pub fn path_size(path: &Path) -> u64 {
    if path.is_file() {
        return fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    }
    let mut total = 0;
    walk(path, u32::MAX, &mut |f| total += fs::metadata(f).map(|m| m.len()).unwrap_or(0));
    total
}

/// 只读打开智能体的数据库，并且不在它旁边创建任何文件。
///
/// 普通的只读连接也可能在数据库旁创建 `-wal` / `-shm` 文件。这里告诉 sqlite 文件不会被改动，
/// 于是它只读取数据库文件本身。代价是还在预写日志里、尚未合并进数据库文件的内容不会被看到，
/// 因此智能体运行期间扫描出的记录可能偏少，而不会偏多。
pub(crate) fn open_immutable(path: &Path) -> rusqlite::Result<Connection> {
    let uri = format!("file:{}?immutable=1", path.display());
    Connection::open_with_flags(uri, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI)
}

/// 打开数据库并读出它的表。优先用只读连接。
///
/// 只读连接有时读不了处于 WAL 模式的数据库（例如共享内存索引需要重建时，而只读连接无权重建），
/// 这时改用普通连接重试。无论哪种方式，这里都只读取，不写入任何内容。
pub(crate) fn open_readable(path: &Path) -> rusqlite::Result<Connection> {
    let try_open = |flags| -> rusqlite::Result<Connection> {
        let con = Connection::open_with_flags(path, flags)?;
        con.busy_timeout(Duration::from_secs(5))?;
        table_names(&con)?;
        Ok(con)
    };
    match try_open(OpenFlags::SQLITE_OPEN_READ_ONLY) {
        Ok(con) => Ok(con),
        Err(_) => try_open(OpenFlags::SQLITE_OPEN_READ_WRITE),
    }
}

fn table_names(con: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut stmt = con.prepare("select name from sqlite_master where type='table'")?;
    let names = stmt.query_map([], |row| row.get::<_, String>(0))?;
    names.collect()
}

fn column_names(con: &Connection, table: &str) -> rusqlite::Result<Vec<String>> {
    let mut stmt = con.prepare(&format!("pragma table_info(\"{table}\")"))?;
    let names = stmt.query_map([], |row| row.get::<_, String>(1))?;
    names.collect()
}

/// 名称里带有 thread、session 或名为 id 的列，用来查找引用了某个会话的行。
fn ref_columns(con: &Connection, table: &str) -> rusqlite::Result<Vec<String>> {
    Ok(column_names(con, table)?
        .into_iter()
        .filter(|c| c.to_ascii_lowercase().contains("thread") || c.to_ascii_lowercase().contains("session") || c == "id")
        .collect())
}

pub(crate) fn where_in(cols: &[String], ids: &[String]) -> (String, Vec<String>) {
    let marks = vec!["?"; ids.len()].join(",");
    let sql = cols.iter().map(|c| format!("\"{c}\" in ({marks})")).collect::<Vec<_>>().join(" or ");
    let params: Vec<String> = cols.iter().flat_map(|_| ids.iter().cloned()).collect();
    (sql, params)
}

fn matching_rows(con: &Connection, table: &str, cols: &[String], ids: &[String]) -> rusqlite::Result<Matches> {
    let mut matches = Matches::default();
    let columns = cols.iter().map(|col| format!("\"{col}\"")).collect::<Vec<_>>().join(", ");
    let known: HashSet<&str> = ids.iter().map(String::as_str).collect();
    for chunk in ids.chunks(400) {
        let (sql, params) = where_in(cols, chunk);
        let mut stmt = con.prepare(&format!("select {columns} from \"{table}\" where {sql}"))?;
        let mut rows = stmt.query(rusqlite::params_from_iter(params))?;
        while let Some(row) = rows.next()? {
            matches.lines += 1;
            for col in 0..cols.len() {
                if let Ok(id) = row.get_ref(col)?.as_str() {
                    if known.contains(id) {
                        matches.ids.insert(id.to_owned());
                    }
                }
            }
        }
    }
    Ok(matches)
}

/// 执行返回两列文字的查询。
fn pairs(con: &Connection, sql: &str) -> rusqlite::Result<Vec<(String, String)>> {
    let mut stmt = con.prepare(sql)?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    rows.collect()
}

fn jsonl_matches(path: &Path, key: &str, ids: &IdMap) -> Matches {
    let mut matches = Matches::default();
    let Ok(file) = File::open(path) else { return matches };
    for line in BufReader::new(file).split(b'\n') {
        let Ok(line) = line else { break };
        let Ok(value) = serde_json::from_slice::<Value>(&line) else { continue };
        if let Some(id) = value.get(key).and_then(Value::as_str).filter(|id| ids.contains_key(*id)) {
            matches.lines += 1;
            matches.ids.insert(id.to_owned());
        }
    }
    matches
}

fn agent_of(driver: &str) -> Option<Agent> {
    match driver {
        "claudeAgent" => Some(Agent::Claude),
        "codex" => Some(Agent::Codex),
        "pi" => Some(Agent::Pi),
        "antigravity" => Some(Agent::Antigravity),
        _ => None,
    }
}

/// 扫描并生成清理清单。
pub fn build(roots: &Roots, include_orphans: bool) -> Result<Plan, String> {
    let t3 = t3::load(&roots.t3_db)?;
    let deleted: HashSet<String> = t3.threads.iter().filter(|t| t.deleted).map(|t| t.id.clone()).collect();
    let mut selected = deleted.clone();
    let mut orphans = 0;
    for thread in &t3.threads {
        let child_of_deleted = |parent: &Option<String>| parent.as_ref().is_some_and(|p| deleted.contains(p));
        if !thread.deleted && (child_of_deleted(&thread.parent) || child_of_deleted(&thread.root)) {
            orphans += 1;
            if include_orphans {
                selected.insert(thread.id.clone());
            }
        }
    }

    // 原生会话 ID -> 使用它的 T3 会话。被范围之外的未删除会话共用的不能删。
    let mut owners: HashMap<&str, Vec<&str>> = HashMap::new();
    for native in &t3.natives {
        owners.entry(native.native_id.as_str()).or_default().push(native.thread.as_str());
    }
    let mut ids: BTreeMap<Agent, IdMap> = BTreeMap::new();
    let mut plan = Plan {
        deleted: deleted.len(),
        orphans,
        with_orphans: include_orphans,
        unsupported: 0,
        notes: Vec::new(),
        items: Vec::new(),
        titles: t3.threads.iter().filter(|thread| selected.contains(&thread.id))
            .map(|thread| (thread.id.clone(), thread.title.clone())).collect(),
        native_titles: BTreeMap::new(),
        native_threads: BTreeMap::new(),
    };
    let mut native_titles: BTreeMap<Agent, BTreeMap<String, String>> = BTreeMap::new();
    for native in &t3.natives {
        if !selected.contains(&native.thread) {
            continue;
        }
        let Some(agent) = agent_of(&native.driver) else {
            plan.unsupported += 1;
            continue;
        };
        let shared = owners[native.native_id.as_str()].iter().any(|t| !selected.contains(*t));
        let id = native.native_id.chars().take(50).collect::<String>();
        if shared {
            plan.notes.push(format!("跳过 {} 会话 {id}：仍被未删除的 T3 会话使用", native.driver));
        } else if native.status == "active" {
            plan.notes.push(format!("跳过 {} 会话 {id}：该智能体会话仍在运行", native.driver));
        } else {
            ids.entry(agent).or_default().entry(native.native_id.clone()).or_default().insert(native.thread.clone());
        }
    }
    // 子会话、子线程的查找不能越过这些原生会话。
    let protected: HashSet<String> =
        owners.iter().filter(|(_, o)| o.iter().any(|t| !selected.contains(*t))).map(|(id, _)| id.to_string()).collect();

    if let Some(map) = ids.get_mut(&Agent::Claude) {
        scan_claude(&roots.claude, map, native_titles.entry(Agent::Claude).or_default(), &mut plan.items);
    }
    if let Some(map) = ids.get_mut(&Agent::Codex) {
        scan_codex(
            &roots.codex,
            map,
            native_titles.entry(Agent::Codex).or_default(),
            &mut plan.items,
            &mut plan.notes,
        );
    }
    if let Some(map) = ids.get_mut(&Agent::Pi) {
        scan_pi(&roots.pi, map, native_titles.entry(Agent::Pi).or_default(), &mut plan.items);
    }
    if let Some(map) = ids.get_mut(&Agent::Antigravity) {
        scan_antigravity(
            &[&roots.antigravity, &roots.antigravity_user],
            map,
            native_titles.entry(Agent::Antigravity).or_default(),
            &protected,
            &mut plan.items,
            &mut plan.notes,
        );
    }
    plan.native_threads = ids;
    plan.native_titles = native_titles;
    Ok(plan)
}

// ---------- Claude ----------

/// 从会话转录里读 Claude 自己记的标题：自定义标题、智能体名称，最后才是第一句用户输入。
fn claude_title(path: &Path) -> Option<String> {
    let file = File::open(path).ok()?;
    let (mut custom, mut agent, mut summary, mut user) = (None, None, None, None);
    for line in BufReader::new(file).split(b'\n') {
        let Ok(line) = line else { break };
        // 只解析可能带标题的行，避免逐行解析体积很大的对话内容。
        let interesting = ["custom-title", "agent-name", "\"summary\"", "\"type\":\"user\""]
            .iter()
            .any(|needle| contains(&line, needle.as_bytes()));
        if !interesting {
            continue;
        }
        let Ok(value) = serde_json::from_slice::<Value>(&line) else { continue };
        match value["type"].as_str() {
            Some("custom-title") => {
                if let Some(title) = text_field(&value, "customTitle", 80) {
                    custom = Some(title);
                }
            }
            Some("agent-name") => agent = agent.or_else(|| text_field(&value, "agentName", 80)),
            Some("summary") => summary = summary.or_else(|| text_field(&value, "summary", 80)),
            Some("user") => user = user.or_else(|| message_text(&value, 60)),
            _ => {}
        }
    }
    custom.or(agent).or(summary).or(user)
}

fn claude_titles(projects: &Path, ids: &IdMap, titles: &mut BTreeMap<String, String>) {
    let projects = entries(projects);
    for id in ids.keys() {
        let Some(path) = projects.iter().map(|project| project.join(format!("{id}.jsonl"))).find(|path| path.is_file())
        else {
            continue;
        };
        if let Some(title) = claude_title(&path) {
            titles.insert(id.clone(), title);
        }
    }
}

fn scan_claude(root: &Path, ids: &IdMap, titles: &mut BTreeMap<String, String>, items: &mut Vec<Item>) {
    let projects = root.join("projects");
    claude_titles(&projects, ids, titles);
    // 以会话 ID 命名的目录：里面有子智能体的转录，整个目录一起处理。
    let mut session_dirs: Vec<PathBuf> = Vec::new();
    for project in entries(&projects) {
        for dir in entries(&project) {
            let id = file_name(&dir);
            if dir.is_dir() && ids.contains_key(&id) {
                session_dirs.push(dir.clone());
                items.push(Item::deleted(Agent::Claude, "子智能体转录目录", dir, root, vec![id]));
            }
        }
    }
    walk(&projects, 4, &mut |path| {
        let name = file_name(path);
        let Some(id) = ids.keys().find(|id| name.contains(id.as_str())) else { return };
        if session_dirs.iter().any(|dir| path.starts_with(dir)) || !has_extension(path, "jsonl") {
            return;
        }
        let kind = if path.file_stem().is_some_and(|stem| stem == id.as_str()) { "会话转录" } else { "子智能体转录" };
        items.push(Item::deleted(Agent::Claude, kind, path.to_path_buf(), root, vec![id.clone()]));
    });

    for (sub, kind) in [("session-env", "session-env 目录"), ("file-history", "file-history 目录"), ("tasks", "tasks 目录")] {
        for id in ids.keys() {
            let path = root.join(sub).join(id);
            if path.exists() {
                items.push(Item::deleted(Agent::Claude, kind, path, root, vec![id.clone()]));
            }
        }
    }
    for id in ids.keys() {
        let path = root.join("debug").join(format!("{id}.txt"));
        if path.is_file() {
            items.push(Item::deleted(Agent::Claude, "debug 日志", path, root, vec![id.clone()]));
        }
    }
    for path in entries(&root.join("todos")) {
        let name = file_name(&path);
        let matched: Vec<_> = ids.keys()
            .filter(|id| name == format!("{id}.json") || name.starts_with(&format!("{id}-agent-")))
            .cloned().collect();
        if path.is_file() && !matched.is_empty() {
            items.push(Item::deleted(Agent::Claude, "待办列表", path, root, matched));
        }
    }
    let history = root.join("history.jsonl");
    if history.is_file() {
        let matches = jsonl_matches(&history, "sessionId", ids);
        if matches.lines > 0 {
            let action = Action::JsonlLines { key: "sessionId", ids: ids.keys().cloned().collect() };
            items.push(Item::counted(Agent::Claude, "history.jsonl 中的行", history, root, action, matches));
        }
    }
}

// ---------- Codex ----------

/// 返回 {父线程: [子线程]}。
fn codex_children(state: Option<&Path>) -> HashMap<String, Vec<String>> {
    let mut children: HashMap<String, Vec<String>> = HashMap::new();
    let Some(state) = state else { return children };
    let Ok(con) = open_immutable(state) else { return children };
    let Ok(tables) = table_names(&con) else { return children };
    if tables.iter().any(|t| t == "thread_spawn_edges") {
        if let Ok(edges) = pairs(&con, "select parent_thread_id, child_thread_id from thread_spawn_edges") {
            for (parent, child) in edges {
                children.entry(parent).or_default().push(child);
            }
        }
    }
    if let Ok(cols) = column_names(&con, "threads") {
        if cols.iter().any(|c| c == "source") && cols.iter().any(|c| c == "attached_thread_parent_id") {
            let query = con.prepare("select id, source, attached_thread_parent_id from threads").and_then(|mut s| {
                s.query_map([], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, Option<String>>(2)?))
                })
                .map(|rows| rows.flatten().collect::<Vec<_>>())
            });
            if let Ok(rows) = query {
                for (child, source, attached) in rows {
                    let spawned = source
                        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                        .and_then(|v| v["subagent"]["thread_spawn"]["parent_thread_id"].as_str().map(str::to_owned));
                    if let Some(parent) = spawned.or(attached) {
                        children.entry(parent).or_default().push(child);
                    }
                }
            }
        }
    }
    children
}

/// 从 Codex 的线程表里读出各会话的标题。
fn codex_titles(state: Option<&Path>, ids: &IdMap, titles: &mut BTreeMap<String, String>) {
    let Some(state) = state else { return };
    let Ok(con) = open_immutable(state) else { return };
    let cols = column_names(&con, "threads").unwrap_or_default();
    if !cols.iter().any(|col| col == "id") {
        return;
    }
    let wanted: Vec<&str> = ["title", "name", "preview", "first_user_message"]
        .into_iter()
        .filter(|name| cols.iter().any(|col| col == name))
        .collect();
    if wanted.is_empty() {
        return;
    }
    let (where_sql, params) = where_in(&["id".to_owned()], &ids.keys().cloned().collect::<Vec<_>>());
    let columns: Vec<String> = wanted.iter().map(|col| format!("\"{col}\"")).collect();
    let sql = format!("select id, {} from threads where {where_sql}", columns.join(", "));
    let Ok(mut stmt) = con.prepare(&sql) else { return };
    let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(params), |row| {
        let id: String = row.get(0)?;
        let values: Vec<Option<String>> = (0..wanted.len()).map(|index| row.get(index + 1)).collect::<Result<_, _>>()?;
        Ok((id, values))
    }) else {
        return;
    };
    for (id, values) in rows.flatten() {
        if let Some(title) = values.iter().flatten().find_map(|text| clip(text, 60)) {
            titles.insert(id, title);
        }
    }
}

fn scan_codex(
    root: &Path,
    ids: &mut IdMap,
    titles: &mut BTreeMap<String, String>,
    items: &mut Vec<Item>,
    notes: &mut Vec<String>,
) {
    // 逐层向下找出子线程。
    let state = entries(root).into_iter().filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("state_") && n.to_string_lossy().ends_with(".sqlite"))).last();
    codex_titles(state.as_deref(), ids, titles);
    let children = codex_children(state.as_deref());
    let mut frontier: Vec<String> = ids.keys().cloned().collect();
    while let Some(parent) = frontier.pop() {
        for child in children.get(&parent).into_iter().flatten() {
            if !ids.contains_key(child) {
                ids.insert(child.clone(), ids[&parent].clone());
                frontier.push(child.clone());
            }
        }
    }

    for sub in ["sessions", "archived_sessions"] {
        walk(&root.join(sub), 5, &mut |path| {
            let name = file_name(path);
            let matched: Vec<_> = ids.keys().filter(|id| name.contains(id.as_str())).cloned().collect();
            if !matched.is_empty() {
                items.push(Item::deleted(Agent::Codex, "rollout 文件", path.to_path_buf(), root, matched));
            }
        });
    }

    for db in entries(root) {
        if !has_extension(&db, "sqlite") {
            continue;
        }
        let con = match open_immutable(&db) {
            Ok(con) => con,
            Err(error) => {
                notes.push(format!("无法读取 {}：{error}", db.display()));
                continue;
            }
        };
        let Ok(tables) = table_names(&con) else {
            notes.push(format!("无法读取 {} 中的表", db.display()));
            continue;
        };
        for table in tables {
            // Codex 的 rollout 迁移扫描游标不是会话记录。
            if table == "rollout_migration_state" || table.starts_with("sqlite_") || table.starts_with("_sqlx") {
                continue;
            }
            let Ok(cols) = ref_columns(&con, &table) else { continue };
            if cols.is_empty() {
                continue;
            }
            if let Ok(matches) = matching_rows(&con, &table, &cols, &ids.keys().cloned().collect::<Vec<_>>()) {
                if matches.lines > 0 {
                    let action = Action::SqliteRows { table: table.clone(), cols, ids: ids.keys().cloned().collect() };
                    items.push(Item::counted(Agent::Codex, "sqlite 行", db.clone(), root, action, matches));
                }
            }
        }
    }

    for (name, key, kind) in [
        ("session_index.jsonl", "id", "session_index.jsonl 中的行"),
        ("history.jsonl", "session_id", "history.jsonl 中的行"),
    ] {
        let path = root.join(name);
        if path.is_file() {
            let matches = jsonl_matches(&path, key, ids);
            if matches.lines > 0 {
                let action = Action::JsonlLines { key, ids: ids.keys().cloned().collect() };
                items.push(Item::counted(Agent::Codex, kind, path, root, action, matches));
            }
        }
    }
}

// ---------- Pi ----------

/// Pi 的会话文件没有标题字段，用第一句用户输入代替。
fn pi_title(path: &Path) -> Option<String> {
    let file = File::open(path).ok()?;
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    for _ in 0..200 {
        line.clear();
        if reader.read_until(b'\n', &mut line).ok()? == 0 {
            break;
        }
        let Ok(value) = serde_json::from_slice::<Value>(&line) else { continue };
        if value["type"].as_str() == Some("message") && value["message"]["role"].as_str() == Some("user") {
            if let Some(title) = message_text(&value, 60) {
                return Some(title);
            }
        }
    }
    None
}

fn scan_pi(root: &Path, ids: &IdMap, titles: &mut BTreeMap<String, String>, items: &mut Vec<Item>) {
    // T3 把 Pi 的原生会话记成会话文件的完整路径。
    let natives: Vec<PathBuf> = ids.keys().map(PathBuf::from).collect();
    let names: HashSet<String> = natives.iter().map(|p| file_name(p)).collect();
    for id in ids.keys() {
        let path = PathBuf::from(id);
        if path.is_file() {
            if let Some(title) = pi_title(&path) {
                titles.insert(id.clone(), title);
            }
            items.push(Item::deleted(Agent::Pi, "会话文件", path, root, vec![id.clone()]));
        }
    }
    // 文件头里提到目标会话的其他文件，多半是子会话。Pi 的会话 ID 可能带着路径，
    // 所以同时用文件名和末尾的 UUID 去匹配。
    let tokens: Vec<_> = ids.keys()
        .filter_map(|id| Path::new(id).file_stem().map(|s| (id, s.to_string_lossy().into_owned())))
        .flat_map(|(id, stem)| {
            let tail: String = stem.chars().rev().take(36).collect::<Vec<_>>().into_iter().rev().collect();
            [(id, stem), (id, tail)]
        })
        .filter(|(_, token)| token.len() >= 8)
        .collect();
    walk(&root.join("sessions"), 4, &mut |path| {
        if !has_extension(path, "jsonl") || names.contains(&file_name(path)) {
            return;
        }
        let Ok(mut reader) = File::open(path).map(BufReader::new) else { return };
        let mut head = Vec::new();
        if reader.read_until(b'\n', &mut head).is_err() {
            return;
        }
        let head = String::from_utf8_lossy(&head);
        let matched: Vec<_> = tokens.iter().filter(|(_, token)| head.contains(token.as_str()))
            .map(|(id, _)| (*id).clone()).collect();
        if !matched.is_empty() {
            items.push(Item::deleted(Agent::Pi, "会话文件", path.to_path_buf(), root, matched));
        }
    });
}

// ---------- Antigravity ----------

const ANTIGRAVITY_APP_DIRS: [&str; 2] = ["antigravity-acp", "antigravity-cli"];

/// 一个数据根下的 Antigravity 应用目录。
///
/// T3 托管时是 `<根>/<实例>/antigravity-acp`。CLI 自己放数据时，根就是 `~/.gemini`，
/// 应用目录直接在根下，ACP 模式为 `antigravity-acp`，命令行模式为 `antigravity-cli`。
fn antigravity_bases(root: &Path) -> Vec<PathBuf> {
    let mut bases = Vec::new();
    if root.file_name().is_some_and(|name| ANTIGRAVITY_APP_DIRS.contains(&name.to_str().unwrap_or("")))
        && root.is_dir()
    {
        bases.push(root.to_path_buf());
        return bases;
    }
    let mut consider = |dir: &Path| {
        for name in ANTIGRAVITY_APP_DIRS {
            let base = dir.join(name);
            if base.is_dir() {
                bases.push(base);
            }
        }
    };
    consider(root);
    for child in entries(root) {
        consider(&child);
    }
    bases
}

/// 从各应用目录的 conversation_summaries.db 读出 {父会话: [子会话]}。
fn antigravity_children(bases: &[PathBuf]) -> HashMap<String, Vec<String>> {
    let mut children: HashMap<String, Vec<String>> = HashMap::new();
    for db in bases.iter().map(|base| base.join("conversation_summaries.db")) {
        let Ok(con) = open_immutable(&db) else { continue };
        if let Ok(rows) = pairs(&con, "select conversation_id, parent_conversation_id from conversation_summaries where parent_conversation_id != ''") {
            for (child, parent) in rows {
                children.entry(parent).or_default().push(child);
            }
        }
    }
    children
}

/// 会话摘要表里的标题。
fn antigravity_titles(con: &Connection, ids: &[String], titles: &mut BTreeMap<String, String>) {
    let cols = column_names(con, "conversation_summaries").unwrap_or_default();
    let wanted: Vec<&str> = ["title", "preview"]
        .into_iter()
        .filter(|name| cols.iter().any(|col| col == name))
        .collect();
    if wanted.is_empty() || ids.is_empty() || !cols.iter().any(|col| col == "conversation_id") {
        return;
    }
    let (where_sql, params) = where_in(&["conversation_id".to_owned()], ids);
    let columns: Vec<String> = wanted.iter().map(|col| format!("\"{col}\"")).collect();
    let sql = format!("select conversation_id, {} from conversation_summaries where {where_sql}", columns.join(", "));
    let Ok(mut stmt) = con.prepare(&sql) else { return };
    let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(params), |row| {
        let id: String = row.get(0)?;
        let values: Vec<Option<String>> = (0..wanted.len()).map(|index| row.get(index + 1)).collect::<Result<_, _>>()?;
        Ok((id, values))
    }) else {
        return;
    };
    for (id, values) in rows.flatten() {
        if let Some(title) = values.iter().flatten().find_map(|text| clip(text, 60)) {
            titles.entry(id).or_insert(title);
        }
    }
}

fn scan_antigravity(
    roots: &[&Path],
    ids: &mut IdMap,
    titles: &mut BTreeMap<String, String>,
    protected: &HashSet<String>,
    items: &mut Vec<Item>,
    notes: &mut Vec<String>,
) {
    let mut seen = HashSet::new();
    let grouped: Vec<(&Path, Vec<PathBuf>)> = roots
        .iter()
        .map(|root| {
            let bases = antigravity_bases(root)
                .into_iter()
                .filter(|base| seen.insert(base.clone()))
                .collect();
            (*root, bases)
        })
        .collect();
    let bases: Vec<PathBuf> = grouped.iter().flat_map(|(_, bases)| bases.clone()).collect();
    let children = antigravity_children(&bases);
    let mut frontier: Vec<String> = ids.keys().cloned().collect();
    while let Some(parent) = frontier.pop() {
        for child in children.get(&parent).into_iter().flatten() {
            if !ids.contains_key(child) && !protected.contains(child) {
                ids.insert(child.clone(), ids[&parent].clone());
                frontier.push(child.clone());
            }
        }
    }

    let all: Vec<String> = ids.keys().cloned().collect();
    for (root, bases) in &grouped {
        for base in bases {
            for id in &all {
                let brain = base.join("brain").join(id);
                if brain.is_dir() {
                    items.push(Item::deleted(Agent::Antigravity, "brain 工件目录", brain, root, vec![id.clone()]));
                }
                for suffix in [".db", ".db-wal", ".db-shm"] {
                    let path = base.join("conversations").join(format!("{id}{suffix}"));
                    if path.is_file() {
                        items.push(Item::deleted(Agent::Antigravity, "会话记录库", path, root, vec![id.clone()]));
                    }
                }
                let path = base.join("annotations").join(format!("{id}.pbtxt"));
                if path.is_file() {
                    items.push(Item::deleted(Agent::Antigravity, "会话标注", path, root, vec![id.clone()]));
                }
            }

            let db = base.join("conversation_summaries.db");
            if db.is_file() && !all.is_empty() {
                match open_immutable(&db) {
                    Ok(con) => {
                        antigravity_titles(&con, &all, titles);
                        match matching_rows(&con, "conversation_summaries", &["conversation_id".to_owned()], &all) {
                            Ok(matches) if matches.lines > 0 => {
                                let action = Action::SqliteRows {
                                    table: "conversation_summaries".to_owned(),
                                    cols: vec!["conversation_id".to_owned()],
                                    ids: all.clone(),
                                };
                                items.push(Item::counted(Agent::Antigravity, "sqlite 行", db, root, action, matches));
                            }
                            Ok(_) => {}
                            Err(e) => notes.push(format!("无法读取 {}：{e}", db.display())),
                        }
                    }
                    Err(e) => notes.push(format!("无法读取 {}：{e}", db.display())),
                }
            }

            let pb_file = base.join("jetbox_summaries_proto.pb");
            if pb_file.is_file() && !all.is_empty() {
                match fs::read(&pb_file).ok().as_deref().and_then(pb::records) {
                    Some(records) => {
                        let mut matches = Matches::default();
                        for (_, id) in records.into_iter().filter(|(_, id)| ids.contains_key(id)) {
                            matches.lines += 1;
                            matches.ids.insert(id);
                        }
                        if matches.lines > 0 {
                            items.push(Item::counted(
                                Agent::Antigravity,
                                "jetbox 摘要记录",
                                pb_file,
                                root,
                                Action::Jetbox { ids: all.clone() },
                                matches,
                            ));
                        }
                    }
                    None => notes.push(format!("{} 的结构与预期不符，未处理", pb_file.display())),
                }
            }
        }
    }
}
