//! Resident daemon event loop and Unix control socket (`daemon.sock`).
//!
//! Control clients are read in isolated tasks with a 3s timeout and a 64 KiB
//! single-line cap. Invalid UTF-8 or malformed JSON returns `ControlResponse::Error`
//! to that client. Socket creation uses `bind_private_unix_socket`.

mod rounds;

use crate::config::{CourierConfig, TargetConfig};
use crate::engine::{current_epoch_ms, CourierEngine, TickReport};
use crate::fs_sec::{bind_private_unix_socket, ensure_private_dir, ExclusiveFileLock};
use crate::ledger::{TargetHealthSnapshot, UnhaltOutcome};
use crate::watcher::SelfHealingWatcher;
use anyhow::{anyhow, bail, Context, Result};
use rounds::Rounds;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::{mpsc, oneshot};

pub(super) const MAX_CONTROL_LINE_BYTES: usize = 64 * 1024;
pub(super) const CONTROL_IO_TIMEOUT: Duration = Duration::from_secs(3);
pub(super) const CONTROL_HELD_REPLY_TIMEOUT: Duration = Duration::from_secs(90);
/// Default client wait (`95s`) for `Adopt`/`Reload`, exceeding the daemon's `90s` hold window.
pub const DEFAULT_HELD_CONTROL_TIMEOUT: Duration = Duration::from_secs(95);
const MAX_CONCURRENT_CONTROL_CLIENTS: usize = 32;

/// Resolve the client reply timeout for commands that may wait behind an in-flight round.
pub fn effective_held_control_timeout() -> Duration {
    std::env::var("AGENT_COURIER_HELD_CONTROL_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&ms| ms >= 50)
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_HELD_CONTROL_TIMEOUT)
}

/// Detailed outcome of a control-socket request.
/// `NotListening` is returned strictly when the socket file does not exist or refuses connection
/// (`ENOENT` / `ECONNREFUSED`). Permission errors, post-connect EOFs, and timeouts return `Err`
/// so callers never mistake a slow or unreachable running daemon for "no daemon".
#[derive(Debug, Clone)]
pub enum ControlSocketOutcome {
    NotListening,
    Replied(ControlResponse),
}

/// Control-plane IPC request sent over `daemon.sock`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum ControlRequest {
    Ping,
    Status,
    Unhalt { target: String, dry_run: bool },
    Reload,
    Adopt { target: String },
    Shutdown,
}

/// Control-plane IPC response returned over `daemon.sock`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlResponse {
    Pong { pid: u32 },
    Status { targets: Vec<TargetHealthSnapshot> },
    Unhalt { outcome: UnhaltOutcome },
    Reloaded { targets: usize },
    Adopted { target: String, versions: usize },
    ShuttingDown,
    Error { message: String },
}

pub(super) struct ValidatedControlCommand {
    pub(super) req: ControlRequest,
    pub(super) reply_tx: oneshot::Sender<ControlResponse>,
}

/// Send a single control request to a running daemon if `socket_path` is active.
pub async fn try_send_control_request(
    socket_path: &Path,
    req: &ControlRequest,
) -> Result<Option<ControlResponse>> {
    try_send_control_request_with_timeout(socket_path, req, CONTROL_IO_TIMEOUT).await
}

/// Send a control request over `socket_path` and distinguish `NotListening` (`ENOENT` /
/// `ECONNREFUSED`) from post-connect errors, permission denials, empty closes, or timeouts.
pub async fn send_control_request_detailed(
    socket_path: &Path,
    req: &ControlRequest,
    reply_timeout: Duration,
) -> Result<ControlSocketOutcome> {
    match control_exchange(socket_path, serde_json::to_vec(req)?, reply_timeout).await? {
        None => Ok(ControlSocketOutcome::NotListening),
        Some(bytes) => serde_json::from_slice(&bytes)
            .map(ControlSocketOutcome::Replied)
            .context("invalid JSON reply from daemon control socket"),
    }
}

async fn control_exchange(
    socket_path: &Path,
    mut request: Vec<u8>,
    reply_timeout: Duration,
) -> Result<Option<Vec<u8>>> {
    let at = socket_path.display();
    let connect = UnixStream::connect(socket_path);
    let connected = tokio::time::timeout(CONTROL_IO_TIMEOUT, connect)
        .await
        .map_err(|_| anyhow!("timed out connecting to daemon control socket {at}"))?;
    let mut stream = match connected {
        Ok(stream) => stream,
        Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused) => {
            return Ok(None);
        }
        Err(err) => bail!("cannot connect to daemon control socket {at}: {err}"),
    };
    request.push(b'\n');
    let write = async {
        stream.write_all(&request).await?;
        stream.shutdown().await
    };
    tokio::time::timeout(CONTROL_IO_TIMEOUT, write)
        .await
        .map_err(|_| anyhow!("timed out writing control request to daemon socket {at}"))?
        .map_err(|err| anyhow!("failed writing control request to daemon socket {at}: {err}"))?;
    let read = read_bounded_line(&mut stream, MAX_CONTROL_LINE_BYTES);
    let raw_reply = tokio::time::timeout(reply_timeout, read)
        .await
        .map_err(|_| {
            let waited = reply_timeout.as_millis();
            anyhow!("timed out after {waited}ms waiting for daemon reply on {at}")
        })?
        .map_err(|err| anyhow!("failed reading daemon control reply from {at}: {err}"))?;
    if raw_reply.is_empty() {
        bail!("daemon closed control socket {at} without replying");
    }
    Ok(Some(raw_reply))
}

/// Send a control request over `socket_path`, using `CONTROL_IO_TIMEOUT` for socket connect/write
/// and `reply_timeout` while waiting for commands held behind an in-flight round (`Reload`/`Adopt`).
pub async fn try_send_control_request_with_timeout(
    socket_path: &Path,
    req: &ControlRequest,
    reply_timeout: Duration,
) -> Result<Option<ControlResponse>> {
    // Best effort only for transport errors. Never accept a malformed reply.
    match control_exchange(socket_path, serde_json::to_vec(req)?, reply_timeout).await {
        Ok(Some(bytes)) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Ok(None) | Err(_) => Ok(None),
    }
}

pub(super) async fn read_bounded_line(stream: &mut UnixStream, max_bytes: usize) -> std::io::Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(512);
    let mut byte = [0u8; 1];
    loop {
        let n = stream.read(&mut byte).await?;
        if n == 0 || byte[0] == b'\n' {
            return Ok(buf);
        }
        if buf.len() >= max_bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "control request exceeded 64 KiB single-line limit",
            ));
        }
        buf.push(byte[0]);
    }
}

mod baseline;
mod control;
pub use baseline::{
    capture_baseline, capture_baseline_with_snapshot, fast_forward_seen, FastForwardOutcome,
    FastForwardTargetCount,
};
use control::{execute_control_command, handle_raw_control_socket};

#[derive(Default)]
struct News {
    since: BTreeMap<String, tokio::time::Instant>,
    /// An event that names no inbox of ours, or a full channel: everything has to be looked at.
    all: Option<tokio::time::Instant>,
}

impl News {
    /// Takes what lies in the channel. Limited to the backlog seen at the start: a concurrent
    /// producer can refill a bounded channel forever.
    fn collect(&mut self, rx: &mut mpsc::Receiver<notify::Event>, dirs: &[(PathBuf, String)]) {
        let backlog = rx.len();
        if backlog >= rx.max_capacity() {
            self.all.get_or_insert_with(tokio::time::Instant::now);
        }
        for _ in 0..backlog {
            let Ok(event) = rx.try_recv() else { break };
            self.note(&event, dirs);
        }
    }

    fn note(&mut self, event: &notify::Event, dirs: &[(PathBuf, String)]) {
        let now = tokio::time::Instant::now();
        let mut known = false;
        for path in &event.paths {
            for (_, id) in dirs.iter().filter(|(dir, _)| path.starts_with(dir)) {
                known = true;
                self.since.entry(id.clone()).or_insert(now);
            }
        }
        if !known || event.need_rescan() {
            self.all.get_or_insert(now);
        }
    }

    /// Inboxes whose waiting time is over; they are taken off the list.
    fn due(&mut self, debounce: Duration) -> Vec<String> {
        let now = tokio::time::Instant::now();
        let ids: Vec<String> = self
            .since
            .iter()
            .filter(|(_, t)| now.duration_since(**t) >= debounce)
            .map(|(id, _)| id.clone())
            .collect();
        for id in &ids {
            self.since.remove(id);
        }
        ids
    }

    /// When the next one is due.
    fn next(&self, debounce: Duration) -> Option<tokio::time::Instant> {
        self.since.values().chain(&self.all).min().map(|t| *t + debounce)
    }
}

/// Inbox folders as the event stream names them (links resolved) and as configured.
fn inbox_owners(config: &CourierConfig) -> Vec<(PathBuf, String)> {
    let mut owners = Vec::new();
    for t in &config.targets {
        owners.push((t.inbox_dir.clone(), t.id.clone()));
        if let Ok(real) = t.inbox_dir.canonicalize() {
            if real != t.inbox_dir {
                owners.push((real, t.id.clone()));
            }
        }
    }
    owners
}

/// All targets, the smallest inbox first: after a start nothing is known yet and every file is
/// read, so the many small inboxes must not wait for the few large ones.
fn smallest_first(config: &CourierConfig) -> Vec<String> {
    let letters = |t: &TargetConfig| fs::read_dir(&t.inbox_dir).map_or(0, Iterator::count);
    let sized = config.targets.iter().map(|t| (letters(t), t.id.clone()));
    let mut ids: Vec<(usize, String)> = sized.collect();
    ids.sort();
    ids.into_iter().map(|(_, id)| id).collect()
}

/// A look at all targets. An inbox with news goes before them.
fn begin_round(rounds: &mut Rounds, engine: &CourierEngine) -> Result<()> {
    engine.ledger().verify_ledger_file()?;
    rounds.all(smallest_first(engine.config()));
    Ok(())
}

fn inbox_dirs(config: &CourierConfig) -> Vec<PathBuf> {
    config.targets.iter().map(|t| t.inbox_dir.clone()).collect()
}

fn timers(config: &CourierConfig) -> (tokio::time::Interval, Duration) {
    let mut poll = tokio::time::interval(Duration::from_millis(config.poll_interval_ms.max(50)));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    (poll, Duration::from_millis(config.debounce_ms.max(10)))
}

/// Never ends without a time.
pub(crate) async fn sleep_until_some(at: Option<tokio::time::Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// Run the single resident `agent-courier` daemon until `SIGTERM`, `SIGINT`, or `Shutdown` IPC.
pub async fn run_daemon(config_path: &Path, once: bool) -> Result<()> {
    let config = CourierConfig::load_from_path(config_path)?;
    ensure_private_dir(&config.state_dir)?;
    let lock_path = config.lock_file_path();
    let Some(_instance_lock) = ExclusiveFileLock::try_acquire(&lock_path)? else {
        bail!("another agent-courier daemon instance already holds lock {}", lock_path.display());
    };
    let mut engine = CourierEngine::new(config)?;
    if once {
        // `tick_all` isolates per-target errors; `--once` still exits non-zero if any failed.
        let reports = engine.tick_all_with_clock(&current_epoch_ms).await?;
        let failure = |r: &TickReport| Some(format!("{}: {}", r.mailbox_id, r.tick_error.as_ref()?));
        let failed: Vec<String> = reports.iter().filter_map(failure).collect();
        if !failed.is_empty() {
            bail!("tick failed for {} target(s): {}", failed.len(), failed.join("; "));
        }
        return Ok(());
    }

    let sock_path = engine.config().effective_socket_path();
    let listener = bind_private_unix_socket(&sock_path, &engine.config().state_dir)?;
    let (fs_event_tx, mut fs_event_rx) = mpsc::channel(1024);
    let mut watcher = SelfHealingWatcher::new(fs_event_tx)?;
    let mut watched_dirs = inbox_dirs(engine.config());
    watcher.reconcile_directories(&watched_dirs);
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<ValidatedControlCommand>(64);
    let conn_sem = std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_CONTROL_CLIENTS));
    let mut news = News::default();
    let mut rounds = Rounds::default();
    // Commands that must not come between a seat and its delivery.
    let mut held: Vec<ValidatedControlCommand> = Vec::new();
    begin_round(&mut rounds, &engine)?;
    let (mut poll_interval, mut debounce_dur) = timers(engine.config());
    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;
    loop {
        // Absolute deadlines survive unrelated filesystem traffic. Keep
        // the normal poll and debounce timers independent of this hint.
        for cmd in std::mem::take(&mut held) {
            let must_wait = match &cmd.req {
                ControlRequest::Reload | ControlRequest::Adopt { .. } => !rounds.is_idle(),
                ControlRequest::Unhalt { target, dry_run } => !dry_run && rounds.is_running(target),
                _ => false,
            };
            if must_wait {
                held.push(cmd);
                continue;
            }
            let unhalted = match &cmd.req {
                ControlRequest::Unhalt { target, dry_run: false } => Some(target.clone()),
                _ => None,
            };
            let resp = execute_control_command(cmd.req, &mut engine, config_path, &mut watcher, &mut watched_dirs);
            let done = !matches!(resp, ControlResponse::Error { .. });
            let timing_changed =
                matches!(resp, ControlResponse::Reloaded { .. } | ControlResponse::Adopted { .. });
            let _ = cmd.reply_tx.send(resp);
            if let Some(id) = unhalted.filter(|_| done) {
                rounds.first(id, false);
            }
            if timing_changed {
                (poll_interval, debounce_dur) = timers(engine.config());
                rounds.renew();
            }
        }
        rounds.go_on(&mut engine, |id| {
            held.iter().any(|cmd| match &cmd.req {
                ControlRequest::Unhalt { target, .. } => target == id,
                _ => true,
            })
        });
        let patience_ends = sleep_until_some(rounds.patience_ends());
        let urgent = rounds.next_wake();
        let gate_release = async {
            let Some((id, at)) = urgent else {
                return std::future::pending().await;
            };
            let wait = at.saturating_sub(current_epoch_ms());
            if wait > 0 {
                tokio::time::sleep(Duration::from_millis(wait as u64)).await;
            }
            id
        };
        let news_wait = sleep_until_some(news.next(debounce_dur));
        tokio::select! {
            _ = sigterm.recv() => break,
            _ = sigint.recv() => break,
            Some(ev) = fs_event_rx.recv() => {
                let owners = inbox_owners(engine.config());
                news.note(&ev, &owners);
                news.collect(&mut fs_event_rx, &owners);
            }
            done = rounds.next_done() => done?,
            () = patience_ends => {}
            () = news_wait => {
                // The inbox with news goes first, then all the others as before: letters held
                // back by the send interval are released by any round.
                news.all = None;
                watcher.reconcile_directories(&watched_dirs);
                begin_round(&mut rounds, &engine)?;
                for id in news.due(debounce_dur) { rounds.first(id, false); }
            }
            _ = poll_interval.tick() => {
                watcher.reconcile_directories(&watched_dirs);
                begin_round(&mut rounds, &engine)?;
            }
            id = gate_release => rounds.wake(id),
            accept_res = listener.accept() => {
                if let Ok((stream, _addr)) = accept_res {
                    if let Ok(permit) = conn_sem.clone().try_acquire_owned() {
                        let tx = ctrl_tx.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            handle_raw_control_socket(stream, tx).await;
                        });
                    }
                }
            }
            Some(cmd) = ctrl_rx.recv() => {
                if matches!(cmd.req, ControlRequest::Shutdown) {
                    let _ = cmd.reply_tx.send(ControlResponse::ShuttingDown);
                    break;
                }
                held.push(cmd);
            }
        }
    }

    rounds.finish().await;
    let _ = fs::remove_file(&sock_path);
    Ok(())
}

#[cfg(test)]
mod news_tests;
