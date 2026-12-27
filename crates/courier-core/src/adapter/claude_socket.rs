//! `claude-socket-shim` contract implementation for Claude Desktop & live TUI sessions.
//! Speaks `CLAUDE_CODE_MESSAGING_SOCKET` (`auth` + `user` frames) and verifies turn enqueue /
//! `selfSent: true` records inside the session's JSONL transcript because 0-byte socket replies
//! are ambiguous between accepted and held (`no-mode-asserted`).

use crate::adapter::local_bridge::BatchWitness;
use crate::adapter::ndjson_exec::{check_reply, deliver_reply, NdjsonCheckWireResponse, NdjsonWireRequest};
use crate::adapter::poll_until;
use crate::fs_sec::{short_id_prefix, validate_claude_session_id};
use crate::{AdapterOutcomeKind, CheckStartedRequest, DeliverRequest};
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::fmt;
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

pub const ENV_CLAUDE_SOCKET: &str = "CLAUDE_CODE_MESSAGING_SOCKET";
pub const ENV_CLAUDE_TOKEN: &str = "CLAUDE_CODE_MESSAGING_TOKEN";
pub const DEFAULT_CLAUDE_CONFIRM_WAIT_MS: u64 = 5_000;
const MAX_TRANSCRIPT_LINE_BYTES: u64 = 2 * 1024 * 1024;
const CONFIRMED: &str = "transcript confirmed enqueue/selfSent record";

/// Redacted wrapper holding a messaging authentication token strictly in memory.
/// Never prints the secret in `Debug` or `Display` output.
#[derive(Clone)]
pub struct SecretToken(String);

impl SecretToken {
    pub fn new(raw: impl Into<String>) -> Self {
        Self(raw.into())
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn expose_secret(&self) -> &str {
        &self.0
    }

    /// Read token from environment variable and remove it from process environment immediately
    /// (call during single-threaded startup before spawning worker tasks).
    pub fn pop_from_env(var_name: &str) -> Option<Self> {
        let val = std::env::var(var_name).ok().filter(|s| !s.is_empty())?;
        // Invoked at shim/bridge startup prior to spawning child threads/processes
        // so downstream processes do not retain the token.
        std::env::remove_var(var_name);
        Some(Self(val))
    }

    /// Read token from an inherited file descriptor (never visible in `ps` argv).
    /// Rejects standard I/O or negative descriptors (`fd <= 2`) to prevent misreading or closing stdio.
    pub fn read_from_fd(fd: i32) -> Result<Self> {
        if fd <= 2 {
            anyhow::bail!(
                "refusing standard or invalid descriptor fd={fd} for --token-fd; pass a dedicated descriptor >= 3"
            );
        }
        let path = format!("/dev/fd/{fd}");
        let file = fs::File::open(&path).with_context(|| format!("failed opening {path}"))?;
        let mut raw = String::new();
        file.take(4096).read_to_string(&mut raw).context("failed reading token from fd")?;
        let trimmed = raw.trim_end_matches(['\r', '\n']).to_string();
        Ok(Self(trimmed))
    }
}

impl fmt::Debug for SecretToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl fmt::Display for SecretToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

#[derive(Debug, Clone)]
pub struct ClaudeSocketShimConfig {
    pub socket_path: PathBuf,
    pub token: SecretToken,
    pub transcript_dir: Option<PathBuf>,
    pub confirm_wait_ms: u64,
    pub require_ancestor_check: bool,
}

impl ClaudeSocketShimConfig {
    pub fn normalize_socket_path(raw: &str) -> PathBuf {
        let stripped = raw.strip_prefix("uds:").unwrap_or(raw);
        PathBuf::from(stripped)
    }
}

/// Execute one NDJSON shim invocation (`deliver` or `check_started`) and return `(exit_code, json_line)`.
pub async fn execute_claude_socket_shim(
    cfg: &ClaudeSocketShimConfig,
    wire: &NdjsonWireRequest,
) -> Result<(i32, String)> {
    match wire {
        NdjsonWireRequest::Deliver { request } => deliver_via_socket(cfg, request).await,
        NdjsonWireRequest::CheckStarted { request } => {
            let resp = check_transcript_started(cfg, request)?;
            Ok((0, serde_json::to_string(&resp)?))
        }
    }
}

async fn deliver_via_socket(cfg: &ClaudeSocketShimConfig, req: &DeliverRequest) -> Result<(i32, String)> {
    use AdapterOutcomeKind::{DeliveryUncertain, ProvenNotSent, TransportAccepted, VerifiedStarted};
    if validate_claude_session_id(&req.target_session).is_err() {
        let evidence = "invalid Claude target_session identifier";
        return deliver_reply(ProvenNotSent, None, evidence);
    }
    let size = |path: PathBuf| {
        let len = fs::metadata(&path).map_or(0, |m| m.len());
        (path, len)
    };
    let offsets_before: Vec<(PathBuf, u64)> =
        locate_transcript_files(cfg.transcript_dir.as_deref(), &req.target_session)
            .into_iter()
            .map(size)
            .collect();
    let mut stream = match UnixStream::connect(&cfg.socket_path).await {
        Ok(stream) => stream,
        Err(err) => {
            let evidence = format!("socket connect failed before write: {err}");
            return deliver_reply(ProvenNotSent, None, evidence);
        }
    };
    if cfg.require_ancestor_check && !verify_peer_is_ancestor(&stream) {
        let evidence = "caller is not a descendant of socket peer process (selfSent guard)";
        return deliver_reply(ProvenNotSent, None, evidence);
    }
    let auth = json!({ "type": "auth", "token": cfg.token.expose_secret() });
    let user = json!({
        "type": "user", "message": { "role": "user", "content": req.pointer_text }
    });
    for (name, frame) in [("auth", auth), ("user frame", user)] {
        if let Err(err) = stream.write_all(format!("{frame}\n").as_bytes()).await {
            let evidence = format!("{name} write error: {err}");
            return deliver_reply(DeliveryUncertain, None, evidence);
        }
    }
    // Verified in tokio `src/net/unix/stream.rs`: `poll_shutdown` calls `Shutdown::Write` (`SHUT_WR`).
    let _ = stream.shutdown().await;
    let mut drain = [0u8; 1024];
    let _ = tokio::time::timeout(Duration::from_millis(250), stream.read(&mut drain)).await;
    let witness = BatchWitness::new(&req.mailbox_id, &req.batch_id);
    let seen = poll_until(cfg.confirm_wait_ms, || {
        let witness = witness.as_ref()?;
        scan_transcript_streams(&offsets_before, witness).then_some(())
    });
    if seen.await.is_none() {
        let evidence = "socket write accepted; awaiting transcript enqueue/selfSent witness";
        return deliver_reply(TransportAccepted, None, evidence);
    }
    let marker = format!("claude-enqueue:{}", short_id_prefix(&req.batch_id, 16));
    deliver_reply(VerifiedStarted, Some(marker), CONFIRMED)
}

fn check_transcript_started(
    cfg: &ClaudeSocketShimConfig,
    req: &CheckStartedRequest,
) -> Result<NdjsonCheckWireResponse> {
    if validate_claude_session_id(&req.target_session).is_err() {
        let evidence = "invalid Claude target_session identifier";
        return Ok(check_reply(false, None, evidence));
    }
    let files = locate_transcript_files(cfg.transcript_dir.as_deref(), &req.target_session);
    if files.is_empty() {
        return Ok(check_reply(false, None, "no transcript files located"));
    }
    let witness = req.batch_id.as_deref().and_then(|id| BatchWitness::new(&req.mailbox_id, id));
    let mut total_size = 0u64;
    let mut matched = false;
    for path in &files {
        if let Ok(meta) = fs::metadata(path) {
            total_size = total_size.saturating_add(meta.len());
        }
        if let Some(w) = &witness {
            matched |= scan_transcript_streams(&[(path.clone(), 0)], w);
        }
    }

    // A scoped enqueue is an attributed receipt, never an idle indication.
    if matched {
        return Ok(check_reply(true, req.batch_id.clone(), CONFIRMED));
    }
    let size = (req.batch_id.is_none() && total_size > 0).then(|| format!("transcript_bytes:{total_size}"));
    let evidence = format!("inspected {} transcript file(s)", files.len());
    Ok(check_reply(false, size, evidence))
}

/// Safely locate transcript JSONL files strictly confined inside `root` (`canonicalize` verified).
pub fn locate_transcript_files(root: Option<&Path>, session_id: &str) -> Vec<PathBuf> {
    let root = root.filter(|_| validate_claude_session_id(session_id).is_ok());
    let Some(root) = root.and_then(|dir| fs::canonicalize(dir).ok()) else {
        return Vec::new();
    };
    let subdirs = fs::read_dir(&root).into_iter().flatten().flatten();
    let subdirs = subdirs.filter(|entry| entry.file_type().is_ok_and(|t| t.is_dir()));
    std::iter::once(root.clone())
        .chain(subdirs.map(|entry| entry.path()))
        .map(|dir| dir.join(format!("{session_id}.jsonl")))
        .filter(|path| fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file()))
        .filter_map(|path| fs::canonicalize(path).ok())
        .filter(|path| path.starts_with(&root))
        .collect()
}

/// Stream-scan transcript files line-by-line from `start_offset` to EOF without any 1 MiB file cap!
fn scan_transcript_streams(offsets: &[(PathBuf, u64)], witness: &BatchWitness) -> bool {
    offsets.iter().any(|(path, start_offset)| {
        let Ok(mut fh) = crate::fs_sec::open_regular_nofollow_ro(path) else {
            return false;
        };
        if fh.seek(SeekFrom::Start(*start_offset)).is_err() {
            return false;
        }
        let mut reader = BufReader::new(fh);
        let mut line = Vec::with_capacity(4096);
        loop {
            line.clear();
            let mut limited = (&mut reader).take(MAX_TRANSCRIPT_LINE_BYTES);
            if !matches!(limited.read_until(b'\n', &mut line), Ok(1..)) {
                return false;
            }
            let text = String::from_utf8_lossy(&line);
            if text.contains("[agent-courier|") && is_claude_delivery_record(&text, witness) {
                return true;
            }
        }
    })
}

fn is_claude_delivery_record(line: &str, witness: &BatchWitness) -> bool {
    let Ok(val) = serde_json::from_str::<Value>(line) else {
        return false;
    };
    let kind = val.get("type").and_then(Value::as_str).unwrap_or("");
    let self_sent = val.get("selfSent").and_then(Value::as_bool) == Some(true);
    let payload = match kind {
        "queue-operation" if val["operation"] == "enqueue" => &val["content"],
        "user" if self_sent && val.get("toolUseResult").is_none() => {
            val.pointer("/message/content").unwrap_or(&val["content"])
        }
        "attachment" if self_sent && val["attachment"]["type"] == "queued_command" => &val["attachment"]["prompt"],
        "attachment" if self_sent && val.get("attachment").is_none() => &val["content"],
        _ => return false,
    };
    let matches = |text: &Value| text.as_str().is_some_and(|text| witness.matches(text));
    matches(payload)
        || payload
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item["type"] == "text" && matches(&item["text"])))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn verify_peer_is_ancestor(stream: &UnixStream) -> bool {
    #[cfg(target_os = "macos")]
    let Some(peer_pid) = crate::sys::unix_peer_pid(std::os::unix::io::AsRawFd::as_raw_fd(stream)) else {
        return false;
    };
    #[cfg(target_os = "linux")]
    let Some(peer_pid) = crate::sys::unix_peer_pid(stream) else {
        return false;
    };
    let mut cur = std::process::id() as i32;
    for _ in 0..64 {
        if cur == peer_pid {
            return true;
        }
        if cur <= 1 {
            break;
        }
        let Some(ppid) = parent_pid(cur) else {
            return false;
        };
        cur = ppid;
    }
    false
}

#[cfg(target_os = "macos")]
fn parent_pid(pid: i32) -> Option<i32> {
    let out = std::process::Command::new("/bin/ps").args(["-p", &pid.to_string(), "-o", "ppid="]).output().ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

#[cfg(target_os = "linux")]
fn parent_pid(pid: i32) -> Option<i32> {
    let stat_raw = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close_paren = stat_raw.rfind(')')?;
    let after = stat_raw[close_paren + 1..].trim_start();
    after.split_whitespace().nth(1)?.parse().ok()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn verify_peer_is_ancestor(_stream: &UnixStream) -> bool {
    false
}
