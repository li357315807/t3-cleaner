//! 按清单永久删除各智能体的残留记录。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};

use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use crate::{pb, scan};

/// 一次清理的结果。
#[derive(Debug, Default)]
pub struct Outcome {
    /// 处理成功的条数。
    pub done: usize,
    /// 清理前已经不存在的条数。
    pub skipped: usize,
    /// 原扫描清单中复检时已不再匹配的项目数。
    pub changed: usize,
    /// 失败的记录及原因。
    pub failures: Vec<String>,
}

fn tell(error: impl std::fmt::Display) -> String {
    error.to_string()
}

/// 读取 jsonl 文件，返回去掉指定记录之后的内容。
///
/// 记录通常一行一个，但也可能被格式化成多行。这里按完整的 JSON 值切分：
/// 解析失败的片段原样保留，避免误删看不懂的内容。
fn without_lines(data: &[u8], key: &str, ids: &HashSet<String>) -> Vec<u8> {
    let mut kept = Vec::with_capacity(data.len());
    let mut rest = data;
    while !rest.is_empty() {
        let start = rest.iter().position(|b| !b.is_ascii_whitespace()).unwrap_or(rest.len());
        kept.extend_from_slice(&rest[..start]);
        rest = &rest[start..];
        if rest.is_empty() {
            break;
        }
        let mut stream = serde_json::Deserializer::from_slice(rest).into_iter::<Value>();
        match stream.next() {
            Some(Ok(value)) => {
                let mut end = stream.byte_offset();
                // 记录之间的空白跟着被删的记录一起去掉，否则每删一条就留下一个空行。
                if end < rest.len() && rest[end] == b'\n' {
                    end += 1;
                }
                let hit = value
                    .get(key)
                    .and_then(Value::as_str)
                    .is_some_and(|v| ids.contains(v));
                if !hit {
                    kept.extend_from_slice(&rest[..end]);
                }
                rest = &rest[end..];
            }
            // 剩下的内容解析不了，整段保留。
            _ => {
                kept.extend_from_slice(rest);
                break;
            }
        }
    }
    kept
}

/// 验证路径在智能体目录内，并拒绝指向其他位置的链接。
fn checked_path(item: &scan::Item) -> io::Result<PathBuf> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "路径超出智能体目录");
    let relative = item.path.strip_prefix(&item.root).map_err(|_| invalid())?;
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(invalid());
    }
    let root = item.root.canonicalize()?;
    let path = item.path.canonicalize()?;
    if path == root || path.strip_prefix(root).is_err() {
        return Err(invalid());
    }
    let metadata = fs::symlink_metadata(&item.path)?;
    if metadata.is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "清理目标是符号链接",
        ));
    }
    Ok(path)
}

fn replace_contents(path: &Path, original: &[u8], updated: &[u8]) -> io::Result<bool> {
    if original == updated {
        return Ok(false);
    }
    let mut pending =
        tempfile::NamedTempFile::new_in(path.parent().expect("已验证目标在智能体目录内"))?;
    pending.write_all(updated)?;
    pending
        .as_file()
        .set_permissions(fs::metadata(path)?.permissions())?;
    pending.as_file().sync_all()?;
    // 写入期间有新记录追加时，保留原文件，留待再次扫描。
    if fs::read(path)? != original {
        return Err(io::Error::other("文件在清理期间已被更新，请重新扫描"));
    }
    pending.persist(path)?;
    Ok(true)
}

/// 处理一条记录。目标已不存在时返回 Ok(false)。
fn delete_item(item: &scan::Item) -> Result<bool, String> {
    let path = match checked_path(item) {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(tell(error)),
    };
    match &item.action {
        scan::Action::Delete => {
            if path.is_dir() {
                fs::remove_dir_all(&path).map_err(tell)?;
            } else {
                fs::remove_file(&path).map_err(tell)?;
            }
            if item.kind == "rollout 文件" {
                for sub in ["sessions", "archived_sessions"] {
                    let stop = item.root.join(sub);
                    if item.path.starts_with(&stop) {
                        remove_empty_parents(&item.path, &stop);
                        break;
                    }
                }
            }
            Ok(true)
        }
        scan::Action::JsonlLines { key, ids } => {
            let ids: HashSet<String> = ids.iter().cloned().collect();
            let data = fs::read(&path).map_err(tell)?;
            let kept = without_lines(&data, key, &ids);
            replace_contents(&path, &data, &kept).map_err(tell)
        }
        scan::Action::SqliteRows { table, cols, ids } => {
            let mut con = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_WRITE)
                .map_err(tell)?;
            // 智能体正在运行时数据库可能被锁住，等一会儿再放弃。
            con.busy_timeout(std::time::Duration::from_secs(5))
                .map_err(tell)?;
            let tx = con.transaction().map_err(tell)?;
            let table = table.replace('"', "\"\"");
            let mut removed = 0;
            for chunk in ids.chunks(400) {
                let (sql, params) = scan::where_in(cols, chunk);
                let query = format!("delete from \"{table}\" where {sql}");
                removed += tx
                    .execute(&query, rusqlite::params_from_iter(params))
                    .map_err(tell)?;
            }
            tx.commit().map_err(tell)?;
            // 删行本身不缩小文件。开启增量清理后，把腾出的页归还操作系统，
            // 否则界面上「预计释放」的空间并不会真正释放。
            if removed > 0 {
                let _ = con.execute_batch(
                    "pragma auto_vacuum = incremental; pragma incremental_vacuum;",
                );
            }
            Ok(removed != 0)
        }
        scan::Action::Jetbox { ids } => {
            let data = fs::read(&path).map_err(tell)?;
            let records = pb::records(&data).ok_or("文件结构与预期不符，未改写")?;
            let mut kept = Vec::new();
            for (raw, id) in &records {
                if !ids.contains(id) {
                    kept.extend_from_slice(raw);
                }
            }
            replace_contents(&path, &data, &kept).map_err(tell)
        }
    }
}

/// 文件删除后，删除因此变空的上级目录（到 stop 为止）。
fn remove_empty_parents(path: &Path, stop: &Path) {
    let mut current = path.parent();
    while let Some(dir) = current {
        if dir == stop || fs::remove_dir(dir).is_err() {
            break;
        }
        current = dir.parent();
    }
}

/// 复检用户确认的清单，再处理仍匹配的项目。
pub fn run_rechecked(
    roots: &scan::Roots,
    include_orphans: bool,
    confirmed: Vec<scan::Item>,
) -> Outcome {
    let fresh = match scan::build(roots, include_orphans) {
        Ok(plan) => plan,
        Err(error) => {
            return Outcome {
                failures: vec![format!("清理前复检失败，未执行删除：{error}")],
                ..Outcome::default()
            };
        }
    };
    let item_key = |item: &scan::Item| (item.group(), item.root.clone(), item.path.clone());
    let mut by_path = HashMap::<_, Vec<_>>::new();
    for item in fresh.items {
        by_path.entry(item_key(&item)).or_default().push(item);
    }

    let total = confirmed.len();
    let mut items = confirmed;
    items.retain_mut(|item| {
        let Some(candidates) = by_path.get(&item_key(item)) else {
            return false;
        };
        let confirmed_ids: HashSet<_> = item.native_ids.iter().cloned().collect();
        if !candidates.iter().any(|candidate| {
            item.lines == candidate.lines
                && confirmed_ids == candidate.native_ids.iter().cloned().collect()
                && same_action(&item.action, &candidate.action)
        }) {
            return false;
        }
        // 扫描生成的删行条件可能包含当前文件里尚未匹配的会话 ID。
        // 执行时只使用用户确认时在这项记录中实际匹配的 ID。
        use scan::Action::*;
        match &mut item.action {
            JsonlLines { ids, .. } | SqliteRows { ids, .. } | Jetbox { ids } => {
                ids.retain(|id| confirmed_ids.contains(id));
            }
            Delete => {}
        }
        true
    });
    let mut outcome = run(&items);
    outcome.changed = total - items.len();
    outcome
}

fn same_action(confirmed: &scan::Action, fresh: &scan::Action) -> bool {
    use scan::Action::*;
    match (confirmed, fresh) {
        (Delete, Delete) | (Jetbox { .. }, Jetbox { .. }) => true,
        (JsonlLines { key: a, .. }, JsonlLines { key: b, .. }) => a == b,
        (SqliteRows { table: a, cols: a_cols, .. }, SqliteRows { table: b, cols: b_cols, .. }) => {
            a == b && a_cols == b_cols
        }
        _ => false,
    }
}

/// 按清单永久删除，并记录每项结果。
pub fn run(items: &[scan::Item]) -> Outcome {
    let mut outcome = Outcome::default();
    for item in items {
        match delete_item(item) {
            Ok(true) => outcome.done += 1,
            Ok(false) => outcome.skipped += 1,
            Err(error) => outcome.failures.push(format!(
                "{} {}（{}）：{error}",
                item.agent.name(),
                item.kind,
                item.path.display()
            )),
        }
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 生成一个临时目录（测试时的工作目录是项目根目录，所以放在 target 下）；测试结束后删除。
    fn sandbox(name: &str) -> PathBuf {
        let dir =
            Path::new("target").join(format!("t3-cleaner-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn recheck_preserves_changed_shared_file_and_ignores_new_items() {
        let dir = tempfile::tempdir_in("target").unwrap();
        let root = dir.path().to_path_buf();
        let roots = scan::Roots {
            t3_db: root.join("statev2.sqlite"),
            claude: root.join("claude"),
            codex: root.join("codex"),
            pi: root.join("pi"),
            antigravity: root.join("antigravity"),
            antigravity_user: root.join("gemini"),
        };
        let db = Connection::open(&roots.t3_db).unwrap();
        db.execute_batch(
            r#"create table orchestration_v2_projection_threads (thread_id, deleted_at, payload_json);
               create table orchestration_v2_projection_provider_threads (thread_id, provider, driver, status, payload_json);
               insert into orchestration_v2_projection_threads values
                   ('a', 'deleted', '{}'), ('b', 'deleted', '{}');
               insert into orchestration_v2_projection_provider_threads values
                   ('a', 'claudeAgent', null, 'idle', '{"nativeThreadRef":{"nativeId":"a"}}'),
                   ('b', 'claudeAgent', null, 'idle', '{"nativeThreadRef":{"nativeId":"b"}}');"#,
        ).unwrap();
        let env = roots.claude.join("session-env");
        fs::create_dir_all(env.join("a")).unwrap();
        fs::create_dir_all(env.join("b")).unwrap();
        let history = roots.claude.join("history.jsonl");
        let records = "{\"sessionId\":\"a\"}\n{\"sessionId\":\"b\"}\n";
        fs::write(&history, records).unwrap();
        let confirmed = scan::build(&roots, true).unwrap().items;

        db.execute_batch("update orchestration_v2_projection_provider_threads set status = 'active' where thread_id = 'a';")
            .unwrap();
        let new_item = roots.claude.join("file-history/b");
        fs::create_dir_all(&new_item).unwrap();

        let outcome = run_rechecked(&roots, true, confirmed);
        assert_eq!((outcome.done, outcome.changed), (1, 2));
        assert!(outcome.failures.is_empty());
        assert!(env.join("a").exists());
        assert!(!env.join("b").exists());
        assert!(new_item.exists());
        assert_eq!(fs::read_to_string(history).unwrap(), records);
    }

    #[test]
    fn recheck_failure_stops_deletion() {
        let dir = tempfile::tempdir_in("target").unwrap();
        let root = dir.path().to_path_buf();
        let roots = scan::Roots {
            t3_db: root.join("missing.sqlite"),
            claude: root.clone(),
            codex: root.clone(),
            pi: root.clone(),
            antigravity: root.clone(),
            antigravity_user: root.clone(),
        };
        let path = root.join("session.jsonl");
        fs::write(&path, "{}").unwrap();
        let outcome = run_rechecked(&roots, true, vec![scan::Item {
            agent: scan::Agent::Claude,
            kind: "会话文件",
            path: path.clone(),
            root,
            action: scan::Action::Delete,
            native_ids: vec!["session".to_owned()],
            size: 2,
            lines: 0,
        }]);
        assert_eq!(outcome.done, 0);
        assert!(outcome.failures[0].contains("复检失败"));
        assert!(path.exists());
    }

    #[test]
    fn removes_lines_and_keeps_the_others() {
        let ids: HashSet<String> = ["a".to_owned()].into_iter().collect();
        let data = b"{\"id\":\"a\"}\n{\"id\":\"b\"}\n{\"id\":\"a\"}\n";
        assert_eq!(without_lines(data, "id", &ids), b"{\"id\":\"b\"}\n");
        // 没有换行结尾的最后一行、无法解析的内容都原样保留。
        assert_eq!(
            without_lines(b"bad\n{\"id\":\"b\"}", "id", &ids),
            b"bad\n{\"id\":\"b\"}"
        );
        // 一条记录被格式化成多行时，也要整条删除，不能只删掉第一行。
        let pretty = b"{\n  \"id\": \"a\",\n  \"note\": \"x\"\n}\n{\"id\":\"b\"}\n";
        assert_eq!(without_lines(pretty, "id", &ids), b"{\"id\":\"b\"}\n");
    }

    #[test]
    fn permanently_deletes_and_preserves_other_records() {
        let dir = sandbox("clean");
        let root = dir.join("claude");
        let session = root.join("session-env/abc").join("state.txt");
        fs::create_dir_all(session.parent().unwrap()).unwrap();
        fs::write(&session, "x").unwrap();
        let history = root.join("history.jsonl");
        fs::write(
            &history,
            "{\"sessionId\":\"abc\"}\n{\"sessionId\":\"zzz\"}\n",
        )
        .unwrap();
        let items = vec![
            scan::Item {
                agent: scan::Agent::Claude,
                kind: "session-env 目录",
                path: root.join("session-env/abc"),
                root: root.clone(),
                action: scan::Action::Delete,
                native_ids: vec!["abc".to_owned()],
                size: 0,
                lines: 0,
            },
            scan::Item {
                agent: scan::Agent::Claude,
                kind: "history.jsonl 中的行",
                path: history.clone(),
                root: root.clone(),
                action: scan::Action::JsonlLines {
                    key: "sessionId",
                    ids: vec!["abc".to_owned()],
                },
                native_ids: vec!["abc".to_owned()],
                size: 0,
                lines: 1,
            },
        ];
        let outcome = run(&items);
        assert_eq!((outcome.done, outcome.failures.len()), (2, 0));
        assert!(!root.join("session-env/abc").exists());
        assert_eq!(
            fs::read_to_string(&history).unwrap(),
            "{\"sessionId\":\"zzz\"}\n"
        );
        let retry = run(&items);
        assert_eq!((retry.done, retry.skipped, retry.failures.len()), (0, 2, 0));
        let _ = fs::remove_dir_all(&dir);
    }
}
