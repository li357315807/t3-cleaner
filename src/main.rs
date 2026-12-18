#![cfg_attr(windows, windows_subsystem = "windows")]

//! T3 Code 会话清理工具。
//!
//! 在 T3 Code 里删除会话后，各智能体（Claude、Codex、Pi、Antigravity）那边往往还留着
//! 这个会话的记录，包括会话中切换过的其他智能体，以及子智能体的记录。本工具把这些
//! 残留找出来并列出，确认后统一清理。T3 自己的数据库不会被改动。
//!
//! 直接运行会打开窗口。也可以在命令行使用：
//!
//! - `t3-cleaner --list`：只列出待清理的记录，不做改动
//! - `t3-cleaner --clean --yes`：直接清理
//! - `t3-cleaner --snapshot <目录>`：不开窗口，把界面渲染成图片

mod clean;
mod icons;
mod pb;
mod png;
mod scan;
mod t3;
mod window;

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};

use cpui::{App, BaseColor, Bitmap, Color, Context, IconName, Keymap, Locale, Offscreen, Options, Style, Theme, Ui};
use scan::{Agent, Item, Plan};

cpui::actions! {
    /// 快捷键对应的动作。
    enum Command {
        Rescan = "rescan",
    }
}

/// 左侧栏的页面。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Overview,
    Settings,
}

/// 分组列表的排列方式。
#[derive(Clone, Copy, PartialEq, Eq)]
enum GroupMode {
    Agent,
    Kind,
}

/// 概览页的衍生缓存，只在扫描结果或筛选/勾选/分组变化时重算。
#[derive(Default)]
struct OverviewCache {
    group_mode: Option<GroupMode>,
    agent_filter: Option<Option<Agent>>,
    pending_items: Vec<Item>,
    sessions: Vec<SessionEntry>,
    rows: Vec<RowGroup>,
    total: usize,
    size: u64,
    agents: usize,
}

/// 界面的状态。
struct Cleaner {
    roots: scan::Roots,
    include_orphans: bool,
    plan: Option<Plan>,
    error: Option<String>,
    /// 不参与清理的分组。
    excluded: HashSet<(Agent, &'static str)>,
    /// 展开显示明细的分组。
    expanded: HashSet<String>,
    /// 当前页面。
    page: Page,
    /// 分组方式。
    group_mode: GroupMode,
    /// 只看某个智能体；`None` 为全部。
    agent_filter: Option<Agent>,
    /// 上次扫描的时间，显示在底部状态条。
    scanned: String,
    /// 后台扫描结果的接收端。
    scan_rx: Option<Receiver<Result<Plan, String>>>,
    /// 已经拿到、等最短加载时间过去后再应用的结果。
    scan_result: Option<Result<Plan, String>>,
    /// 这次扫描开始的时间，用来保证加载动画至少显示一小段时间。
    scan_started: Option<std::time::Instant>,
    /// 是否正在扫描。
    scanning: bool,
    /// 后台清理结果的接收端。清理和扫描一样不占用界面线程。
    clean_rx: Option<Receiver<clean::Outcome>>,
    /// 启动后已经绘制的帧数，用来在开头几帧多绘制几次。
    frames: u32,
    clean_failures: Vec<String>,
    cache_dirty: bool,
    cache: OverviewCache,
}

impl Cleaner {
    /// 创建界面状态，并在当前线程完成第一次扫描。命令行和截图使用这个。
    fn new(roots: scan::Roots, include_orphans: bool) -> Cleaner {
        let mut cleaner = Cleaner::empty(roots, include_orphans);
        cleaner.rescan();
        cleaner
    }

    /// 创建界面状态，第一次扫描放到后台线程，窗口可以先显示加载动画。
    fn new_async(roots: scan::Roots, include_orphans: bool) -> Cleaner {
        let mut cleaner = Cleaner::empty(roots, include_orphans);
        cleaner.start_scan();
        cleaner
    }

    fn empty(roots: scan::Roots, include_orphans: bool) -> Cleaner {
        Cleaner {
            roots,
            include_orphans,
            plan: None,
            error: None,
            excluded: HashSet::new(),
            expanded: HashSet::new(),
            page: Page::Overview,
            group_mode: GroupMode::Agent,
            agent_filter: None,
            scanned: String::new(),
            scan_rx: None,
            scan_result: None,
            scan_started: None,
            scanning: false,
            clean_rx: None,
            frames: 0,
            clean_failures: Vec::new(),
            cache_dirty: true,
            cache: OverviewCache::default(),
        }
    }

    fn ensure_cache(&mut self) {
        let mode_changed = self.cache.group_mode != Some(self.group_mode);
        let filter_changed = self.cache.agent_filter != Some(self.agent_filter);
        if !self.cache_dirty && !mode_changed && !filter_changed {
            return;
        }
        let pending_items = self.pending();
        let (sessions, rows, total) = match &self.plan {
            Some(plan) => {
                let total = plan
                    .items
                    .iter()
                    .filter(|item| self.agent_filter.is_none_or(|agent| agent == item.agent))
                    .count();
                (
                    session_preview(plan, &pending_items),
                    row_groups(plan, self.group_mode, self.agent_filter),
                    total,
                )
            }
            None => (Vec::new(), Vec::new(), 0),
        };
        let size: u64 = pending_items.iter().map(|item| item.size).sum();
        let mut agent_set = HashSet::new();
        for item in &pending_items {
            agent_set.insert(item.agent);
        }
        self.cache = OverviewCache {
            group_mode: Some(self.group_mode),
            agent_filter: Some(self.agent_filter),
            pending_items,
            sessions,
            rows,
            total,
            size,
            agents: agent_set.len(),
        };
        self.cache_dirty = false;
    }

    /// 是否正在后台清理。
    fn cleaning(&self) -> bool {
        self.clean_rx.is_some()
    }

    /// 在后台线程重新扫描，界面继续绘制加载动画。
    fn start_scan(&mut self) {
        if self.scanning {
            return;
        }
        let roots = self.roots.clone();
        let include_orphans = self.include_orphans;
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(scan::build(&roots, include_orphans));
        });
        self.scan_rx = Some(receiver);
        self.scan_result = None;
        self.scan_started = Some(std::time::Instant::now());
        self.scanning = true;
        self.error = None;
    }

    /// 取回后台扫描的结果；还没完成时什么也不做。
    ///
    /// 扫描通常在一瞬间完成。为了不让人只看到界面闪一下，加载动画至少显示 450 毫秒。
    fn poll_scan(&mut self) {
        let Some(receiver) = &self.scan_rx else {
            return;
        };
        if self.scan_result.is_none() {
            match receiver.try_recv() {
                Ok(result) => self.scan_result = Some(result),
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {
                    self.scan_result = Some(Err("扫描没有完成，请重试。".to_string()));
                }
            }
        }
        let long_enough =
            self.scan_started.is_some_and(|started| started.elapsed().as_millis() >= 450);
        if !long_enough {
            return;
        }
        match self.scan_result.take() {
            Some(Ok(plan)) => {
                self.plan = Some(plan);
                self.cache_dirty = true;
                self.error = None;
                self.scanned = chrono::Local::now().format("%H:%M").to_string();
            }
            Some(Err(error)) => self.error = Some(error),
            None => {}
        }
        self.scan_rx = None;
        self.scan_started = None;
        self.scanning = false;
    }

    /// 在后台线程清理，界面继续响应。
    fn start_clean(&mut self) {
        if self.cleaning() {
            return;
        }
        let items = self.pending();
        let roots = self.roots.clone();
        let include_orphans = self.include_orphans;
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(clean::run_rechecked(&roots, include_orphans, items));
        });
        self.clean_rx = Some(receiver);
    }

    /// 取回后台清理的结果；还没完成时什么也不做。
    fn poll_clean(&mut self) -> Option<clean::Outcome> {
        let receiver = self.clean_rx.as_ref()?;
        match receiver.try_recv() {
            Ok(outcome) => {
                self.clean_rx = None;
                Some(outcome)
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                self.clean_rx = None;
                let mut outcome = clean::Outcome::default();
                outcome.failures.push("清理没有完成，请重试。".to_string());
                Some(outcome)
            }
        }
    }

    /// 在当前线程扫描，快照和测试使用。
    fn rescan(&mut self) {
        match scan::build(&self.roots, self.include_orphans) {
            Ok(plan) => {
                self.plan = Some(plan);
                self.cache_dirty = true;
                self.error = None;
                self.scanned = chrono::Local::now().format("%H:%M").to_string();
            }
            Err(error) => self.error = Some(error),
        }
    }

    /// 当前会参与清理的记录。智能体筛选也决定清理范围。
    fn pending(&self) -> Vec<Item> {
        match &self.plan {
            Some(plan) => plan
                .items
                .iter()
                .filter(|item| !self.excluded.contains(&item.group()))
                .filter(|item| self.agent_filter.is_none_or(|agent| agent == item.agent))
                .cloned()
                .collect(),
            None => Vec::new(),
        }
    }

    /// 所有智能体下会参与清理的记录数，不受筛选影响。
    fn pending_all(&self) -> usize {
        match &self.plan {
            Some(plan) => plan.items.iter().filter(|item| !self.excluded.contains(&item.group())).count(),
            None => 0,
        }
    }

    /// 某个智能体下会参与清理的记录数。
    fn pending_for(&self, agent: Agent) -> usize {
        match &self.plan {
            Some(plan) => plan
                .items
                .iter()
                .filter(|item| item.agent == agent && !self.excluded.contains(&item.group()))
                .count(),
            None => 0,
        }
    }
}

/// 预览里的一条会话：某个智能体侧的会话，以及这个智能体自己记的标题。
struct SessionEntry {
    agent: Agent,
    /// 原生会话 ID。
    id: String,
    /// 优先用智能体侧的标题；智能体没有标题时才退回 T3 里的标题。
    title: String,
    /// T3 里这条会话的标题，只放在悬浮提示里。
    t3_title: Option<String>,
}

fn session_preview(plan: &Plan, items: &[Item]) -> Vec<SessionEntry> {
    let mut seen = HashSet::new();
    let mut sessions = Vec::new();
    for item in items {
        for id in &item.native_ids {
            if !seen.insert((item.agent, id.clone())) {
                continue;
            }
            let native_title = plan
                .native_titles
                .get(&item.agent)
                .and_then(|titles| titles.get(id))
                .map(String::as_str)
                .filter(|title| !title.trim().is_empty());
            let t3_title = plan
                .native_threads
                .get(&item.agent)
                .and_then(|threads| threads.get(id))
                .and_then(|owners| owners.iter().min())
                .and_then(|thread| plan.titles.get(thread))
                .and_then(Option::as_deref)
                .filter(|title| !title.trim().is_empty())
                .map(str::to_owned);
            let title = native_title
                .map(str::to_owned)
                .or_else(|| t3_title.clone())
                .unwrap_or_else(|| "未命名会话".to_string());
            sessions.push(SessionEntry { agent: item.agent, id: id.clone(), title, t3_title });
        }
    }
    sessions.sort_by(|a, b| (a.agent, &a.title, &a.id).cmp(&(b.agent, &b.title, &b.id)));
    sessions
}

fn fmt_size(n: u64) -> String {
    let mut value = n as f64;
    for unit in ["B", "KB", "MB", "GB"] {
        if value < 1024.0 || unit == "GB" {
            return if unit == "B" { format!("{n} B") } else { format!("{value:.1} {unit}") };
        }
        value /= 1024.0;
    }
    unreachable!()
}

/// 按智能体和类型分组。
fn groups(plan: &Plan) -> BTreeMap<(Agent, &'static str), Vec<Item>> {
    let mut groups: BTreeMap<(Agent, &'static str), Vec<Item>> = BTreeMap::new();
    for item in &plan.items {
        groups.entry(item.group()).or_default().push(item.clone());
    }
    groups
}

/// 智能体图标在界面上的边长，单位是逻辑像素。
const AGENT_ICON: f32 = 14.0;

/// 颜色的 `0xRRGGBB` 值。
fn rgb(color: Color) -> u32 {
    let channel = |value: f32| (value * 255.0).round().clamp(0.0, 255.0) as u32;
    (channel(color.r) << 16) | (channel(color.g) << 8) | channel(color.b)
}

/// 智能体的标志。cpui 按最近邻缩放位图，所以这里先按屏幕缩放准备好实际像素数的图标。
fn agent_icon(ui: &mut Ui<'_>, agent: Agent) {
    let scale = ui.scale_factor();
    let pixels = (AGENT_ICON * scale).round().max(1.0) as u32;
    let theme = ui.theme();
    // OpenAI 的标志是单色的，跟随文字颜色，在深色主题下才看得清。
    let icon = icons::agent(agent, pixels, rgb(theme.foreground));
    ui.image(&icon).w(pixels as f32 / scale).h(pixels as f32 / scale);
}

/// 记录类型的短标签。
fn kind_tag(kind: &str) -> &'static str {
    if kind.contains("目录") {
        "目录"
    } else if kind.contains("sqlite") || kind.contains("摘要") || kind.contains("数据库") {
        "数据库"
    } else {
        "文件"
    }
}

/// 分组列表里的一行。
struct RowGroup {
    /// 展开状态和界面动画用的稳定键。
    key: String,
    title: String,
    /// 标题后面的类型标签。
    tag: &'static str,
    /// 标题下面的说明，例如「Claude、Codex」。
    note: String,
    /// 这一行包含的分组，用于勾选。
    members: Vec<(Agent, &'static str)>,
    /// 这一行包含的智能体，用于显示彩点。
    agents: Vec<Agent>,
    items: Vec<Item>,
}

/// 按智能体或类型整理列表行。
fn row_groups(plan: &Plan, mode: GroupMode, filter: Option<Agent>) -> Vec<RowGroup> {
    let mut rows: BTreeMap<String, RowGroup> = BTreeMap::new();
    for item in &plan.items {
        if filter.is_some_and(|agent| agent != item.agent) {
            continue;
        }
        let (key, title, tag, note) = match mode {
            GroupMode::Agent => (
                format!("agent:{}:{}", item.agent.name(), item.kind),
                item.agent.name().to_string(),
                kind_tag(item.kind),
                item.kind.to_string(),
            ),
            GroupMode::Kind => (
                format!("kind:{}", item.kind),
                item.kind.to_string(),
                kind_tag(item.kind),
                String::new(),
            ),
        };
        let row = rows.entry(key.clone()).or_insert_with(|| RowGroup {
            key,
            title,
            tag,
            note,
            members: Vec::new(),
            agents: Vec::new(),
            items: Vec::new(),
        });
        if !row.members.contains(&item.group()) {
            row.members.push(item.group());
        }
        if !row.agents.contains(&item.agent) {
            row.agents.push(item.agent);
        }
        row.items.push(item.clone());
    }
    let mut rows: Vec<RowGroup> = rows.into_values().collect();
    match mode {
        GroupMode::Agent => {
            // 按智能体的固定顺序排列，而不是按键名的字母顺序。
            rows.sort_by_key(|row| {
                (row.agents.first().copied().unwrap_or(Agent::Claude), row.note.clone())
            });
        }
        GroupMode::Kind => {
            for row in &mut rows {
                row.agents.sort_by_key(|agent| agent.name());
                row.note = row.agents.iter().map(|agent| agent.name()).collect::<Vec<_>>().join("、");
            }
            rows.sort_by_key(|row| row.title.clone());
        }
    }
    rows
}

/// 界面上显示的路径。Windows 上统一用反斜杠，避免出现 `C:\a\b/c` 这种混用。
fn path_text(path: &Path) -> String {
    let text = path.display().to_string();
    if cfg!(windows) { text.replace('/', "\\") } else { text }
}

/// 界面上用的简短统计，用「·」分隔而非逗号。
fn describe_ui(items: &[Item]) -> String {
    describe(items).replace('，', " · ")
}

/// 路径的最后一段，例如文件名或目录名。
fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.display().to_string())
}

fn describe(items: &[Item]) -> String {
    let lines: usize = items.iter().map(|i| i.lines).sum();
    let size: u64 = items.iter().map(|i| i.size).sum();
    if lines > 0 {
        format!("{} 项，共 {lines} 行", items.len())
    } else if size > 0 {
        format!("{} 项，{}", items.len(), fmt_size(size))
    } else {
        format!("{} 项", items.len())
    }
}

fn app_icon() -> &'static Bitmap {
    static ICON: std::sync::OnceLock<Bitmap> = std::sync::OnceLock::new();
    ICON.get_or_init(|| {
        Bitmap::from_png(include_bytes!("../assets/t3-cleaner.png"))
            .expect("the embedded application icon must be a valid PNG")
    })
}

/// 绘制界面。
fn draw(app: &mut Cleaner, ui: &mut Ui<'_>) {
    app.frames += 1;
    app.poll_scan();
    // 清理在后台进行。完成后提示结果，并重新扫描确认还剩什么。
    if let Some(clean::Outcome { done, skipped, changed, failures }) = app.poll_clean() {
        let failed = failures.len();
        let mut summary = format!("已删除 {done} 项，已不存在 {skipped} 项");
        if changed > 0 {
            summary.push_str(&format!("，复检后跳过 {changed} 项"));
        }
        app.clean_failures = failures;
        if failed == 0 {
            ui.toast(summary).success();
        } else {
            ui.toast(format!("{summary}，{failed} 项处理失败")).danger();
        }
        app.start_scan();
    }
    if app.frames == 1 {
        ui.set_locale(Locale::zh_cn());
    }
    // 按 F5、点「重新扫描」或改动选项后重新扫描。第一次扫描在窗口出现前已经放到后台。
    let mut rescan = ui.action(Command::Rescan);
    let theme = ui.theme();
    let accent = Color::hex(0x0e9f6e);

    ui.column().fill().bg(theme.background).children(|ui| {
        // ---------- 窗口标题栏 ----------
        let (mut minimize, mut maximize, mut quit) = (false, false, false);
        ui.row().w_fill().h(48).pl(20).pr(10).gap(10).items_center().bg(theme.surface).drag_window().children(|ui| {
            ui.image(app_icon()).size(24, 24);
            ui.text("T3 会话清理").text_size(15).font_semibold();
            ui.spacer();
            if window::supports_controls() {
                if ui.button("最小化").icon(IconName::Minus).ghost().icon_only().small().tooltip("最小化").clicked() {
                    minimize = true;
                }
                let icon = if window::is_maximized() { IconName::WindowRestore } else { IconName::WindowMaximize };
                if ui.button("最大化").icon(icon).ghost().icon_only().small().tooltip("最大化或还原").clicked() {
                    maximize = true;
                }
            }
            if ui.button("关闭").icon(IconName::Close).ghost().icon_only().small().tooltip("关闭").clicked() {
                quit = true;
            }
        });
        ui.separator();
        if minimize {
            window::minimize();
        }
        if maximize {
            window::toggle_maximize();
        }
        if quit {
            ui.quit();
        }

        // ---------- 左侧栏 + 主区域 ----------
        ui.row().fill().children(|ui| {
            draw_sidebar(ui, app, &theme, accent);
            ui.column().w(1).h_fill().bg(theme.border);
            ui.column().fill().children(|ui| {
                match app.page {
                    Page::Overview => overview(ui, app, &theme, accent, &mut rescan),
                    Page::Settings => draw_settings(ui, app, &theme, accent, &mut rescan),
                }
                draw_status_bar(ui, app, &theme);
            });
        });
    });

    // 窗口在第一次绘制之前已经创建；还没显示出来时下一次绘制再试。
    window::ensure_no_title_bar();
    window::keep_maximized_on_work_area();
    // 界面空闲时不会重绘。窗口刚打开的短时间内，窗口库可能在第一帧之后才把系统标题栏加回来，
    // 所以开头多绘制几帧，让上面两处检查有机会再执行。
    if app.frames < 30 || app.scanning || app.cleaning() {
        ui.request_repaint();
    }
    if rescan {
        app.start_scan();
    }
}

/// 左侧栏：页面导航和智能体筛选。
fn draw_sidebar(ui: &mut Ui<'_>, app: &mut Cleaner, theme: &Theme, accent: Color) {
    ui.column().w(220).h_fill().bg(theme.surface).p(16).gap(2).children(|ui| {
        ui.sidebar_label("智能体");
        let total = app.pending_all();
        if agent_row(
            ui,
            theme,
            accent,
            AgentRow { agent: None, name: "全部", count: total, scanning: app.scanning, selected: app.agent_filter.is_none() },
        ) {
            app.agent_filter = None;
            // 在设置页点智能体，回到清理列表。
            app.page = Page::Overview;
        }
        for agent in [Agent::Claude, Agent::Codex, Agent::Pi, Agent::Antigravity] {
            let selected = app.agent_filter == Some(agent);
            let count = app.pending_for(agent);
            if agent_row(
                ui,
                theme,
                accent,
                AgentRow { agent: Some(agent), name: agent.name(), count, scanning: app.scanning, selected },
            ) {
                app.agent_filter = if selected { None } else { Some(agent) };
                app.page = Page::Overview;
            }
        }

        // 设置放在底部，和上面的清理内容分开。
        ui.spacer();
        ui.column().w_fill().py(10).children(|ui| {
            ui.separator();
        });
        ui.sidebar_item(&mut app.page, Page::Settings, "设置").icon(IconName::Settings);
    });
}

struct AgentRow<'a> {
    agent: Option<Agent>,
    name: &'a str,
    count: usize,
    scanning: bool,
    selected: bool,
}

/// 智能体筛选的一行。返回是否被点击。
fn agent_row(ui: &mut Ui<'_>, theme: &Theme, accent: Color, row: AgentRow<'_>) -> bool {
    let fg = if row.selected { accent } else { theme.foreground };
    let (_, response) = ui
        .row()
        .w_fill()
        .min_h(32)
        .px(10)
        .gap(8)
        .items_center()
        .rounded(6)
        .when(row.selected, |style| style.bg(accent.alpha(0.10)))
        .hover(|style| style.bg(theme.muted))
        .children_with_response(|ui| {
            if let Some(agent) = row.agent {
                agent_icon(ui, agent);
            } else {
                ui.icon(IconName::Layers).size(AGENT_ICON).text_color(accent);
            }
            ui.text(row.name).text_sm().font_medium().text_color(fg);
            ui.spacer();
            let count_text = if row.scanning { "…".to_string() } else { format!("{} 项", row.count) };
            ui.text(count_text).text_sm().mono().muted();
        });
    response.clicked()
}

/// 概览页：标题、统计、分组列表和清理确认框。
fn overview(
    ui: &mut Ui<'_>,
    app: &mut Cleaner,
    theme: &Theme,
    accent: Color,
    rescan: &mut bool,
) {
    app.ensure_cache();
    let pending = app.cache.pending_items.len();
    let all_items = app.plan.as_ref().map(|plan| plan.items.len()).unwrap_or(0);
    let total = app.cache.total;
    let size = app.cache.size;
    let agents = app.cache.agents;
    let sessions_len = app.cache.sessions.len();
    let groups_len = app.cache.rows.len();
    let (deleted, orphans, with_orphans, unsupported) = match &app.plan {
        Some(plan) => (plan.deleted, plan.orphans, plan.with_orphans, plan.unsupported),
        None => (0, 0, false, 0),
    };
    let ready = app.plan.is_some();
    let scanning = app.scanning;
    let cleaning = app.cleaning();
    // 扫描或清理进行中时，不响应会改动数据的操作。
    let busy = scanning || cleaning;
    let pending_text = if ready { format!("{pending}") } else { "—".to_string() };
    let size_text = if ready { fmt_size(size) } else { "—".to_string() };
    let sessions_text = if ready { sessions_len.to_string() } else { "—".to_string() };
    let groups_note =
        if ready { format!("跨 {agents} 个智能体 · {groups_len} 个分组") } else { "正在扫描本机目录…".to_string() };
    let size_note = if ready { "永久删除后可释放的空间" } else { "正在统计可释放的空间…" };
    let sessions_note = if ready { "当前所选记录" } else { "扫描完成后显示" };

    ui.scroll().fill().children(|ui| {
        ui.column().w_fill().p(24).gap(18).children(|ui| {
            // 页头
            ui.row().w_fill().gap(16).items_start().children(|ui| {
                let subtitle = if ready {
                    format!(
                        "T3 中已删除的 {} 个会话，仍在本机智能体目录里留有 {} 项记录。",
                        deleted, all_items
                    )
                } else {
                    "正在扫描本机的智能体目录…".to_string()
                };
                ui.column().gap(4).children(|ui| {
                    ui.text("清理残留会话记录").text_size(24).font_semibold();
                    ui.text(subtitle).text_sm().muted();
                });
                ui.spacer();
                ui.row().gap(10).items_center().children(|ui| {
                    let mut on = app.include_orphans;
                    if ui.switch(&mut on, "包含孤儿子会话").disabled(busy).changed() {
                        app.include_orphans = on;
                        *rescan = true;
                    }
                    if app.plan.is_some() {
                        let orphans_note = if with_orphans {
                            format!("{orphans} 个")
                        } else {
                            format!("{orphans} 个未计入")
                        };
                        ui.text(orphans_note).text_sm().muted();
                    }
                    ui.spacer();
                    if ui.button("重新扫描").icon(IconName::Refresh).outline().loading(scanning).disabled(busy).clicked() {
                        *rescan = true;
                    }
                    if ui.button("永久删除").icon(IconName::Trash).danger().loading(cleaning).disabled(pending == 0 || busy).clicked() {
                        ui.open_dialog("confirm");
                    }
                });
            });

            if let Some(error) = &app.error {
                ui.alert(error.as_str());
            }
            if !app.clean_failures.is_empty() {
                ui.column().w_fill().gap(6).children(|ui| {
                    ui.row().w_fill().items_center().gap(8).children(|ui| {
                        ui.text(format!("{} 项处理失败", app.clean_failures.len())).font_semibold();
                        ui.spacer();
                        if ui.button("关闭提示").ghost().small().clicked() {
                            app.clean_failures.clear();
                        }
                    });
                    for failure in &app.clean_failures {
                        ui.text(failure.as_str()).text_sm().muted().w_fill();
                    }
                });
            }

            // 扫描或清理中的提示条
            if busy {
                ui.row().w_fill().p(12).gap(10).items_center().rounded(10).bg(accent.alpha(0.08)).children(|ui| {
                    ui.container(Style::default()).text_color(accent).children(|ui| {
                        ui.spinner().size(15);
                    });
                    let (text, note) = if cleaning {
                        ("正在复检并清理所选记录…", "完成后会重新扫描")
                    } else if ready {
                        ("正在重新扫描智能体目录…", "扫描完成后列表会自动更新")
                    } else {
                        ("正在扫描智能体目录…", "扫描完成后列表会自动更新")
                    };
                    ui.text(text).text_sm().font_medium().text_color(theme.foreground);
                    ui.spacer();
                    ui.text(note).text_sm().muted();
                });
            }

            // 统计卡
            ui.grid_cols(3).w_fill().gap(12).children(|ui| {
                stat_card(
                    ui,
                    theme,
                    accent,
                    StatCard {
                        icon: IconName::Eraser,
                        label: "待清理记录",
                        value: &pending_text,
                        unit: "项",
                        note: &groups_note,
                    },
                );
                stat_card(
                    ui,
                    theme,
                    accent,
                    StatCard {
                        icon: IconName::HardDrive,
                        label: "预计释放",
                        value: &size_text,
                        unit: "",
                        note: size_note,
                    },
                );
                stat_card(
                    ui,
                    theme,
                    accent,
                    StatCard {
                        icon: IconName::MessageSquare,
                        label: "涉及会话",
                        value: &sessions_text,
                        unit: "个",
                        note: sessions_note,
                    },
                );
            });

            // 工具条
            ui.row().w_fill().items_center().gap(10).children(|ui| {
                ui.tabs(&mut app.group_mode, &[(GroupMode::Agent, "按智能体"), (GroupMode::Kind, "按类型")]);
                ui.spacer();
                let selection_text =
                    if scanning && !ready { "正在统计…".to_string() } else { format!("已选 {pending} / {total}") };
                ui.text(selection_text).text_sm().muted();
                if ui.button("预览会话").icon(IconName::MessageSquare).outline().small()
                    .disabled(!ready || busy).clicked()
                {
                    ui.open_dialog("session-preview");
                }
                let all_open = !app.cache.rows.is_empty() && app.cache.rows.iter().all(|row| app.expanded.contains(&row.key));
                if ui.button(if all_open { "全部收起" } else { "全部展开" }).link().small().disabled(!ready || busy).clicked() {
                    // 只动当前列表里的分组，别的筛选条件下展开的分组保持原样。
                    for row in &app.cache.rows {
                        if all_open {
                            app.expanded.remove(&row.key);
                        } else {
                            app.expanded.insert(row.key.clone());
                        }
                    }
                }
            });

            ui.dialog("session-preview").title(format!("会话标题 · {sessions_len} 个")).children(|ui| {
                if app.cache.sessions.is_empty() {
                    ui.text("当前没有选中的会话").text_sm().muted();
                } else {
                    ui.scroll().w_fill().max_h(320).children(|ui| {
                        ui.column().w_fill().children(|ui| {
                            for (index, session) in app.cache.sessions.iter().enumerate() {
                                if index > 0 {
                                    ui.separator();
                                }
                                let detail = match &session.t3_title {
                                    Some(t3_title) if *t3_title != session.title => {
                                        format!("{}\nT3：{t3_title}", session.id)
                                    }
                                    _ => session.id.clone(),
                                };
                                ui.row().w_fill().py(8).pr(12).gap(8).items_center().children(|ui| {
                                    agent_icon(ui, session.agent);
                                    ui.text(session.title.as_str()).w_fill().truncate().tooltip(detail);
                                    ui.text(session.agent.name()).text_sm().muted();
                                });
                            }
                        });
                    });
                }
                if ui.button("关闭").outline().clicked() {
                    ui.close_dialog("session-preview");
                }
            });

            if unsupported > 0 {
                ui.text(format!("另有 {unsupported} 个原生会话属于本工具不支持的智能体，未处理。"))
                    .text_sm()
                    .muted();
            }

            // 分组列表。重新扫描时保留旧内容并压暗，第一次扫描显示骨架。
            let list_opacity = if busy && ready { 0.65 } else { 1.0 };
            let rows_empty = app.cache.rows.is_empty();
            ui.container(Style::column().w_fill().bg(theme.surface).rounded(12).border(1, theme.border))
                .opacity(list_opacity)
                .disabled(busy)
                .children(|ui| {
                    if !ready {
                        if scanning {
                            for index in 0..5 {
                                if index > 0 {
                                    ui.separator();
                                }
                                ui.row().w_fill().px(16).py(16).gap(12).items_center().children(|ui| {
                                    ui.skeleton().w(16).h(16).rounded(4);
                                    ui.column().w_fill().gap(8).children(|ui| {
                                        ui.skeleton().w(260);
                                        ui.skeleton().w(150);
                                    });
                                    ui.skeleton().w(52);
                                });
                            }
                        } else {
                            ui.column().w_fill().p(28).children(|ui| {
                                ui.empty("没有扫描结果");
                            });
                        }
                    } else if rows_empty {
                        ui.column().w_fill().p(28).children(|ui| {
                            ui.empty("没有需要清理的记录");
                        });
                    }
                    if ready {
                        let row_count = app.cache.rows.len();
                        let mut toggled: Vec<((Agent, &'static str), bool)> = Vec::new();
                        let mut expanded_toggles: Vec<(String, bool)> = Vec::new();
                        for index in 0..row_count {
                            if index > 0 {
                                ui.separator();
                            }
                            let row = &app.cache.rows[index];
                            let (row_toggle, row_expand) = group_row(
                                ui,
                                theme,
                                app.group_mode == GroupMode::Kind,
                                &app.excluded,
                                &app.expanded,
                                row,
                            );
                            if let Some(on) = row_toggle {
                                for member in &row.members {
                                    toggled.push((*member, on));
                                }
                            }
                            if let Some(open) = row_expand {
                                expanded_toggles.push((row.key.clone(), open));
                            }
                        }
                        if !toggled.is_empty() {
                            for (member, on) in toggled {
                                if on {
                                    app.excluded.remove(&member);
                                } else {
                                    app.excluded.insert(member);
                                }
                            }
                            app.cache_dirty = true;
                        }
                        for (key, open) in expanded_toggles {
                            if open {
                                app.expanded.insert(key);
                            } else {
                                app.expanded.remove(&key);
                            }
                        }
                    }
                });

            if let Some(plan) = &app.plan {
                for note in plan.notes.iter().take(12) {
                    ui.text(note.as_str()).text_sm().muted();
                }
                if plan.notes.len() > 12 {
                    ui.text(format!("还有 {} 条提示未显示。", plan.notes.len() - 12))
                        .text_sm()
                        .muted();
                }
            }

            // 清理确认框
            let confirmed = ui
                .alert_dialog("confirm", "永久删除所选记录？")
                .description(format_args!(
                    "将复检 {pending} 项所选记录（约 {}），并永久删除仍符合条件的记录。删除后无法恢复。",
                    fmt_size(size)
                ))
                .confirm("永久删除")
                .danger()
                .confirmed();
            if confirmed && !busy && pending > 0 {
                app.start_clean();
            }
        });
    });
}

struct StatCard<'a> {
    icon: IconName,
    label: &'a str,
    value: &'a str,
    unit: &'a str,
    note: &'a str,
}

/// 一张统计卡。
fn stat_card(ui: &mut Ui<'_>, theme: &Theme, accent: Color, card: StatCard<'_>) {
    ui.column().w_fill().min_h(104).p(16).gap(5).bg(theme.surface).rounded(12).border(1, theme.border).children(
        |ui| {
            ui.row().gap(6).items_center().children(|ui| {
                ui.icon(card.icon).size(15).text_color(accent);
                ui.text(card.label).text_sm().muted().font_medium();
            });
            ui.row().gap(6).items_baseline().children(|ui| {
                ui.text(card.value).text_size(26).font_semibold().mono();
                if !card.unit.is_empty() {
                    ui.text(card.unit).text_sm().muted();
                }
            });
            ui.text(card.note).text_sm().muted().truncate();
        },
    );
}

/// 分组列表中的一行，以及展开后的明细。返回 `(勾选变化, 展开变化)`。
fn group_row(
    ui: &mut Ui<'_>,
    theme: &Theme,
    kind_mode: bool,
    excluded: &HashSet<(Agent, &'static str)>,
    expanded: &HashSet<String>,
    row: &RowGroup,
) -> (Option<bool>, Option<bool>) {
    let mut on = row.members.iter().any(|member| !excluded.contains(member));
    let mut open = expanded.contains(&row.key);
    let was_open = open;
    let mut toggle = false;

    let title = if kind_mode { row.title.clone() } else { format!("{} · {}", row.title, row.note) };
    let summary = if kind_mode {
        format!("{} · {}", row.note, describe_ui(&row.items))
    } else {
        describe_ui(&row.items)
    };

    ui.key(row.key.as_str(), |ui| {
        ui.row()
            .w_fill()
            .py(14)
            .px(16)
            .gap(12)
            .items_center()
            .hover(|style| style.bg(theme.muted.alpha(0.45)))
            .children(|ui| {
                if ui.checkbox(&mut on, "").changed() {
                    toggle = true;
                }
                if kind_mode {
                    ui.row().gap(2).children(|ui| {
                        for agent in &row.agents {
                            agent_icon(ui, *agent);
                        }
                    });
                } else if let Some(agent) = row.agents.first() {
                    agent_icon(ui, *agent);
                }
                ui.column().w_fill().gap(3).children(|ui| {
                    ui.row().gap(8).items_center().children(|ui| {
                        ui.text(title.as_str()).text_size(15).font_semibold();
                        ui.badge(row.tag);
                    });
                    ui.text(summary.as_str()).text_sm().muted();
                });
                let icon = if open { IconName::ChevronUp } else { IconName::ChevronDown };
                if ui.button(if open { "收起" } else { "详情" }).small().ghost().icon_end(icon).clicked() {
                    open = !open;
                }
            });

        if open {
            ui.column().w_fill().pl(50).pr(14).py(8).gap(5).bg(theme.muted.alpha(0.55)).children(|ui| {
                for item in &row.items {
                    ui.row().w_fill().gap(12).items_center().children(|ui| {
                        ui.text(file_name(&item.path))
                            .text_sm()
                            .mono()
                            .truncate()
                            .w_fill()
                            .tooltip(path_text(&item.path));
                        let note = if item.size > 0 {
                            fmt_size(item.size)
                        } else if item.lines > 0 {
                            format!("{} 行", item.lines)
                        } else {
                            String::new()
                        };
                        if !note.is_empty() {
                            ui.text(note).text_sm().mono().muted();
                        }
                    });
                }
            });
        }
    });

    (toggle.then_some(on), (open != was_open).then_some(open))
}

/// 设置页：扫描范围与行为。
fn draw_settings(ui: &mut Ui<'_>, app: &mut Cleaner, theme: &Theme, accent: Color, rescan: &mut bool) {
    ui.scroll().fill().children(|ui| {
        ui.column().w_fill().p(24).gap(18).children(|ui| {
            ui.column().gap(4).children(|ui| {
                ui.text("设置").text_size(24).font_semibold();
                ui.text("本工具只读取并清理各智能体目录，T3 Code 自己的数据库不会被改动。").text_sm().muted();
            });

            ui.column().w_fill().bg(theme.surface).rounded(12).border(1, theme.border).children(|ui| {
                ui.column().w_fill().p(16).gap(4).children(|ui| {
                    ui.text("扫描范围").font_semibold();
                    ui.text("这些位置由各工具默认路径确定。").text_sm().muted();
                });
                let roots = [
                    ("T3 数据库", app.roots.t3_db.clone()),
                    ("Claude", app.roots.claude.clone()),
                    ("Codex", app.roots.codex.clone()),
                    ("Pi", app.roots.pi.clone()),
                    ("Antigravity（T3 托管）", app.roots.antigravity.clone()),
                    ("Antigravity（用户目录）", app.roots.antigravity_user.clone()),
                ];
                for (label, path) in roots {
                    ui.separator();
                    ui.row().w_fill().px(16).py(11).gap(16).items_center().children(|ui| {
                        ui.text(label).text_sm().font_medium().w(168);
                        let text = path_text(&path);
                        ui.text(text.as_str()).text_sm().mono().muted().truncate().w_fill().tooltip(text.as_str());
                    });
                }
            });

            ui.column().w_fill().bg(theme.surface).rounded(12).border(1, theme.border).children(|ui| {
                ui.column().w_fill().p(16).gap(12).children(|ui| {
                    ui.text("行为").font_semibold();
                    let mut on = app.include_orphans;
                    if ui.switch(&mut on, "包含孤儿子会话").disabled(app.scanning || app.cleaning()).changed() {
                        app.include_orphans = on;
                        *rescan = true;
                    }
                    ui.text("父会话已在 T3 中删除、自身仍未删除的子会话，也会一并清理。").text_sm().muted();
                    ui.separator();
                    ui.row().items_center().gap(8).children(|ui| {
                        ui.icon(IconName::ShieldCheck).size(15).text_color(accent);
                        ui.text("T3 数据库不会被改动").text_sm();
                    });
                });
            });

            ui.column().w_fill().bg(theme.surface).rounded(12).border(1, theme.border).children(|ui| {
                ui.row().w_fill().p(16).items_center().children(|ui| {
                    ui.text("T3 会话清理").font_semibold();
                    ui.spacer();
                    ui.text(concat!("版本 ", env!("CARGO_PKG_VERSION"))).text_sm().muted();
                });
            });
        });
    });
}

/// 底部的状态条。
fn draw_status_bar(ui: &mut Ui<'_>, app: &Cleaner, theme: &Theme) {
    ui.separator();
    ui.row().w_fill().h(36).px(20).gap(8).items_center().bg(theme.muted).children(|ui| {
        ui.icon(IconName::ShieldCheck).size(14).text_color(theme.muted_foreground);
        ui.text("T3 数据库不会被改动").text_sm().muted();
        ui.spacer();
        let scanned = if app.cleaning() {
            "正在清理…".to_string()
        } else if app.scanning {
            "正在扫描…".to_string()
        } else if app.scanned.is_empty() {
            "尚未扫描".to_string()
        } else {
            format!("上次扫描 {}", app.scanned)
        };
        ui.text(scanned).text_sm().muted();
        ui.spacer();
        ui.text(concat!("v", env!("CARGO_PKG_VERSION"))).text_sm().muted();
    });
}

fn print_plan(plan: &Plan) {
    let orphans = if plan.with_orphans {
        format!("，含孤儿子会话 {} 个", plan.orphans)
    } else {
        format!("，孤儿子会话 {} 个未计入", plan.orphans)
    };
    println!("T3 中已删除的会话 {} 个{orphans}。", plan.deleted);
    if plan.unsupported > 0 {
        println!("另有 {} 个原生会话属于不支持的智能体。", plan.unsupported);
    }
    for note in &plan.notes {
        println!("注意：{note}");
    }
    println!("待清理 {} 项：", plan.items.len());
    for ((agent, kind), items) in groups(plan) {
        println!("  {:<12}{:<24}{}", agent.name(), kind, describe(&items));
    }
}

/// 把界面用浅色和深色主题各渲染一张，保存到 `dir`。
fn render(roots: &scan::Roots, include_orphans: bool, dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let accent = Color::hex(0x0e9f6e);
    for (theme, name) in [
        (Theme::light().with_accent(accent).with_base_color(BaseColor::Slate), "light"),
        (Theme::dark().with_accent(accent).with_base_color(BaseColor::Slate), "dark"),
    ] {
        for (page, suffix) in [(Page::Overview, ""), (Page::Settings, "-settings")] {
            let mut app = Cleaner::new(roots.clone(), include_orphans);
            app.page = page;
            let mut target = Offscreen::new(1120.0, 760.0, 1.0).map_err(|e| e.to_string())?;
            let mut ctx = Context::new(theme);
            // 第一帧确定布局，之后几帧让尺寸尚未确定的组件就位。
            for _ in 0..4 {
                ctx.frame(&mut target, &mut app);
            }
            let image = target.snapshot();
            let path = dir.join(format!("window-{name}{suffix}.png"));
            png::write_png(&path, image.width, image.height, &image.pixels).map_err(|e| e.to_string())?;
            println!("已生成 {}", path.display());
        }
    }
    Ok(())
}

struct Args {
    list: bool,
    clean: bool,
    yes: bool,
    no_orphans: bool,
    snapshot: Option<PathBuf>,
}

fn usage() -> String {
    "用法：t3-cleaner [选项]\n\
     --list                只列出待清理的记录，不做改动\n\
     --clean               永久删除（需要同时加 --yes）\n\
     --no-orphans          不包含父会话已删除、自身未删除的子会话\n\
     --snapshot <目录>     不开窗口，把界面渲染成图片\n\
     --t3-db <文件>        指定 T3 数据库\n\
     --claude-dir、--codex-dir、--pi-dir、--antigravity-dir <目录>   指定各智能体的数据目录\n\
     --antigravity-user-dir <目录>   指定未托管时 Antigravity CLI 的数据目录（默认 ~/.gemini）"
        .to_string()
}

/// 解析命令行参数。
fn parse(args: &[String]) -> Result<(Args, scan::Roots), String> {
    let mut options = Args { list: false, clean: false, yes: false, no_orphans: false, snapshot: None };
    let mut roots = scan::Roots::standard()?;
    let mut i = 0;
    while let Some(flag) = args.get(i) {
        // 需要路径的选项。
        let mut path = None;
        match flag.as_str() {
            "--list" => options.list = true,
            "--clean" => options.clean = true,
            "--yes" => options.yes = true,
            "--no-orphans" => options.no_orphans = true,
            "--snapshot" => path = Some("--snapshot"),
            "--t3-db" => path = Some("--t3-db"),
            "--claude-dir" => path = Some("--claude-dir"),
            "--codex-dir" => path = Some("--codex-dir"),
            "--pi-dir" => path = Some("--pi-dir"),
            "--antigravity-dir" => path = Some("--antigravity-dir"),
            "--antigravity-user-dir" => path = Some("--antigravity-user-dir"),
            "--help" | "-h" => return Err(String::new()),
            other => return Err(format!("无法识别的参数：{other}")),
        }
        if let Some(name) = path {
            let value = args.get(i + 1).ok_or_else(|| format!("{name} 后面缺少路径"))?;
            let value = PathBuf::from(value);
            match name {
                "--snapshot" => options.snapshot = Some(value),
                "--t3-db" => roots.t3_db = value,
                "--claude-dir" => roots.claude = value,
                "--codex-dir" => roots.codex = value,
                "--pi-dir" => roots.pi = value,
                "--antigravity-dir" => roots.antigravity = value,
                "--antigravity-user-dir" => roots.antigravity_user = value,
                _ => unreachable!(),
            }
            i += 1;
        }
        i += 1;
    }
    Ok((options, roots))
}

fn main() -> Result<(), cpui::Error> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(windows)]
    if !args.is_empty() {
        use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
        // SAFETY: 使用系统定义的进程 ID，仅尝试接入父进程已有的控制台。
        unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
    }
    let (options, roots) = match parse(&args) {
        Ok(parsed) => parsed,
        Err(error) => {
            if !error.is_empty() {
                eprintln!("{error}");
            }
            eprintln!("{}", usage());
            std::process::exit(2);
        }
    };
    let include_orphans = !options.no_orphans;

    if options.list {
        match scan::build(&roots, include_orphans) {
            Ok(plan) => print_plan(&plan),
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(1);
            }
        }
        return Ok(());
    }
    if options.clean {
        if !options.yes {
            eprintln!("--clean 会永久删除记录，需要同时加 --yes。可以先用 --list 查看删除范围。");
            std::process::exit(2);
        }
        let plan = match scan::build(&roots, include_orphans) {
            Ok(plan) => plan,
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(1);
            }
        };
        if plan.items.is_empty() {
            println!("没有需要清理的记录。");
            return Ok(());
        }
        let total = plan.items.len();
        let clean::Outcome { done, skipped, changed, failures } =
            clean::run_rechecked(&roots, include_orphans, plan.items);
        let mut msg = format!("处理 {total} 项：删除 {done} 项，已不存在 {skipped} 项");
        if changed > 0 {
            msg.push_str(&format!("，复检后跳过 {changed} 项"));
        }
        msg.push_str(&format!("，失败 {} 项。", failures.len()));
        println!("{msg}");
        for failure in &failures {
            println!("失败：{failure}");
        }
        if !failures.is_empty() {
            std::process::exit(1);
        }
        return Ok(());
    }
    if let Some(dir) = options.snapshot {
        if let Err(error) = render(&roots, include_orphans, &dir) {
            eprintln!("生成快照失败：{error}");
            std::process::exit(1);
        }
        return Ok(());
    }

    let keymap = Keymap::new().bind("f5", Command::Rescan);
    let accent = Color::hex(0x0e9f6e);
    cpui::run(
        Options::new("T3 Code 会话清理")
            .icon(app_icon().clone())
            .size(1120, 760)
            .min_size(900, 600)
            .themes(
                Theme::light().with_accent(accent).with_base_color(BaseColor::Slate),
                Theme::dark().with_accent(accent).with_base_color(BaseColor::Slate),
            )
            .locale(Locale::for_language("zh-CN").unwrap_or_else(Locale::system))
            .keymap(keymap),
        Cleaner::new_async(roots, include_orphans),
    )
}

impl App for Cleaner {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        draw(self, ui);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_are_formatted() {
        assert_eq!(fmt_size(0), "0 B");
        assert_eq!(fmt_size(2048), "2.0 KB");
    }

    #[test]
    fn previews_only_sessions_with_selected_records() {
        std::fs::create_dir_all("target").unwrap();
        let dir = tempfile::tempdir_in("target").unwrap();
        let roots = scan::Roots {
            t3_db: dir.path().join("t3.sqlite"),
            claude: dir.path().join("claude"),
            codex: dir.path().join("codex"),
            pi: dir.path().join("pi"),
            antigravity: dir.path().join("antigravity"),
            antigravity_user: dir.path().join("gemini"),
        };
        let db = rusqlite::Connection::open(&roots.t3_db).unwrap();
        db.execute_batch(
            r#"
            CREATE TABLE orchestration_v2_projection_threads (thread_id TEXT, deleted_at TEXT, payload_json TEXT);
            CREATE TABLE orchestration_v2_projection_provider_threads
                (thread_id TEXT, provider TEXT, driver TEXT, status TEXT, payload_json TEXT);
            INSERT INTO orchestration_v2_projection_threads VALUES
                ('a', 'deleted', '{"title":"整理项目文档"}'),
                ('b', 'deleted', '{"title":"没有残留记录"}'),
                ('c', 'deleted', '{}');
            INSERT INTO orchestration_v2_projection_provider_threads VALUES
                ('a', 'claudeAgent', NULL, 'idle', '{"nativeThreadRef":{"nativeId":"session-a"}}'),
                ('b', 'claudeAgent', NULL, 'idle', '{"nativeThreadRef":{"nativeId":"session-b"}}'),
                ('c', 'codex', NULL, 'idle', '{"nativeThreadRef":{"nativeId":"session-c"}}');
            "#,
        ).unwrap();
        std::fs::create_dir_all(&roots.claude).unwrap();
        std::fs::write(roots.claude.join("history.jsonl"), "{\"sessionId\":\"session-a\"}\n").unwrap();
        std::fs::create_dir_all(&roots.codex).unwrap();
        let state = rusqlite::Connection::open(roots.codex.join("state_1.sqlite")).unwrap();
        state.execute_batch("CREATE TABLE threads (id TEXT); INSERT INTO threads VALUES ('session-c');").unwrap();
        drop(state);

        let mut app = Cleaner::new(roots, true);
        let titles = |app: &Cleaner| {
            session_preview(app.plan.as_ref().unwrap(), &app.pending())
                .into_iter()
                .map(|session| (session.title, session.id))
                .collect::<Vec<_>>()
        };
        assert_eq!(titles(&app).len(), 2);
        app.agent_filter = Some(Agent::Claude);
        assert_eq!(titles(&app), vec![("整理项目文档".to_owned(), "session-a".to_owned())]);

        use cpui::accesskit::{Action, ActionRequest, TreeId};
        let mut target = Offscreen::new(1120.0, 760.0, 1.0).unwrap();
        let mut ctx = Context::new(Theme::light());
        for _ in 0..4 {
            ctx.frame(&mut target, &mut app);
        }
        let tree = ctx.accessibility();
        assert!(!tree.nodes.iter().any(|(_, node)| {
            [node.label(), node.value()].into_iter()
                .any(|text| matches!(text, Some("清理记录" | "清理范围")))
        }));
        let (preview, _) = tree.nodes.iter().find(|(_, node)| node.label() == Some("预览会话")).unwrap();
        assert!(ctx.accessibility_action(ActionRequest {
            action: Action::Click,
            target_tree: TreeId::ROOT,
            target_node: *preview,
            data: None,
        }));
        for _ in 0..4 {
            ctx.frame(&mut target, &mut app);
        }
        let tree = ctx.accessibility();
        assert!(tree.nodes.iter().any(|(_, node)| node.value() == Some("整理项目文档")));

        app.excluded.insert((Agent::Claude, "history.jsonl 中的行"));
        assert!(titles(&app).is_empty());
        app.agent_filter = Some(Agent::Codex);
        assert_eq!(titles(&app), vec![("未命名会话".to_owned(), "session-c".to_owned())]);
    }

    #[test]
    fn previews_use_the_agents_own_session_titles() {
        std::fs::create_dir_all("target").unwrap();
        let dir = tempfile::tempdir_in("target").unwrap();
        let roots = scan::Roots {
            t3_db: dir.path().join("t3.sqlite"),
            claude: dir.path().join("claude"),
            codex: dir.path().join("codex"),
            pi: dir.path().join("pi"),
            antigravity: dir.path().join("antigravity"),
            antigravity_user: dir.path().join("gemini"),
        };
        let pi_session = roots.pi.join("sessions").join("session-c.jsonl");
        let db = rusqlite::Connection::open(&roots.t3_db).unwrap();
        db.execute_batch(
            r#"
            CREATE TABLE orchestration_v2_projection_threads (thread_id TEXT, deleted_at TEXT, payload_json TEXT);
            CREATE TABLE orchestration_v2_projection_provider_threads
                (thread_id TEXT, provider TEXT, driver TEXT, status TEXT, payload_json TEXT);
            INSERT INTO orchestration_v2_projection_threads VALUES
                ('a', 'deleted', '{"title":"T3 的 Claude 标题"}'),
                ('b', 'deleted', '{"title":"T3 的 Codex 标题"}'),
                ('c', 'deleted', '{"title":"T3 的 Pi 标题"}'),
                ('d', 'deleted', '{"title":"T3 的 Antigravity 标题"}');
            "#,
        ).unwrap();
        let natives = [
            ("a", "claudeAgent", "session-a".to_string()),
            ("b", "codex", "session-b".to_string()),
            ("c", "pi", pi_session.display().to_string()),
            ("d", "antigravity", "session-d".to_string()),
        ];
        for (thread, driver, native) in natives {
            let payload = serde_json::json!({"nativeThreadRef": {"nativeId": native}}).to_string();
            db.execute(
                "INSERT INTO orchestration_v2_projection_provider_threads VALUES (?1, ?2, NULL, 'idle', ?3)",
                rusqlite::params![thread, driver, payload],
            ).unwrap();
        }
        drop(db);

        // Claude：会话转录里记着自定义标题。
        let claude_project = roots.claude.join("projects").join("demo");
        std::fs::create_dir_all(&claude_project).unwrap();
        std::fs::write(
            claude_project.join("session-a.jsonl"),
            "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"第一句话\"}}\n\
             {\"type\":\"custom-title\",\"customTitle\":\"原生 Claude 标题\"}\n",
        ).unwrap();

        // Codex：线程表里记着标题。
        std::fs::create_dir_all(roots.codex.join("sessions")).unwrap();
        std::fs::write(roots.codex.join("sessions").join("rollout-session-b.jsonl"), "").unwrap();
        let state = rusqlite::Connection::open(roots.codex.join("state_1.sqlite")).unwrap();
        state.execute_batch(
            "CREATE TABLE threads (id TEXT, title TEXT);\
             INSERT INTO threads VALUES ('session-b', '原生 Codex 标题');",
        ).unwrap();
        drop(state);

        // Pi：没有标题字段，用第一句用户输入，并去掉技能调用的包装。
        std::fs::create_dir_all(roots.pi.join("sessions")).unwrap();
        std::fs::write(
            &pi_session,
            "{\"type\":\"session\",\"id\":\"session-c\"}\n\
             {\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\
             \"text\":\"<skill-bridge>\\n说明文字\\n</skill-bridge>\\n\\n列出我的自选股\"}]}}\n",
        ).unwrap();

        // Antigravity：摘要表里记着标题。
        let instance = roots.antigravity.join("inst").join("antigravity-acp");
        std::fs::create_dir_all(instance.join("conversations")).unwrap();
        std::fs::write(instance.join("conversations").join("session-d.db"), "").unwrap();
        let summaries = rusqlite::Connection::open(instance.join("conversation_summaries.db")).unwrap();
        summaries.execute_batch(
            "CREATE TABLE conversation_summaries\
             (conversation_id TEXT, parent_conversation_id TEXT, title TEXT, preview TEXT);\
             INSERT INTO conversation_summaries VALUES\
             ('session-d', '', '原生 Antigravity 标题', '');",
        ).unwrap();
        drop(summaries);

        let app = Cleaner::new(roots.clone(), true);
        let sessions = session_preview(app.plan.as_ref().unwrap(), &app.pending());
        let titles: Vec<_> = sessions.iter().map(|session| (session.agent, session.title.as_str())).collect();
        assert_eq!(
            titles,
            vec![
                (Agent::Claude, "原生 Claude 标题"),
                (Agent::Codex, "原生 Codex 标题"),
                (Agent::Pi, "列出我的自选股"),
                (Agent::Antigravity, "原生 Antigravity 标题"),
            ]
        );

        // 未托管时 CLI 把数据直接放在用户目录下，ACP 模式是 antigravity-acp，命令行模式是 antigravity-cli。
        std::fs::remove_dir_all(&roots.antigravity).unwrap();
        let user_base = roots.antigravity_user.join("antigravity-cli");
        std::fs::create_dir_all(user_base.join("conversations")).unwrap();
        std::fs::write(user_base.join("conversations").join("session-d.db"), "").unwrap();
        let user_summaries = rusqlite::Connection::open(user_base.join("conversation_summaries.db")).unwrap();
        user_summaries.execute_batch(
            "CREATE TABLE conversation_summaries\
             (conversation_id TEXT, parent_conversation_id TEXT, title TEXT, preview TEXT);\
             INSERT INTO conversation_summaries VALUES\
             ('session-d', '', '用户目录里的标题', '');",
        ).unwrap();
        drop(user_summaries);

        let app = Cleaner::new(roots.clone(), true);
        let pending = app.pending();
        let antigravity: Vec<_> = pending.iter().filter(|item| item.agent == Agent::Antigravity).collect();
        assert_eq!(antigravity.len(), 2);
        assert!(antigravity.iter().all(|item| item.root == roots.antigravity_user));
        let title = session_preview(app.plan.as_ref().unwrap(), &app.pending())
            .into_iter()
            .find(|session| session.agent == Agent::Antigravity)
            .unwrap();
        assert_eq!(title.title, "用户目录里的标题");

        // 两个根指向同一处时，同一份数据只列一次。
        let mut doubled = roots.clone();
        doubled.antigravity = roots.antigravity_user.clone();
        let app = Cleaner::new(doubled, true);
        assert_eq!(app.pending().iter().filter(|item| item.agent == Agent::Antigravity).count(), 2);
    }
}
