//! Worker rows, progress files, and atomic writes.

use super::{Env, LEGACY_WORKERS_HEADER, WORKERS_HEADER};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt::Display;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerRow {
    pub name: String,
    pub vendor: String,
    pub model: String,
    pub effort: String,
    pub host: String,
    pub session_id: String,
    pub opened: String,
    pub state: String,
    pub title: String,
}

impl WorkerRow {
    pub fn to_line(&self) -> String {
        [
            &self.name,
            &self.vendor,
            &self.model,
            &self.effort,
            &self.host,
            &self.session_id,
            &self.opened,
            &self.state,
            &self.title,
        ]
        .map(String::as_str)
        .join("\t")
    }
}

pub fn project_dir(mail_root: &Path, project: &str) -> PathBuf {
    mail_root.join(format!("project-{project}"))
}

pub fn mailbox_dir(mail_root: &Path, project: &str, name: &str) -> PathBuf {
    project_dir(mail_root, project).join(format!("mailbox-{name}"))
}

pub fn workers_path(mail_root: &Path, project: &str) -> PathBuf {
    project_dir(mail_root, project).join("WORKERS.tsv")
}

pub fn progress_path(mail_root: &Path, project: &str, name: &str) -> PathBuf {
    project_dir(mail_root, project).join(format!(".project-worker/{name}.json"))
}

pub fn read_workers(path: &Path) -> Result<Vec<WorkerRow>, String> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let shown = path.display();
    let text = fs::read_to_string(path).map_err(cannot("read", path))?;
    let mut lines = text.lines();
    let header = lines.next().ok_or_else(|| format!("{shown} is empty"))?;
    let fields = match header.trim_end_matches(['\r', '\n']) {
        WORKERS_HEADER => 9,
        LEGACY_WORKERS_HEADER => 8,
        _ => return Err(format!("{shown} header is {header:?}, want {WORKERS_HEADER:?}")),
    };
    let mut rows = Vec::new();
    for (n, line) in lines.enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let cells: Vec<&str> = line.split('\t').collect();
        if cells.len() != fields {
            return Err(format!("{shown} line {} does not have {fields} fields", n + 2));
        }
        let cell = |i: usize| cells.get(i).copied().unwrap_or("").to_string();
        rows.push(WorkerRow {
            name: cell(0),
            vendor: cell(1),
            model: cell(2),
            effort: cell(3),
            host: cell(4),
            session_id: cell(5),
            opened: cell(6),
            state: cell(7),
            title: cell(8),
        });
    }
    Ok(rows)
}

/// The progress files of one project's mail directory that can be read.
pub(crate) fn progress_files(project_dir: &Path) -> impl Iterator<Item = Progress> {
    let entries = fs::read_dir(project_dir.join(".project-worker"));
    let paths = entries.into_iter().flatten().flatten().map(|e| e.path());
    paths
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .filter_map(|path| load_progress(&path).ok().flatten())
}

/// `WORKERS.tsv` corrected by the progress files. Two Macs share the table over iCloud and may
/// overwrite each other's rows; each worker's progress file is written by its own Mac only, so it
/// decides. A progress file that cannot be read (still syncing) leaves the row as it is.
pub fn read_roster(mail_root: &Path, project: &str) -> Result<Vec<WorkerRow>, String> {
    let mut rows = read_workers(&workers_path(mail_root, project))?;
    let mut found: Vec<Progress> =
        progress_files(&project_dir(mail_root, project)).filter(|progress| progress.project == project).collect();
    found.sort_by(|a, b| (&a.opened, &a.name).cmp(&(&b.opened, &b.name)));
    for progress in &found {
        upsert_row(&mut rows, progress.to_row());
    }
    Ok(rows)
}

pub fn write_workers(path: &Path, rows: &[WorkerRow]) -> Result<(), String> {
    let mut body = format!("{WORKERS_HEADER}\n");
    for row in rows {
        body.push_str(&row.to_line());
        body.push('\n');
    }
    atomic_write(path, body.as_bytes())
}

pub fn upsert_row(rows: &mut Vec<WorkerRow>, row: WorkerRow) {
    match rows.iter_mut().find(|r| r.name == row.name) {
        Some(existing) => *existing = row,
        None => rows.push(row),
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Progress {
    pub project: String,
    pub name: String,
    pub vendor: String,
    #[serde(default)]
    pub job: String,
    #[serde(default)]
    pub title: String,
    pub model: String,
    pub effort: String,
    pub host: String,
    pub session_id: String,
    pub opened: String,
    pub folder: String,
    pub mailbox: String,
    pub reports: String,
    /// `open` (this program started the thread) or `add` (someone else did).
    pub kind: String,
    pub mailbox_ready: bool,
    pub thread_open: bool,
    pub named: bool,
    pub registered: bool,
    pub baselined: bool,
    pub introduced: bool,
    pub closing: bool,
    pub archived: bool,
    pub config_changed: bool,
    pub reloaded: bool,
    pub closed: bool,
    /// An Antigravity open request was placed. A later open must not place another
    /// while that request remains unanswered.
    #[serde(default)]
    pub agy_sent: bool,
    /// File stem of the current pending or completed Antigravity open request.
    #[serde(default)]
    pub agy_open_stem: String,
    /// Unique request identifier of the current Antigravity open request.
    #[serde(default)]
    pub agy_open_request_id: String,
    /// Conversation this Antigravity worker was forked from; empty = started empty.
    #[serde(default)]
    pub fork_from: String,
    /// Whether full session permissions were accepted by Grok Build on open.
    #[serde(default)]
    pub grok_permissions_pushed: bool,
}

impl Progress {
    pub fn fresh(env: &Env, project: &str, name: &str, vendor: &str, kind: &str) -> Self {
        let mailbox = |name| mailbox_dir(&env.mail_root, project, name).display().to_string();
        Self {
            project: project.into(),
            name: name.into(),
            vendor: vendor.into(),
            host: env.hostname.clone(),
            opened: env.now.clone(),
            mailbox: mailbox(name),
            reports: mailbox("controller"),
            kind: kind.into(),
            ..Self::default()
        }
    }

    pub fn row_state(&self) -> &'static str {
        if self.closed {
            "closed"
        } else if self.closing {
            "closing"
        } else if self.kind == "add" && self.baselined || self.kind == "open" && self.introduced {
            "open"
        } else {
            "opening"
        }
    }

    pub fn to_row(&self) -> WorkerRow {
        WorkerRow {
            name: self.name.clone(),
            vendor: self.vendor.clone(),
            model: self.model.clone(),
            effort: self.effort.clone(),
            host: self.host.clone(),
            session_id: self.session_id.clone(),
            opened: self.opened.clone(),
            state: self.row_state().into(),
            title: self.title.clone(),
        }
    }
}

pub fn load_progress(path: &Path) -> Result<Option<Progress>, String> {
    if !path.exists() {
        return Ok(None);
    }
    let text = fs::read_to_string(path).map_err(cannot("read progress", path))?;
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|err| format!("progress {} is not readable ({err})", path.display()))
}

pub fn save_progress(path: &Path, progress: &Progress) -> Result<(), String> {
    let body = serde_json::to_vec_pretty(progress).map_err(|err| format!("cannot encode progress: {err}"))?;
    atomic_write(path, &body)
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(1);
    let parent = path.parent().ok_or_else(|| format!("no parent for {}", path.display()))?;
    fs::create_dir_all(parent).map_err(cannot("create", parent))?;
    let tmp = parent.join(format!(
        ".{}.tmp.{}.{:x}.{:x}",
        path.file_name().and_then(|s| s.to_str()).unwrap_or("file"),
        std::process::id(),
        since_epoch().as_nanos(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    write_tmp(&tmp, bytes)?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o644)).ok();
    fs::rename(&tmp, path).map_err(cannot("replace", path))
}

/// Write a file, mode 0644, that the caller renames into place.
pub(crate) fn write_tmp(tmp: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true).mode(0o644);
    let file = write_with(&options, tmp, bytes).map_err(cannot("write", tmp))?;
    file.sync_all().ok();
    Ok(())
}

pub(crate) fn write_with(options: &fs::OpenOptions, path: &Path, bytes: &[u8]) -> io::Result<fs::File> {
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    Ok(file)
}

/// `cannot <verb> <path>: <error>`
pub(crate) fn cannot<'a, E: Display>(verb: &'a str, path: &'a Path) -> impl FnOnce(E) -> String + 'a {
    move |err| format!("cannot {verb} {}: {err}", path.display())
}

pub(crate) fn since_epoch() -> Duration {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default()
}

pub fn now_rfc3339() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

pub fn target_id(project: &str, name: &str) -> String {
    format!("{project}.{name}")
}

pub fn shell_quote(value: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-:".contains(c);
    if value.chars().all(plain) {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

/// A JSON string without the space around it, when anything is left.
pub(crate) fn text(value: Option<&Value>) -> Option<&str> {
    value?.as_str().map(str::trim).filter(|s| !s.is_empty())
}

/// The first 500 characters of an answer, for an error message.
pub(crate) fn clip(text: &str) -> String {
    match text.char_indices().nth(500) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}
