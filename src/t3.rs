//! 读取 T3 Code 自己的数据库（只读），找出已删除的会话以及它们在各智能体中的原生会话。

use std::path::Path;

use rusqlite::Connection;
use serde_json::Value;

use crate::scan;

/// T3 中的一个会话。
#[derive(Clone, Debug)]
pub struct Thread {
    pub id: String,
    pub title: Option<String>,
    pub deleted: bool,
    /// 父会话和根会话（子会话、分叉出的会话才有）。
    pub parent: Option<String>,
    pub root: Option<String>,
}

/// 某个 T3 会话在某个智能体中的原生会话。
#[derive(Clone, Debug)]
pub struct Native {
    pub thread: String,
    /// 智能体的驱动名，例如 `claudeAgent`、`codex`、`pi`、`antigravity`。
    pub driver: String,
    pub native_id: String,
    pub status: String,
}

#[derive(Clone, Debug, Default)]
pub struct T3 {
    pub threads: Vec<Thread>,
    pub natives: Vec<Native>,
}

fn text(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_owned)
}

/// 只读方式打开 T3 的数据库。
pub fn open(db: &Path) -> Result<Connection, String> {
    if !db.is_file() {
        return Err(format!("找不到 T3 数据库：{}", db.display()));
    }
    scan::open_readable(db).map_err(|e| format!("无法打开 T3 数据库 {}：{e}", db.display()))
}

/// 读取全部会话和原生会话。T3 的数据库不会被改动。
pub fn load(db: &Path) -> Result<T3, String> {
    let con = open(db)?;
    let mut t3 = T3::default();
    let mut query = con
        .prepare("select thread_id, deleted_at is not null, payload_json from orchestration_v2_projection_threads")
        .map_err(|e| format!("读取 T3 会话失败：{e}"))?;
    let mut rows = query.query([]).map_err(|e| e.to_string())?;
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let id: String = row.get(0).map_err(|e| e.to_string())?;
        let deleted: bool = row.get(1).map_err(|e| e.to_string())?;
        let payload: String = row.get(2).map_err(|e| e.to_string())?;
        let value: Value = serde_json::from_str(&payload).map_err(|e| format!("会话 {id} 的数据无法解析：{e}"))?;
        t3.threads.push(Thread {
            id,
            title: text(&value, "title").filter(|title| !title.trim().is_empty()),
            deleted,
            parent: value.get("lineage").and_then(|l| text(l, "parentThreadId")),
            root: value.get("lineage").and_then(|l| text(l, "rootThreadId")),
        });
    }

    let mut query = con
        .prepare(
            "select thread_id, provider, driver, status, payload_json from orchestration_v2_projection_provider_threads",
        )
        .map_err(|e| format!("读取 T3 原生会话失败：{e}"))?;
    let mut rows = query.query([]).map_err(|e| e.to_string())?;
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let thread: String = row.get(0).map_err(|e| e.to_string())?;
        let provider: String = row.get(1).map_err(|e| e.to_string())?;
        let driver: Option<String> = row.get(2).map_err(|e| e.to_string())?;
        let status: String = row.get(3).map_err(|e| e.to_string())?;
        let payload: String = row.get(4).map_err(|e| e.to_string())?;
        let value: Value = serde_json::from_str(&payload).map_err(|e| e.to_string())?;
        let native_id = value.get("nativeThreadRef").and_then(|n| text(n, "nativeId")).unwrap_or_default();
        if !native_id.is_empty() {
            t3.natives.push(Native { thread, driver: driver.unwrap_or(provider), native_id, status });
        }
    }
    Ok(t3)
}
