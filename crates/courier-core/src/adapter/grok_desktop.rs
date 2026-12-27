//! Grok Build desktop bridge (`desktop ls` / `desktop send`). Never passes `--force`
//! and never puts message text on argv.

use crate::adapter::grok_agents_window::{decode_window_marker_batch, AgentsWindowPath, SendOptions};
use crate::adapter::{apply_clean_agent_env, collect_output, unconfirmed};
use crate::fs_sec::validate_safe_session_id;
use crate::{
    AdapterDeliverOutcome, AdapterOutcomeKind, CheckStartedRequest, CourierAdapter, DeliverRequest,
    StartedEvidence,
};
use anyhow::{anyhow, bail, Result};
use async_trait::async_trait;
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

pub const DEFAULT_GROK_DESKTOP_CLI: &str = "/Applications/Grok Build.app/Contents/Resources/app/bin/cursor";
const MARKER_PREFIX: &str = "gbd";
const MAX_CLI_OUTPUT_BYTES: u64 = 512 * 1024;

/// One thread row from `desktop ls --json`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct DesktopThread {
    pub id: String,
    #[serde(default)]
    pub title: String,
    pub status: String,
    #[serde(rename = "lastUpdatedAt")]
    pub last_updated_at: i64,
}

#[derive(Debug, Deserialize)]
struct SendResponse {
    status: String,
    message: Option<String>,
    reason: Option<String>,
    #[serde(rename = "threadId")]
    thread_id: Option<String>,
}

/// How the batch reached the thread, encoded in the deliver marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendMode {
    Submitted,
    Queued,
}

/// Decoded deliver marker: `gbd:<s|q>:<baseline lastUpdatedAt ms>:<batch_id>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliverMarker {
    pub mode: SendMode,
    pub baseline_ms: i64,
    pub batch_id: String,
}

impl DeliverMarker {
    pub fn encode(&self) -> String {
        let m = match self.mode {
            SendMode::Submitted => "s",
            SendMode::Queued => "q",
        };
        format!("{MARKER_PREFIX}:{m}:{}:{}", self.baseline_ms, self.batch_id)
    }

    pub fn decode(raw: &str) -> Option<Self> {
        let parts: Vec<_> = raw.splitn(4, ':').collect();
        let [MARKER_PREFIX, mode, baseline_ms, batch_id] = parts[..] else {
            return None;
        };
        let mode = match mode {
            "s" => SendMode::Submitted,
            "q" => SendMode::Queued,
            _ => return None,
        };
        let baseline_ms = baseline_ms.parse().ok()?;
        (!batch_id.is_empty()).then(|| Self { mode, baseline_ms, batch_id: batch_id.to_string() })
    }
}

/// Parse `desktop ls --json` output (a pretty-printed JSON array).
pub fn parse_threads(stdout: &str) -> Result<Vec<DesktopThread>> {
    let value: serde_json::Value =
        serde_json::from_str(stdout.trim()).map_err(|e| anyhow!("desktop ls output is not JSON: {e}"))?;
    if value["status"] == "error" {
        if let Some(msg) = value["message"].as_str() {
            bail!("desktop ls error: {msg}");
        }
    }
    serde_json::from_value(value).map_err(|e| anyhow!("desktop ls output is not a thread list: {e}"))
}

/// Classify the result of `desktop send <id> --stdin --json`.
/// `code == None` means the CLI was killed after `timeout_ms`.
pub fn classify_send(code: Option<i32>, stdout: &str, stderr: &str) -> (AdapterOutcomeKind, String) {
    use AdapterOutcomeKind::*;
    let Some(code) = code else {
        let evidence = "desktop send timed out; the message may have been submitted";
        return (DeliveryUncertain, evidence.to_string());
    };
    let Ok(resp) = serde_json::from_str::<SendResponse>(stdout.trim()) else {
        let why = stderr.trim();
        let evidence = format!("desktop send output unparseable (exit {code}): {why}");
        return (DeliveryUncertain, evidence);
    };
    let thread = resp.thread_id.unwrap_or_default();
    match resp.status.as_str() {
        "submitted" if code == 0 => (TransportAccepted, format!("desktop bridge submitted to thread {thread}")),
        "queued" if code == 0 => (
            Queued,
            format!("desktop bridge queued in thread {thread} (agent running; submits when the turn ends)"),
        ),
        "timeout" => (
            DeliveryUncertain,
            "desktop did not confirm the message before timeout; it may have been submitted".to_string(),
        ),
        "unknown-thread" => {
            (SessionNotLoaded, "desktop bridge reports the thread is no longer available".to_string())
        }
        "not-sendable" => {
            let reason = resp.reason.unwrap_or_default();
            let evidence = format!("desktop bridge reports the thread is not sendable: {reason}");
            (SessionNotLoaded, evidence)
        }
        "error" => {
            let msg = resp.message.unwrap_or_default();
            let kind = classify_send_error(&msg);
            (kind, format!("desktop send error: {msg}"))
        }
        other => (DeliveryUncertain, format!("desktop send returned unexpected status '{other}' (exit {code})")),
    }
}

/// Errors raised by the CLI before it reaches the bridge socket prove nothing was sent.
/// Anything else (socket timeout, invalid JSON reply, HTTP error, reset) stays uncertain.
fn classify_send_error(msg: &str) -> AdapterOutcomeKind {
    let pre_send = [
        "desktop instance found",
        "was not found",
        "is ambiguous",
        "message text is empty",
        "Desktop bridge is disabled",
        "missing required argument",
        "connect ENOENT",
        "connect ECONNREFUSED",
        "connect EACCES",
    ];
    if pre_send.iter().any(|needle| msg.contains(needle)) {
        AdapterOutcomeKind::ProvenNotSent
    } else {
        AdapterOutcomeKind::DeliveryUncertain
    }
}

/// Decide whether a delivered batch has started from one `desktop ls` observation.
pub fn evaluate_started(marker: &DeliverMarker, thread: &DesktopThread) -> (bool, String) {
    let moved = thread.last_updated_at > marker.baseline_ms;
    let running = thread.status == "running";
    let started = match marker.mode {
        SendMode::Submitted => running || moved,
        SendMode::Queued => !running && moved,
    };
    (
        started,
        format!(
            "thread {} status={} lastUpdatedAt={} baseline={} mode={:?}",
            thread.id, thread.status, thread.last_updated_at, marker.baseline_ms, marker.mode
        ),
    )
}

/// Default discovery directory used by the bundled CLI (`$CURSOR_DESKTOP_BRIDGE_DIR` overrides).
pub fn default_bridge_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("CURSOR_DESKTOP_BRIDGE_DIR") {
        return PathBuf::from(dir);
    }
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".cursor/desktop-bridge")
}

fn pid_alive(pid: i64) -> bool {
    let pid = i32::try_from(pid).ok().filter(|pid| *pid > 0);
    pid.and_then(rustix::process::Pid::from_raw).is_some_and(|pid| {
        let alive = rustix::process::test_kill_process(pid);
        matches!(alive, Ok(()) | Err(rustix::io::Errno::PERM))
    })
}

/// True when the discovery directory holds a protocol-1 file whose owning process is alive,
/// mirroring the CLI's own instance discovery. Never reads or returns the bridge token.
pub fn live_bridge_instance(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "json") || !path.is_file() {
            return false;
        }
        let raw = std::fs::read_to_string(&path).unwrap_or_default();
        serde_json::from_str::<serde_json::Value>(&raw)
            .is_ok_and(|v| v["protocolVersion"].as_i64() == Some(1) && v["pid"].as_i64().is_some_and(pid_alive))
    })
}

#[derive(Debug, Clone)]
pub struct GrokDesktopAdapter {
    binary: String,
    bridge_dir: PathBuf,
    preserve_env: Vec<String>,
    timeout_ms: u64,
    window: Option<AgentsWindowPath>,
}

impl GrokDesktopAdapter {
    pub fn new(binary: String, bridge_dir: Option<PathBuf>, preserve_env: Vec<String>, timeout_ms: u64) -> Self {
        Self {
            binary,
            bridge_dir: bridge_dir.unwrap_or_else(default_bridge_dir),
            preserve_env,
            timeout_ms,
            window: None,
        }
    }

    /// Enable the Beta Agents Window fallback (`None` keeps the bridge-only behaviour).
    pub fn with_agents_window(mut self, window: Option<AgentsWindowPath>) -> Self {
        self.window = window;
        self
    }

    /// Fall back to the Agents Window when it is configured; `why` says what the bridge lacks.
    async fn deliver_via_window(&self, req: &DeliverRequest, why: &str) -> Option<AdapterDeliverOutcome> {
        let out = self
            .window
            .as_ref()?
            .send(&req.target_session, &req.batch_id, &req.pointer_text, SendOptions::default())
            .await;
        Some(AdapterDeliverOutcome {
            kind: out.kind.unwrap_or(AdapterOutcomeKind::ProvenNotSent),
            turn_id: out.marker,
            evidence: format!("{why}; Agents Window path: {}", out.evidence),
        })
    }

    /// Exit code (`None` after the time limit), stdout and stderr of one CLI call.
    async fn run_cli(&self, args: &[&str], input: Option<&str>) -> std::io::Result<(Option<i32>, String, String)> {
        let mut cmd = Command::new(&self.binary);
        cmd.args(args)
            .stdin(input.map_or_else(Stdio::null, |_| Stdio::piped()))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        apply_clean_agent_env(&mut cmd, &[], &self.preserve_env);
        let mut child = cmd.spawn()?;
        if let (Some(mut stdin), Some(text)) = (child.stdin.take(), input) {
            stdin.write_all(text.as_bytes()).await?;
            stdin.shutdown().await?;
        }
        let limit = Duration::from_millis(self.timeout_ms);
        let run = collect_output(child, MAX_CLI_OUTPUT_BYTES, limit).await?;
        Ok(run.unwrap_or_else(|| {
            let late = format!("timed out after {}ms", self.timeout_ms);
            (None, String::new(), late)
        }))
    }

    /// `desktop ls --json`; any failure is reported as an error string (nothing was sent).
    async fn list_threads(&self) -> Result<Vec<DesktopThread>, String> {
        if !live_bridge_instance(&self.bridge_dir) {
            return Err(format!(
                "no live desktop bridge instance in {} (app not running with the bridge); CLI not spawned",
                self.bridge_dir.display()
            ));
        }
        let (code, stdout, stderr) = self
            .run_cli(&["desktop", "ls", "--json"], None)
            .await
            .map_err(|e| format!("desktop ls spawn failed ({}): {e}", self.binary))?;
        let stderr = stderr.trim();
        let Some(code) = code else {
            return Err(format!("desktop ls {stderr}"));
        };
        match parse_threads(&stdout) {
            Ok(threads) if code == 0 => Ok(threads),
            Ok(_) => Err(format!("desktop ls exited {code}: {stderr}")),
            Err(e) => Err(format!("{e} (exit {code}) {stderr}")),
        }
    }
}

#[async_trait]
impl CourierAdapter for GrokDesktopAdapter {
    fn adapter_kind(&self) -> &'static str {
        "grok_desktop"
    }

    async fn deliver(&self, req: &DeliverRequest) -> Result<AdapterDeliverOutcome> {
        use AdapterOutcomeKind::*;
        let id = &req.target_session;
        let refuse = |kind, evidence: String| Ok(AdapterDeliverOutcome::without_turn(kind, evidence));
        if let Err(err) = validate_safe_session_id(id) {
            return refuse(ProvenNotSent, err.to_string());
        }
        let threads = match self.list_threads().await {
            Ok(threads) => threads,
            Err(e) => {
                let why = format!("desktop bridge unavailable: {e}");
                return match self.deliver_via_window(req, &why).await {
                    Some(outcome) => Ok(outcome),
                    None => refuse(ProvenNotSent, format!("desktop bridge unavailable before send: {e}")),
                };
            }
        };
        let Some(thread) = threads.iter().find(|t| t.id == *id) else {
            let live = threads.len();
            let why = format!("thread {id} not listed by desktop ls ({live} live threads)");
            return match self.deliver_via_window(req, &why).await {
                Some(outcome) => Ok(outcome),
                None => refuse(SessionNotLoaded, why),
            };
        };
        if thread.status == "running" {
            let evidence = format!("thread {id} is running a turn; not sending");
            return refuse(SessionBusy, evidence);
        }
        let args = ["desktop", "send", id, "--stdin", "--json"];
        let (code, stdout, stderr) = match self.run_cli(&args, Some(&req.pointer_text)).await {
            Ok(run) => run,
            Err(e) => {
                let kind = match e.kind() {
                    std::io::ErrorKind::NotFound => ProvenNotSent,
                    _ => DeliveryUncertain,
                };
                return refuse(kind, format!("desktop send spawn/io error: {e}"));
            }
        };
        let (kind, evidence) = classify_send(code, &stdout, &stderr);
        let mode = match kind {
            TransportAccepted => Some(SendMode::Submitted),
            Queued => Some(SendMode::Queued),
            _ => None,
        };
        let marker = mode.map(|mode| DeliverMarker {
            mode,
            baseline_ms: thread.last_updated_at,
            batch_id: req.batch_id.clone(),
        });
        Ok(AdapterDeliverOutcome { kind, turn_id: marker.map(|marker| marker.encode()), evidence })
    }

    async fn check_started(&self, req: &CheckStartedRequest) -> Result<StartedEvidence> {
        let id = &req.target_session;
        if validate_safe_session_id(id).is_err() {
            return unconfirmed("invalid target_session");
        }
        let (batch, raw) = (req.batch_id.as_deref(), req.last_known_marker.as_deref());
        // Defensive: a `gbw:` batch is settled as `VerifiedStarted` at deliver time, so the engine
        // never re-checks it today; if it ever does, accept the marker without the bridge.
        if let (Some(batch), Some(raw)) = (batch, raw) {
            if let Some(marker_batch) = decode_window_marker_batch(raw) {
                if marker_batch != batch {
                    return unconfirmed("deliver marker belongs to another batch");
                }
                return Ok(StartedEvidence {
                    started: true,
                    external_progress_marker: Some(raw.to_string()),
                    evidence: "Agents Window send was witnessed at deliver time".to_string(),
                });
            }
        }
        let threads = match self.list_threads().await {
            Ok(threads) => threads,
            Err(e) => return unconfirmed(format!("desktop ls unavailable: {e}")),
        };
        let Some(thread) = threads.iter().find(|t| t.id == *id) else {
            return unconfirmed(format!("thread {id} not listed by desktop ls"));
        };
        let Some(batch) = batch else {
            // Health probe: report the latest thread activity as an opaque progress marker.
            let (status, updated) = (&thread.status, thread.last_updated_at);
            return Ok(StartedEvidence {
                started: false,
                external_progress_marker: Some(format!("{MARKER_PREFIX}:obs:{updated}")),
                evidence: format!("thread {id} status={status} lastUpdatedAt={updated}"),
            });
        };
        let Some(raw) = raw else {
            return unconfirmed("no deliver marker to compare against");
        };
        let Some(marker) = DeliverMarker::decode(raw) else {
            return unconfirmed(format!("unrecognised deliver marker '{raw}'"));
        };
        if marker.batch_id != batch {
            return unconfirmed("deliver marker belongs to another batch");
        }
        let (started, evidence) = evaluate_started(&marker, thread);
        Ok(StartedEvidence { started, external_progress_marker: started.then(|| raw.to_string()), evidence })
    }
}

#[cfg(test)]
mod tests;
