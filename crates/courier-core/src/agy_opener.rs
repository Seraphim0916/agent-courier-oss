//! Event-driven Antigravity project worker opener, archiver, and `agy-sidecar` bridge supervisor.

use crate::config::{AdapterConfig, CourierConfig};
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tokio::time::Instant;
use url::Url;

const MAX_HTTP_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_REQUEST_FILE_BYTES: u64 = 1024 * 1024;
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
const EVENT_DEBOUNCE: Duration = Duration::from_millis(50);
const PARTIAL_JSON_RETRY_DELAY: Duration = Duration::from_millis(150);
const BRIDGE_STOP_TIMEOUT: Duration = Duration::from_secs(2);

/// Wrapper around `ANTIGRAVITY_CSRF_TOKEN` that never prints or logs its value.
#[derive(Clone)]
pub struct RedactedToken(String);

impl RedactedToken {
    pub fn new(raw: impl Into<String>) -> Self {
        Self(raw.into())
    }

    pub fn from_env() -> Result<Self> {
        let val = std::env::var("ANTIGRAVITY_CSRF_TOKEN")
            .map_err(|_| anyhow!("missing ANTIGRAVITY_CSRF_TOKEN in environment"))?;
        if val.trim().is_empty() {
            bail!("ANTIGRAVITY_CSRF_TOKEN in environment is empty");
        }
        Ok(Self(val))
    }

    pub(crate) fn expose(&self) -> &str {
        &self.0
    }

    /// Strip any accidental occurrence of the raw token from arbitrary text.
    pub fn redact(&self, input: &str) -> String {
        // An empty token would match between all characters.
        match self.0.as_str() {
            "" => input.to_string(),
            token => input.replace(token, "[REDACTED]"),
        }
    }
}

impl fmt::Debug for RedactedToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RedactedToken([REDACTED])")
    }
}

impl fmt::Display for RedactedToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

#[derive(Debug, Clone)]
pub struct OpenerConfig {
    pub requests_dir: PathBuf,
    pub projects_dir: PathBuf,
    pub courier_config: PathBuf,
    pub courier_bin: Option<PathBuf>,
    pub transcript_root: PathBuf,
    pub conversations_dir: PathBuf,
    pub agentapi_bin: String,
    pub ls_address: String,
    pub csrf_token: RedactedToken,
    pub host_target_id: Option<String>,
    pub host_bridge_socket: Option<PathBuf>,
}

/// Default request directory shared by `bridge agy-opener` and `worker open`.
pub fn default_opener_requests_dir(home: &Path) -> PathBuf {
    home.join(".local/state/project-worker/agy-requests")
}

/// Configuration for running an isolated opener supervisor inside `bridge ... agy-sidecar`.
#[derive(Debug, Clone)]
pub struct EmbeddedOpenerSpec {
    pub requests_dir: PathBuf,
    pub projects_dir: PathBuf,
    pub courier_config: PathBuf,
    pub courier_bin: Option<PathBuf>,
    pub transcript_root: PathBuf,
    pub conversations_dir: PathBuf,
    pub agentapi_bin: String,
    pub host_target_id: String,
    pub host_bridge_socket: PathBuf,
}

/// Handle controlling an isolated opener task spawned inside `bridge ... agy-sidecar`.
pub struct EmbeddedOpenerHandle {
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    join: tokio::task::JoinHandle<()>,
}

impl EmbeddedOpenerHandle {
    pub async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(4), self.join).await;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchedProject {
    pub id: String,
    pub name: String,
    pub matched_folder: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub project: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<String>,
    pub folder: String,
    pub name: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    pub prompt: String,
    /// Fork this conversation (same Antigravity project) instead of starting an empty one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork_from: Option<String>,
    /// Step to fork at; omitted = the end of the last finished turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork_at_step: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub project: String,
    pub name: String,
    #[serde(default)]
    pub title: Option<String>,
    pub conversation_id: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct OpenAnswer {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archived: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl OpenAnswer {
    fn error_for(req: Option<&OpenRequest>, msg: String) -> Self {
        Self {
            request_id: req.and_then(|r| r.request_id.clone()),
            project: req.map(|r| r.project.clone()),
            name: req.map(|r| r.name.clone()),
            model: req.and_then(|r| r.model.clone()),
            error: Some(msg),
            ..Self::default()
        }
    }
}

pub const MAX_CONVERSATION_TITLE_CHARS: usize = 80;

pub fn format_conversation_title(project: &str, name: &str) -> String {
    format!("{} \u{00b7} {} (Antigravity)", project.trim(), name.trim())
}

pub fn resolve_conversation_title(
    project: &str,
    name: &str,
    explicit_title: Option<&str>,
) -> Result<String, String> {
    let Some(raw) = explicit_title else {
        return Ok(format_conversation_title(project, name));
    };
    if raw.chars().any(char::is_control) {
        return Err("request field 'title' must not contain control characters".to_string());
    }
    let title = raw.trim();
    if title.is_empty() {
        return Err("request field 'title' must not be empty when provided".to_string());
    }
    if title.chars().count() > MAX_CONVERSATION_TITLE_CHARS {
        return Err(format!("request field 'title' exceeds {MAX_CONVERSATION_TITLE_CHARS}-character limit"));
    }
    Ok(title.to_string())
}

/// The text without surrounding blanks, unless nothing is left.
fn trimmed(text: Option<&str>) -> Option<&str> {
    text.map(str::trim).filter(|text| !text.is_empty())
}

fn request_stem(request_path: &Path) -> Option<&str> {
    let file_name = request_path.file_name()?.to_str()?;
    if file_name.starts_with('.') || file_name.ends_with(".answer.json") {
        return None;
    }
    let stem = file_name.strip_suffix(".json")?;
    (!stem.is_empty() && !stem.ends_with(".claim")).then_some(stem)
}

pub fn answer_path_for_request(request_path: &Path) -> Option<PathBuf> {
    let stem = request_stem(request_path)?;
    Some(request_path.with_file_name(format!("{stem}.answer.json")))
}

pub fn claim_path_for_request(request_path: &Path) -> Option<PathBuf> {
    let stem = request_stem(request_path)?;
    Some(request_path.with_file_name(format!("{stem}.claim")))
}

fn candidate_folder_paths(raw: &str, home_override: Option<&Path>) -> Result<BTreeSet<PathBuf>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("folder path is empty");
    }
    let base = if trimmed.starts_with("file://") {
        let parsed = Url::parse(trimmed).with_context(|| format!("invalid folder URI '{trimmed}'"))?;
        parsed.to_file_path().map_err(|()| anyhow!("cannot convert folder URI '{trimmed}' to local path"))?
    } else if trimmed == "~" || trimmed.starts_with("~/") {
        let home = home_override.map(Path::to_path_buf);
        let home = home
            .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
            .ok_or_else(|| anyhow!("HOME is not set for '~' expansion"))?;
        trimmed.strip_prefix("~/").map_or_else(|| home.clone(), |rest| home.join(rest))
    } else {
        PathBuf::from(trimmed)
    };
    let lexical = crate::config::normalize_lexical(&base);
    let canonical = fs::canonicalize(&lexical).ok();
    Ok(canonical.into_iter().chain([lexical]).collect())
}

fn extract_resource_uris(doc: &Value) -> impl Iterator<Item = &str> {
    let resources = doc["projectResources"]["resources"].as_array();
    resources
        .into_iter()
        .flatten()
        .flat_map(|item| [&item["folderUri"], &item["gitFolder"]["folderUri"]])
        .filter_map(Value::as_str)
}

/// The greatest is the best: not a sidecar, then the exact project name, then the lowest ID.
type ProjectRank = (bool, bool, Reverse<String>);

/// Find the existing Antigravity project in `projects_dir` (`~/.gemini/config/projects/*.json`)
/// whose resource matches `folder`. Strictly read-only; never creates a project.
pub fn find_project_for_folder(
    projects_dir: &Path,
    folder: &str,
    preferred_name: Option<&str>,
    home_override: Option<&Path>,
) -> Result<MatchedProject> {
    let wanted = candidate_folder_paths(folder, home_override)?;
    let entries = fs::read_dir(projects_dir)
        .with_context(|| format!("cannot read Antigravity projects directory '{}'", projects_dir.display()))?;
    let mut best: Option<(ProjectRank, MatchedProject)> = None;
    for path in entries.flatten().map(|entry| entry.path()) {
        if path.extension().is_none_or(|ext| ext != "json")
            || !fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file())
        {
            continue;
        }
        let raw = fs::read_to_string(&path).unwrap_or_default();
        let doc: Value = serde_json::from_str(&raw).unwrap_or_default();
        let Some(id) = doc["id"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        let name = doc["name"].as_str().unwrap_or("");
        let hit = extract_resource_uris(&doc)
            .filter_map(|uri| candidate_folder_paths(uri, home_override).ok())
            .find_map(|paths| wanted.intersection(&paths).next().cloned());
        let Some(matched_folder) = hit else {
            continue;
        };
        let rank = (doc["sidecar"].is_null(), preferred_name == Some(name), Reverse(id.to_string()));
        if best.as_ref().is_none_or(|(top, _)| rank >= *top) {
            let project = MatchedProject { id: id.to_string(), name: name.to_string(), matched_folder };
            best = Some((rank, project));
        }
    }
    best.map(|(_, project)| project).ok_or_else(|| {
        anyhow!(
            "no Antigravity project found for folder '{folder}': open this folder once in Antigravity first (agy-opener creates no project)"
        )
    })
}

mod archive;
mod bridges;
mod open;
mod rpc;
mod run;

pub use rpc::validate_loopback_ls_address;
pub use run::{run_opener, run_opener_until_shutdown, spawn_embedded_opener};

#[cfg(test)]
mod tests;
