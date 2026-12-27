//! Project list, worker rows, and the progress file a retry continues from.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const EFFORTS: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh"];
pub const WORKERS_HEADER: &str = "name\tvendor\tmodel\teffort\thost\tsession_id\topened\tstate\ttitle";
pub const LEGACY_WORKERS_HEADER: &str = "name\tvendor\tmodel\teffort\thost\tsession_id\topened\tstate";

#[derive(Debug, Clone)]
pub struct Env {
    pub projects_file: PathBuf,
    pub mail_root: PathBuf,
    pub ws_url: String,
    pub courier_config: PathBuf,
    pub courier_bin: PathBuf,
    /// Host selector from `--host` (or detected `hostname`).
    pub host: String,
    pub home: PathBuf,
    pub hostname: String,
    pub now: String,
    /// Grok Build agent-host socket. Tests must not point this at the live socket.
    pub grok_socket: PathBuf,
    /// Sidebar file. Read only; tests must not point this at the live file.
    pub grok_sidebar: PathBuf,
    /// Grok Build agent-host SQLite DB (`data.sqlite`). Read only (`execConfig:*` only).
    pub grok_db: PathBuf,
    /// Directory the Antigravity opener watches.
    pub agy_requests: PathBuf,
    /// How long to wait for an opener answer. Production uses 60.
    pub agy_wait_secs: u64,
}

#[derive(Debug, Clone)]
pub struct Project {
    pub name: String,
    pub label: Option<String>,
    pub state: String,
    /// Dynamic folder columns keyed by `<host>` from `folder_<host>` (or `""` for plain `folder`).
    pub folders: BTreeMap<String, String>,
}

fn normalize_host_token(raw: &str) -> String {
    let trimmed = raw.trim();
    let without_local =
        trimmed.strip_suffix(".local").or_else(|| trimmed.strip_suffix(".LOCAL")).unwrap_or(trimmed);
    without_local.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_lowercase()).collect()
}

impl Project {
    pub fn resolve_folder_column<'a>(&'a self, raw_host: &str) -> Result<(&'a str, &'a str), String> {
        let host = raw_host.trim();
        let wanted = normalize_host_token(host);
        let columns = || self.folders.iter().map(|(k, v)| (k.as_str(), v.as_str()));
        let named = || columns().filter(|(key, _)| !key.is_empty());
        if !wanted.is_empty() {
            let same = named()
                .find(|(key, _)| key.eq_ignore_ascii_case(host))
                .or_else(|| named().find(|(key, _)| normalize_host_token(key) == wanted));
            if let Some(hit) = same {
                return Ok(hit);
            }
            let mut similar = named().filter(|(key, _)| {
                let key = normalize_host_token(key);
                !key.is_empty() && (key.ends_with(&wanted) || (key.len() >= 3 && wanted.contains(&key)))
            });
            if let (3.., Some(hit), None) = (wanted.len(), similar.next(), similar.next()) {
                return Ok(hit);
            }
        }
        if let (1, Some(folder)) = (self.folders.len(), self.folders.get("")) {
            return Ok(("folder", folder));
        }
        let shown: Vec<String> = columns()
            .map(|(key, _)| match key {
                "" => "folder".to_string(),
                key => format!("folder_{key}"),
            })
            .collect();
        Err(format!("cannot match host {raw_host:?} to any folder column ({}); set --host", shown.join(", ")))
    }

    pub fn display_label(&self) -> &str {
        self.label.as_deref().map(str::trim).filter(|label| !matches!(*label, "" | "-")).unwrap_or(&self.name)
    }

    pub fn folder(&self, env: &Env) -> Result<PathBuf, String> {
        let (key, raw) = self.resolve_folder_column(&env.host)?;
        if matches!(raw, "" | "-") {
            let host = if key == "folder" { "" } else { &format!("_{key}") };
            return Err(format!("project {} has an empty folder{host}", self.name));
        }
        let folder = expand_tilde(raw, &env.home)?;
        if !folder.is_dir() {
            return Err(format!("project folder does not exist: {}", folder.display()));
        }
        Ok(folder)
    }
}

fn expand_tilde(raw: &str, home: &Path) -> Result<PathBuf, String> {
    if raw == "~" {
        return Ok(home.to_path_buf());
    }
    match raw.strip_prefix("~/") {
        Some(rest) => Ok(home.join(rest)),
        None if raw.starts_with('/') => Ok(PathBuf::from(raw)),
        None => Err(format!("folder must be absolute or start with ~/: {raw}")),
    }
}

pub fn load_projects(path: &Path) -> Result<Vec<Project>, String> {
    let text = fs::read_to_string(path).map_err(cannot("read projects", path))?;
    let mut lines = text.lines();
    let header = lines.next().ok_or_else(|| format!("projects file is empty: {}", path.display()))?;
    let columns: Vec<&str> = header.split('\t').map(str::trim).collect();
    let position = |name: &str| columns.iter().position(|column| *column == name);
    let required = |name| position(name).ok_or_else(|| format!("projects file has no {name} column"));
    let (name, state, label) = (required("project")?, required("state")?, position("label"));
    let folders: Vec<(usize, String)> = columns
        .iter()
        .enumerate()
        .filter_map(|(i, column)| match column.strip_prefix("folder")? {
            "" => Some((i, String::new())),
            host => Some((i, host.strip_prefix('_').filter(|h| !h.is_empty())?.to_ascii_lowercase())),
        })
        .collect();
    if folders.is_empty() {
        return Err("projects file has no folder_<host> column".into());
    }
    let mut out: Vec<Project> = Vec::new();
    for (n, line) in lines.enumerate().filter(|(_, line)| !line.trim().is_empty()) {
        let cells: Vec<&str> = line.split('\t').map(str::trim).collect();
        let cell = |i: usize| cells.get(i).copied().unwrap_or("").to_string();
        let project = Project {
            name: cell(name),
            label: label.map(cell).filter(|s| !matches!(s.as_str(), "" | "-")),
            state: cell(state),
            folders: folders.iter().map(|(i, host)| (host.clone(), cell(*i))).collect(),
        };
        if project.name.is_empty() {
            return Err(format!("projects file line {} has an empty project", n + 2));
        }
        if out.iter().any(|p| p.name == project.name) {
            return Err(format!("duplicate project {}", project.name));
        }
        out.push(project);
    }
    Ok(out)
}

pub fn require_on<'a>(projects: &'a [Project], name: &str) -> Result<&'a Project, String> {
    validate_label("project", name)?;
    let project = projects
        .iter()
        .find(|p| p.name == name)
        .ok_or_else(|| format!("project {name} is not in the project list"))?;
    if project.state != "on" {
        return Err(format!("project {name} is not on (state {})", project.state));
    }
    Ok(project)
}

/// Starts with a letter or digit and goes on with those or one of `more`.
fn is_plain(value: &str, more: &str) -> bool {
    value.starts_with(|c: char| c.is_ascii_alphanumeric())
        && value.chars().all(|c| c.is_ascii_alphanumeric() || more.contains(c))
}

pub fn validate_label(kind: &str, value: &str) -> Result<(), String> {
    let max = if kind == "project" { 32 } else { 31 };
    if value.is_empty() || value.len() > max {
        return Err(format!("{kind} length must be 1..={max}"));
    }
    if !is_plain(value, "_-") {
        return Err(format!("{kind} {value:?} must match [A-Za-z0-9][A-Za-z0-9_-]* (no dots)"));
    }
    Ok(())
}

pub fn validate_session(value: &str) -> Result<(), String> {
    if value.is_empty() || value.len() > 128 || value.contains("..") {
        return Err("session id length must be 1..=128 and must not contain '..'".into());
    }
    if !is_plain(value, "._:-") {
        return Err(format!("session id {value:?} has a disallowed character"));
    }
    Ok(())
}

pub fn validate_model(value: &str) -> Result<(), String> {
    if value.is_empty() || value.len() > 128 {
        return Err("model length must be 1..=128".into());
    }
    if value.starts_with('-') || value.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("model must not start with '-' or contain whitespace".into());
    }
    Ok(())
}

pub fn validate_effort(value: &str) -> Result<(), String> {
    if !EFFORTS.contains(&value) {
        return Err(format!("effort {value:?} is not one of {}", EFFORTS.join(", ")));
    }
    Ok(())
}

pub fn validate_ws_url(url: &str) -> Result<(), String> {
    let rest = url.strip_prefix("ws://").ok_or_else(|| format!("WebSocket URL must use ws://, got {url}"))?;
    let (host, port) = rest.rsplit_once(':').unwrap_or((rest, ""));
    if port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) {
        return Err(format!("WebSocket URL must specify an explicit port: {url}"));
    }
    if !matches!(host, "127.0.0.1" | "localhost" | "[::1]" | "::1") {
        return Err(format!("WebSocket URL must be loopback (127.0.0.1, localhost, or ::1): {url}"));
    }
    Ok(())
}

mod store;
pub use store::*;

#[cfg(test)]
mod tests;
