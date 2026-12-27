//! Read one control request and apply it to the running engine.
use super::*;
use crate::engine::{current_epoch_ms, CourierEngine};
use crate::watcher::SelfHealingWatcher;
use anyhow::Result;
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;
use tokio::sync::mpsc;

pub(super) async fn handle_raw_control_socket(
    mut stream: UnixStream,
    ctrl_tx: mpsc::Sender<ValidatedControlCommand>,
) {
    let req = match read_request(&mut stream).await {
        Ok(Some(req)) => req,
        Ok(None) => return,
        Err(message) => {
            let _ = write_control_reply(&mut stream, &ControlResponse::Error { message }).await;
            return;
        }
    };
    let reply_timeout = if matches!(req, ControlRequest::Reload | ControlRequest::Adopt { .. }) {
        CONTROL_HELD_REPLY_TIMEOUT
    } else {
        CONTROL_IO_TIMEOUT
    };
    let (reply_tx, reply_rx) = oneshot::channel();
    let command = ValidatedControlCommand { req, reply_tx };
    if ctrl_tx.send(command).await.is_err() {
        return;
    }
    if let Ok(Ok(resp)) = tokio::time::timeout(reply_timeout, reply_rx).await {
        let _ = write_control_reply(&mut stream, &resp).await;
    }
}

/// `None`: the client closed without asking for anything.
async fn read_request(stream: &mut UnixStream) -> Result<Option<ControlRequest>, String> {
    let read = read_bounded_line(stream, MAX_CONTROL_LINE_BYTES);
    let raw_bytes = tokio::time::timeout(CONTROL_IO_TIMEOUT, read)
        .await
        .map_err(|_| "control socket read timed out")?
        .map_err(|err| format!("read error: {err}"))?;
    if raw_bytes.is_empty() {
        return Ok(None);
    }
    let line = std::str::from_utf8(&raw_bytes).map_err(|_| "control request is not valid UTF-8")?;
    let req = serde_json::from_str(line).map_err(|err| format!("invalid control JSON: {err}"))?;
    Ok(Some(req))
}

async fn write_control_reply(stream: &mut UnixStream, resp: &ControlResponse) -> Result<()> {
    let mut out = serde_json::to_vec(resp)?;
    out.push(b'\n');
    tokio::time::timeout(CONTROL_IO_TIMEOUT, async {
        stream.write_all(&out).await?;
        stream.shutdown().await
    })
    .await??;
    Ok(())
}

pub(super) fn execute_control_command(
    req: ControlRequest,
    engine: &mut CourierEngine,
    config_path: &Path,
    watcher: &mut SelfHealingWatcher,
    watched_dirs: &mut Vec<PathBuf>,
) -> ControlResponse {
    let now_ms = current_epoch_ms();
    let answer = || -> Result<ControlResponse> {
        Ok(match req {
            ControlRequest::Ping => ControlResponse::Pong { pid: std::process::id() },
            ControlRequest::Status => ControlResponse::Status { targets: engine.status_snapshots(now_ms)? },
            ControlRequest::Unhalt { target, dry_run } => {
                ControlResponse::Unhalt { outcome: engine.manual_unhalt(&target, dry_run, now_ms)? }
            }
            ControlRequest::Reload => {
                let new_cfg = CourierConfig::load_from_path(config_path)?;
                let targets = new_cfg.targets.len();
                engine.reload_targets(new_cfg, now_ms)?;
                *watched_dirs = inbox_dirs(engine.config());
                watcher.reconcile_directories(watched_dirs);
                ControlResponse::Reloaded { targets }
            }
            ControlRequest::Adopt { target } => {
                let new_cfg = CourierConfig::load_from_path(config_path)?;
                engine.adopt_empty_target(new_cfg, &target, now_ms)?;
                *watched_dirs = inbox_dirs(engine.config());
                watcher.reconcile_directories(watched_dirs);
                // Only an inbox without letters is adopted.
                let versions = 0;
                ControlResponse::Adopted { target, versions }
            }
            ControlRequest::Shutdown => ControlResponse::ShuttingDown,
        })
    };
    answer().unwrap_or_else(|err| ControlResponse::Error { message: err.to_string() })
}
