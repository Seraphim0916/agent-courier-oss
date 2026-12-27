//! Resident in-session Unix Domain Socket bridge (`agent-courier bridge ...` + `LocalBridgeAdapter`).
//!
//! Keeps the ancestor-chain and sidecar-environment boundary:
//! - A single central `launchd` / `systemd` `agent-courier daemon` watches all 30+ mailboxes,
//!   manages deduplication, batching, rate limits, and the SQLite WAL ledger.
//! - Each live Claude Desktop/TUI session (or Antigravity sidecar) spawns a tiny resident bridge
//!   (`agent-courier bridge --target <id> claude-socket ...`) inside its own descendant process tree,
//!   holding an exclusive lock `<state_dir>/bridges/<id>.lock` and listening on
//!   `<state_dir>/bridges/<id>.sock` (`0600`).
//! - When the central daemon dispatches a batch for `<id>`, `LocalBridgeAdapter` sends a single
//!   `NdjsonWireRequest` over `<id>.sock` to the in-session bridge, which forwards it to
//!   `CLAUDE_CODE_MESSAGING_SOCKET` (satisfying `selfSent` ancestry!) or `agentapi`.

use super::{not_sent, uncertain, unconfirmed};
use crate::adapter::agy_sidecar::{execute_agy_sidecar_shim, AgySidecarShimConfig};
use crate::adapter::claude_socket::{execute_claude_socket_shim, ClaudeSocketShimConfig};
use crate::adapter::ndjson_exec::{NdjsonCheckWireResponse, NdjsonDeliverWireResponse, NdjsonWireRequest};
use crate::agy_opener::{spawn_embedded_opener, EmbeddedOpenerSpec};
use crate::fs_sec::{bind_private_unix_socket, validate_safe_id, validate_safe_session_id, ExclusiveFileLock};
use crate::{AdapterDeliverOutcome, CheckStartedRequest, CourierAdapter, DeliverRequest, StartedEvidence};
use anyhow::{bail, ensure, Context, Result};
use async_trait::async_trait;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::Semaphore;

const MAX_BRIDGE_LINE_BYTES: usize = 1024 * 1024;
const MAX_CONCURRENT_BRIDGE_CLIENTS: usize = 32;
/// A v1 pointer identifies an immutable occurrence by its manifest path. The
/// display prefix, unrelated metadata, and general transcript activity do not.
pub(super) struct BatchWitness {
    header: String,
    suffix: String,
}

fn canonical_batch_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl BatchWitness {
    pub(super) fn new(mailbox: &str, id: &str) -> Option<Self> {
        if !canonical_batch_id(id) || validate_safe_id(mailbox).is_err() {
            return None;
        }
        Some(Self {
            header: format!("[agent-courier|{mailbox}] Inbox batch {} (", &id[..16]),
            suffix: format!("/manifests/{mailbox}/{id}.json)"),
        })
    }

    pub(super) fn matches(&self, content: &str) -> bool {
        self.names_batch(content.trim()).unwrap_or(false)
    }

    fn names_batch(&self, line: &str) -> Option<bool> {
        if line.contains(['\r', '\n']) {
            return None;
        }
        let line = match line.strip_prefix("[courier-recipient ") {
            Some(rest) => rest.split_once("] ")?.1,
            None => line,
        };
        let body = line.strip_prefix(&self.header)?;
        if body.contains("[agent-courier|") || !body.ends_with(&self.suffix) {
            return None;
        }
        // A batch pointer ends with a regular or an overflow file tail.
        let (_, last_file) = body.rsplit_once(" (sha256:")?;
        let (hash, tail) = last_file.split_once(") (")?;
        if hash.len() != 16 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) || tail.matches(".json)").count() != 1
        {
            return None;
        }
        if tail.starts_with("manifest: ") {
            return Some(true);
        }
        let (count, _) = tail.strip_prefix('+')?.split_once(" more in manifest ")?;
        Some(count.parse::<usize>().ok()? > 0)
    }
}

/// Backend hosted inside a resident `agent-courier bridge` process.
#[derive(Debug, Clone)]
pub enum BridgeBackend {
    ClaudeSocket(ClaudeSocketShimConfig),
    AgySidecar(AgySidecarShimConfig),
}

#[derive(Debug, Clone)]
pub struct LocalBridgeAdapter {
    socket_path: PathBuf,
    timeout_ms: u64,
}

impl LocalBridgeAdapter {
    pub fn new(socket_path: PathBuf, timeout_ms: u64) -> Self {
        Self { socket_path, timeout_ms }
    }

    async fn exchange(&self, wire: &NdjsonWireRequest) -> Result<Option<String>> {
        let timeout = Duration::from_millis(self.timeout_ms);
        let connect = UnixStream::connect(&self.socket_path);
        let Ok(Ok(mut stream)) = tokio::time::timeout(timeout, connect).await else {
            return Ok(None);
        };
        let mut payload = serde_json::to_vec(wire)?;
        payload.push(b'\n');
        let exchange = async {
            stream.write_all(&payload).await?;
            stream.shutdown().await?;
            let mut raw = Vec::new();
            let mut limited = (&mut stream).take(MAX_BRIDGE_LINE_BYTES as u64);
            limited.read_to_end(&mut raw).await?;
            let text = String::from_utf8_lossy(&raw);
            let line = text.lines().find(|line| !line.trim().is_empty());
            let line = line.context("bridge closed without an outcome after write")?;
            Ok(Some(line.to_string()))
        };
        tokio::time::timeout(timeout, exchange).await.context("local bridge exchange timed out")?
    }
}

#[async_trait]
impl CourierAdapter for LocalBridgeAdapter {
    fn adapter_kind(&self) -> &'static str {
        "local_bridge"
    }

    async fn deliver(&self, req: &DeliverRequest) -> Result<AdapterDeliverOutcome> {
        if let Err(err) = validate_safe_session_id(&req.target_session) {
            return not_sent(format!("invalid target_session: {err}"));
        }
        if crate::config::is_forbidden_conversation_session(&req.target_session) {
            return not_sent(format!(
                "refused pre-send: session '{}' is a strictly forbidden conversation target",
                req.target_session
            ));
        }
        let wire = NdjsonWireRequest::Deliver { request: req.clone() };
        let line = match self.exchange(&wire).await {
            Ok(Some(line)) => line,
            Ok(None) => {
                return not_sent(format!(
                    "local bridge socket unavailable before send: {}",
                    self.socket_path.display()
                ));
            }
            Err(err) => return uncertain(format!("local_bridge error after connect: {err}")),
        };
        let Ok(parsed) = serde_json::from_str::<NdjsonDeliverWireResponse>(&line) else {
            return uncertain("invalid JSON response from local bridge");
        };
        // The request has crossed the socket. A contradictory result
        // cannot prove either success or a safe retry.
        if !parsed.ok && parsed.says_arrived() {
            return uncertain("local bridge returned a positive delivery status with ok=false");
        }
        Ok(AdapterDeliverOutcome { kind: parsed.status, turn_id: parsed.turn_id, evidence: parsed.evidence })
    }

    async fn check_started(&self, req: &CheckStartedRequest) -> Result<StartedEvidence> {
        if let Err(err) = validate_safe_session_id(&req.target_session) {
            return unconfirmed(format!("invalid target_session: {err}"));
        }
        let wire = NdjsonWireRequest::CheckStarted { request: req.clone() };
        let reply = self.exchange(&wire).await.ok().flatten();
        let parsed = reply.and_then(|line| serde_json::from_str(&line).ok());
        let Some(parsed) = parsed.filter(|reply: &NdjsonCheckWireResponse| reply.ok) else {
            return unconfirmed("local bridge check_started unavailable");
        };
        // Both resident backends have no turn ID while awaiting a
        // witness. Never promote a legacy size/step or caller echo.
        let marker = parsed.external_progress_marker;
        let started = parsed.started
            && req.batch_id.as_deref().is_some_and(|id| canonical_batch_id(id) && marker.as_deref() == Some(id));
        Ok(StartedEvidence {
            started,
            external_progress_marker: marker.filter(|_| started || req.batch_id.is_none()),
            evidence: parsed.evidence,
        })
    }
}

/// How often a bridge looks whether its conversation still lives.
const CONVERSATION_CHECK: Duration = Duration::from_secs(10);

/// Why this bridge can never deliver again, if so. The socket refuses everybody who does not
/// descend from the conversation, so a bridge whose parent is gone only keeps the lock of its role
/// from a successor. Backends without the ancestor check are never ended by this.
fn conversation_gone(backend: &BridgeBackend) -> Option<&'static str> {
    let BridgeBackend::ClaudeSocket(cfg) = backend else {
        return None;
    };
    if !cfg.require_ancestor_check {
        return None;
    }
    if std::os::unix::process::parent_id() == 1 {
        return Some("its parent process has ended");
    }
    if fs::symlink_metadata(&cfg.socket_path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        return Some("the socket of its conversation is gone");
    }
    // Claude Code names the socket after its own process: <pid>.sock
    let pid = cfg.socket_path.file_stem()?.to_str()?.parse::<i32>().ok()?;
    let dead = pid > 1
        && rustix::process::Pid::from_raw(pid)
            .is_some_and(|pid| rustix::process::test_kill_process(pid) == Err(rustix::io::Errno::SRCH));
    dead.then_some("the process of its conversation has ended")
}

/// Run the lightweight per-conversation resident bridge server until `SIGTERM` or `SIGINT`, or
/// until its conversation is gone.
pub async fn run_resident_bridge_server(
    target_id: &str,
    state_dir: &Path,
    socket_override: Option<PathBuf>,
    backend: BridgeBackend,
) -> Result<()> {
    run_resident_bridge_server_with_lifeline(target_id, state_dir, socket_override, backend, None, false).await
}

/// Run the per-conversation resident bridge server, optionally hosting an isolated in-process
/// `agy-opener` supervisor spawned only after `<target>.lock` and `<target>.sock` are bound, and
/// optionally exiting immediately when `stdin` reaches EOF (used by `agy-opener` so supervised
/// worker bridges exit immediately and release `<target>.lock` / `<target>.sock` if Antigravity
/// or the parent sidecar crashes with `SIGKILL`).
pub async fn run_resident_bridge_server_with_lifeline(
    target_id: &str,
    state_dir: &Path,
    socket_override: Option<PathBuf>,
    backend: BridgeBackend,
    embedded_opener: Option<EmbeddedOpenerSpec>,
    exit_on_stdin_eof: bool,
) -> Result<()> {
    validate_safe_id(target_id)?;
    ensure!(state_dir.is_absolute(), "bridge state_dir must be an absolute path: {}", state_dir.display());
    if let Some(custom_sock) = &socket_override {
        ensure!(
            custom_sock.is_absolute(),
            "bridge socket override must be an absolute path: {}",
            custom_sock.display()
        );
    }

    let bridges_dir = state_dir.join("bridges");
    let lock_path = bridges_dir.join(format!("{target_id}.lock"));
    let Some(_lock) = ExclusiveFileLock::try_acquire(&lock_path)? else {
        bail!("another resident bridge for target '{target_id}' already holds {}", lock_path.display());
    };
    let sock_path = socket_override.unwrap_or_else(|| bridges_dir.join(format!("{target_id}.sock")));
    let listener = bind_private_unix_socket(&sock_path, state_dir)?;
    let conn_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_BRIDGE_CLIENTS));
    let opener_handle = embedded_opener.map(spawn_embedded_opener);
    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;
    let mut check = tokio::time::interval(CONVERSATION_CHECK);
    check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut gone_before = false;
    let (lifeline_tx, mut lifeline_rx) = tokio::sync::oneshot::channel::<()>();
    // A dropped sender resolves the receiver, so without a lifeline it is held until the end.
    let _held = if exit_on_stdin_eof {
        tokio::spawn(async move {
            let mut stdin = tokio::io::stdin();
            let mut buf = [0u8; 16];
            while matches!(stdin.read(&mut buf).await, Ok(1..)) {}
            let _ = lifeline_tx.send(());
        });
        None
    } else {
        Some(lifeline_tx)
    };

    loop {
        tokio::select! {
            _ = sigterm.recv() => break,
            _ = sigint.recv() => break,
            Ok(()) = &mut lifeline_rx => {
                eprintln!("[agent-courier:{target_id}] bridge ends: supervisor stdin lifeline closed");
                break;
            }
            _ = check.tick() => {
                // Twice in a row, so that a socket being replaced ends nothing.
                let gone = conversation_gone(&backend);
                if let (Some(why), true) = (gone, gone_before) {
                    eprintln!("[agent-courier:{target_id}] bridge ends: {why}");
                    break;
                }
                gone_before = gone.is_some();
            }
            accept_res = listener.accept() => {
                if let Ok((stream, _)) = accept_res {
                    if let Ok(permit) = conn_sem.clone().try_acquire_owned() {
                        let backend = backend.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            let _ = serve_one_bridge_client(stream, backend).await;
                        });
                    }
                }
            }
        }
    }

    let _ = fs::remove_file(&sock_path);
    if let Some(handle) = opener_handle {
        handle.shutdown().await;
    }
    Ok(())
}

async fn serve_one_bridge_client(mut stream: UnixStream, backend: BridgeBackend) -> Result<()> {
    let raw_line = tokio::time::timeout(Duration::from_secs(5), async {
        let mut buf = Vec::with_capacity(1024);
        let mut reader = BufReader::new((&mut stream).take((MAX_BRIDGE_LINE_BYTES + 1) as u64));
        reader.read_until(b'\n', &mut buf).await?;
        if buf.len() > MAX_BRIDGE_LINE_BYTES {
            buf.truncate(MAX_BRIDGE_LINE_BYTES);
        } else if buf.last() == Some(&b'\n') {
            buf.pop();
        }
        Ok::<Vec<u8>, std::io::Error>(buf)
    })
    .await??;
    let refuse = |evidence: &str| {
        serde_json::json!({ "ok": false, "status": "proven_not_sent", "evidence": evidence }).to_string()
    };
    let reply = if std::str::from_utf8(&raw_line).is_err() {
        refuse("bridge received invalid UTF-8")
    } else if let Ok(wire) = serde_json::from_slice::<NdjsonWireRequest>(&raw_line) {
        let (_, reply) = match &backend {
            BridgeBackend::ClaudeSocket(cfg) => execute_claude_socket_shim(cfg, &wire).await?,
            BridgeBackend::AgySidecar(cfg) => execute_agy_sidecar_shim(cfg, &wire).await?,
        };
        reply
    } else {
        refuse("bridge received malformed NDJSON")
    };
    stream.write_all(format!("{reply}\n").as_bytes()).await?;
    let _ = stream.shutdown().await;
    Ok(())
}
