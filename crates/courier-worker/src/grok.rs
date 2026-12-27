//! Grok Build agent-host dialogue.
//!
//! Messages in, messages out. The Unix socket is spoken only by `curl_post`,
//! with HTTP/2 prior knowledge. A non-200
//! answer, an unknown shape, or a missing socket stops the caller. This module
//! does not retry and does not open a window.

use crate::model::{cannot, text};
use rusqlite::{Connection, OpenFlags, Row};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Window `owningClientInstanceId` wrapper that never prints its value in `Debug` or `Display`.
#[derive(Clone, PartialEq, Eq)]
pub struct RedactedOwnerId(String);

impl RedactedOwnerId {
    pub fn new(raw: impl Into<String>) -> Self {
        Self(raw.into())
    }

    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for RedactedOwnerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RedactedOwnerId([REDACTED])")
    }
}

impl fmt::Display for RedactedOwnerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// Row number, session, and the window that opened it. The owner is never empty.
pub type OwnerRow = (i64, String, RedactedOwnerId);

pub fn redact_owner_ids(rows: &[OwnerRow], text: &str) -> String {
    rows.iter().fold(text.to_string(), |text, (_, _, owner)| text.replace(owner.expose(), "[REDACTED]"))
}

/// Open `db_path` strictly read-only and read ONLY `agentHostDaemon:execConfig:<session>` rows.
/// Encryption keys or any non-`execConfig` rows in `ItemTable` are never selected.
pub fn read_exec_config_owners(db_path: &Path) -> Result<Vec<OwnerRow>, String> {
    if !db_path.is_file() {
        return Err(format!(
            "Grok Build daemon database is missing: {} (open one conversation in Grok Build first)",
            db_path.display()
        ));
    }
    let read_only = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(db_path, read_only)
        .map_err(|err| format!("cannot open Grok Build database read-only: {err}"))?;
    let mut stmt = conn
        .prepare(
            "SELECT rowid, key, CAST(value AS TEXT) FROM ItemTable \
             WHERE key LIKE 'agentHostDaemon:execConfig:%' \
             ORDER BY rowid DESC",
        )
        .map_err(|err| format!("cannot query Grok Build execConfig entries: {err}"))?;
    let rows = stmt
        .query_map([], |row| Ok(owner_row(row)))
        .map_err(|err| format!("cannot read Grok Build execConfig entries: {err}"))?;
    rows.filter_map(Result::transpose)
        .collect::<Result<_, _>>()
        .map_err(|err| format!("error stepping Grok Build execConfig entries: {err}"))
}

fn owner_row(row: &Row) -> Option<OwnerRow> {
    let key: String = row.get(1).ok()?;
    let session = key.strip_prefix("agentHostDaemon:execConfig:")?;
    let value: String = row.get(2).ok()?;
    let value: Value = serde_json::from_str(&value).ok()?;
    let owner = RedactedOwnerId::new(text(value.get("owningClientInstanceId"))?);
    let rowid = row.get(0).unwrap_or(0);
    (!session.trim().is_empty()).then(|| (rowid, session.into(), owner))
}

/// Orders the times of `ListSessions`: nanoseconds for numbers and protobuf times, the first 14
/// digits for RFC 3339 texts.
fn time_rank(value: Option<&Value>) -> i128 {
    const NANOS: i128 = 1_000_000_000;
    let int = |v: &Value| v.as_i64().or_else(|| v.as_str()?.parse().ok()).unwrap_or(0);
    match value {
        Some(Value::Number(n)) => i128::from(n.as_i64().unwrap_or(0)) * NANOS,
        Some(Value::String(s)) => {
            let s = s.trim();
            if let Ok(secs) = s.parse::<i128>() {
                return secs * NANOS;
            }
            let digits: String = s.chars().filter(char::is_ascii_digit).take(14).collect();
            let is_date = s.len() >= 19 && s.as_bytes()[4] == b'-' && s.as_bytes()[7] == b'-';
            if is_date && digits.len() == 14 {
                digits.parse().unwrap_or(0)
            } else {
                0
            }
        }
        Some(time @ Value::Object(_)) => {
            i128::from(int(&time["seconds"])) * NANOS + i128::from(int(&time["nanos"]))
        }
        _ => 0,
    }
}

/// Select the running Grok Build window's `owningClientInstanceId`, preferring the most recently
/// updated non-archived conversation opened by the window itself (excluding sessions opened by
/// `worker open`). Works across app restarts and on any host without a hardcoded session UUID.
pub fn pick_active_window_owner(
    rows: &[OwnerRow],
    list_sessions: Option<&Value>,
    tool_opened_sessions: &BTreeSet<String>,
) -> Result<RedactedOwnerId, String> {
    // Archived sessions rank 0, unknown ones 1, live ones 2.
    let mut sessions: BTreeMap<&str, (u8, i128)> = BTreeMap::new();
    let listed = list_sessions.and_then(|list| list.get("sessions")?.as_array());
    for session in listed.into_iter().flatten() {
        let Some(id) = field_str(session, "sessionId", "session_id") else {
            continue;
        };
        let marks = session.get("marks");
        let archived = marks.and_then(|m| field(m, "archivedAtMs", "archived_at_ms"));
        let time = match time_rank(field(session, "updatedAt", "updated_at")) {
            updated @ 1.. => updated,
            _ => time_rank(field(session, "createdAt", "created_at")),
        };
        sessions.insert(id, (if archived.is_some() { 0 } else { 2 }, time));
    }
    rows.iter()
        .max_by_key(|(rowid, id, _)| {
            let by_window = !tool_opened_sessions.contains(id);
            (by_window, sessions.get(id.as_str()).copied().unwrap_or((1, 0)), *rowid)
        })
        .map(|(_, _, owner)| owner.clone())
        .ok_or_else(|| {
            "no Grok Build window owner found in data.sqlite (open one conversation in Grok Build first)"
                .to_string()
        })
}

/// Candidate owner IDs to try when refreshing permissions before `worker send`:
/// active window owner first, then the session's persisted `execConfig` owner if distinct.
pub fn resolve_repush_owners_for_session(
    rows: &[OwnerRow],
    session_id: &str,
    list_sessions: Option<&Value>,
    tool_opened_sessions: &BTreeSet<String>,
) -> Result<Vec<RedactedOwnerId>, String> {
    let active = pick_active_window_owner(rows, list_sessions, tool_opened_sessions)?;
    let own = rows.iter().find(|(_, id, _)| id == session_id);
    let own = own.map(|(_, _, owner)| owner.clone()).filter(|owner| *owner != active);
    Ok([active].into_iter().chain(own).collect())
}

pub fn new_session_id() -> Result<String, String> {
    let output =
        Command::new("/usr/bin/uuidgen").output().map_err(|err| format!("cannot run /usr/bin/uuidgen: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("uuidgen failed: {}", stderr.trim()));
    }
    let id = String::from_utf8_lossy(&output.stdout).trim().to_ascii_lowercase();
    if id.len() != 36 || !id.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
        return Err(format!("uuidgen returned {id:?}"));
    }
    Ok(id)
}

pub fn require_socket(path: &Path) -> Result<(), String> {
    if path.exists() {
        return Ok(());
    }
    Err(format!("grok socket is missing: {} (no window will be opened)", path.display()))
}

/// The sidebar file is read and never written. A missing folder is a refusal
/// before any session is created.
pub fn folder_known(sidebar: &Path, folder: &Path) -> Result<(), String> {
    const HINT: &str = "open the folder once in Grok Build";
    let (shown, unknown) = (sidebar.display(), folder.display());
    if !sidebar.is_file() {
        return Err(format!("folder {unknown} is not in the Grok Build sidebar ({shown}); {HINT}"));
    }
    let content = std::fs::read_to_string(sidebar).map_err(cannot("read sidebar", sidebar))?;
    let value: Value =
        serde_json::from_str(&content).map_err(|err| format!("sidebar {shown} is not JSON ({err}); {HINT}"))?;
    let workspaces = value
        .get("workspaces")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("sidebar {shown} has no workspaces array; {HINT}"))?;
    let (wanted, wanted_real) = (normalize(folder), folder.canonicalize().ok());
    let is_wanted = |path: &Path| {
        normalize(path) == wanted || wanted_real.is_some() && path.canonicalize().ok() == wanted_real
    };
    let mut paths = workspaces.iter().filter_map(|item| item.get("path")?.as_str());
    if paths.any(|path| is_wanted(Path::new(path))) {
        return Ok(());
    }
    Err(format!("folder {unknown} is not in the Grok Build sidebar; {HINT}"))
}

fn normalize(path: &Path) -> PathBuf {
    match path.to_string_lossy().trim_end_matches('/') {
        "" => PathBuf::from("/"),
        trimmed => PathBuf::from(trimmed),
    }
}

mod bodies;
mod http;
pub use bodies::*;
pub use http::curl_post;

#[cfg(test)]
mod tests;
