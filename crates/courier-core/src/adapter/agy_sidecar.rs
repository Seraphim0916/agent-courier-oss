//! `agy-sidecar-shim` contract implementation for Antigravity Desktop conversations.
//! - Unconfigured (`model == None`) `local_bridge` targets run the 3-arg legacy path:
//!   3-element `agentapi send-message <conversation_id> <pointer_text>` verified against
//!   `sender=system` `SYSTEM_MESSAGE` steps (or inline `<SYSTEM_MESSAGE>` blocks in `GENERIC`
//!   tool-response steps) in `transcript.jsonl` / `transcript_full.jsonl`.
//! - Model-bound (`model == Some(slug)`) `local_bridge` targets run the 5-element user-mode path:
//!   `agentapi send-message --as-user --model=<slug> <conversation_id> <pointer_text>` verified
//!   strictly by a post-baseline row with `type == "USER_INPUT"`, `source == "USER_EXPLICIT"`,
//!   `status == "DONE"`, `step_index > pre_send_max_step_index`, and `content` carrying the exact
//!   pointer text of the batch, reporting the matched file (`transcript.jsonl` or
//!   `transcript_full.jsonl`) and `step_index`.

use crate::adapter::local_bridge::BatchWitness;
use crate::adapter::ndjson_exec::{deliver_reply, NdjsonWireRequest};
use crate::adapter::poll_until;
use crate::fs_sec::{open_regular_nofollow_ro, validate_safe_session_id};
use crate::{AdapterOutcomeKind, CheckStartedRequest, DeliverRequest};
use anyhow::Result;
use chrono::DateTime;
use regex::Regex;
use serde_json::Value;
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

pub const DEFAULT_AGY_CONFIRM_WAIT_MS: u64 = 5_000;
const MAX_AGY_LINE_BYTES: usize = 2 * 1024 * 1024;
/// Timestamp slack relative to the original recorded transport acceptance.
const CREATED_AT_SLACK_SECS: i64 = 15;
/// Bounded tail window (8 MiB) when falling back to `transcript_full.jsonl` for truncated rows.
const FULL_TRANSCRIPT_TAIL_SCAN_BYTES: u64 = 8 * 1024 * 1024;
/// Fail-closed bound for an open `ask_question` modal: if unchanged > 4h, stop deferring.
const MAX_MODAL_WAIT_SECS: i64 = 4 * 3600;
const INLINE_SYS_PREAMBLE: &str = "The following is a <SYSTEM_MESSAGE> not actually sent by the user. It is provided by the system as important information to pay attention to.";
const OPEN_SYS_TAG: &str = "<SYSTEM_MESSAGE>";
const CLOSE_SYS_TAG: &str = "</SYSTEM_MESSAGE>";
const OPEN_USER_REQ_TAG: &str = "<USER_REQUEST>";
const CLOSE_USER_REQ_TAG: &str = "</USER_REQUEST>";
const PRE_STEP_MARKER_PREFIX: &str = "pre_step:";
const USER_INPUT_STEP_PREFIX: &str = "user_input_step:";

#[derive(Debug, Clone)]
pub struct AgySidecarShimConfig {
    /// Per-seat trusted startup model map scoped strictly to `(mailbox_id, session_id)` targets
    /// sharing this bridge's socket. Never authorize model overrides via socket wire input.
    pub model_bindings: SidecarModelBindings,
    pub agentapi_bin: String,
    pub transcript_root: Option<PathBuf>,
    pub confirm_wait_ms: u64,
    pub exec_timeout_ms: u64,
}

/// Shared-socket per-seat isolation map built strictly from trusted `local_bridge` config
/// entries. Normalizes relative and pre-bind symlinked socket paths without requiring `.sock`
/// to exist yet, binds validated `(mailbox_id, session_id)` Antigravity seats to their configured
/// `model`, fails closed on drifted `(mailbox_id, session_id)` pairs or invalid/effort/forbidden
/// overrides, and rejects cross-socket misrouted requests while leaving unconfigured siblings on
/// the 3-arg legacy path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SidecarModelBindings {
    /// Same-socket seats with a `model` or `effort` override.
    bound: Vec<BoundSeat>,
    /// `(mailbox_id, session_id)` of targets that belong to another `local_bridge` socket.
    foreign: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BoundSeat {
    mailbox: String,
    session: String,
    /// The model slug, or why the override is refused (e.g. `effort`, forbidden reserved UUID,
    /// bad slug).
    model: Result<String, String>,
}

fn normalize_socket_path(state_dir: &Path, sock: &Path) -> PathBuf {
    crate::config::resolve_with_canonical_ancestor(&state_dir.join(sock))
}

impl SidecarModelBindings {
    pub fn any_local_bridge_override(config: &crate::CourierConfig) -> bool {
        config.targets.iter().any(|t| {
            matches!(t.adapter, crate::AdapterConfig::LocalBridge { .. })
                && (t.model.is_some() || t.effort.is_some())
        })
    }

    pub fn from_config_for_socket(config: &crate::CourierConfig, bridge_socket: &Path) -> Self {
        let norm_bridge = normalize_socket_path(&config.state_dir, bridge_socket);
        let mut out = Self::default();
        for target in &config.targets {
            let Some(socket) = crate::config::effective_local_bridge_socket(&config.state_dir, target) else {
                continue;
            };
            let seat = (target.id.clone(), target.session_id.clone());
            if socket != norm_bridge {
                out.foreign.push(seat);
                continue;
            }
            let overrides = [
                target.model.as_ref().map(|m| format!("model={m}")),
                target.effort.as_ref().map(|e| format!("effort={e}")),
            ];
            let overrides: Vec<_> = overrides.into_iter().flatten().collect();
            if overrides.is_empty() {
                continue;
            }
            let model = match crate::config::validate_agy_local_bridge_model_target(config, target) {
                Ok(()) => match &target.model {
                    Some(model) => Ok(model.clone()),
                    None => continue,
                },
                Err(reason) => Err(format!("{}: {reason}", overrides.join(" "))),
            };
            let (mailbox, session) = seat;
            out.bound.push(BoundSeat { mailbox, session, model });
        }
        out
    }

    pub fn active_model_for(&self, mailbox: &str, session: &str) -> Option<&str> {
        self.resolve(mailbox, session).ok().flatten()
    }

    pub fn is_model_bound(&self, mailbox: &str, session: &str) -> bool {
        self.bound.iter().any(|seat| seat.mailbox == mailbox || seat.session.eq_ignore_ascii_case(session))
    }

    pub fn refusal_reason(&self, mailbox: &str, session: &str) -> Option<String> {
        self.resolve(mailbox, session).err()
    }

    fn resolve(&self, mailbox: &str, session: &str) -> Result<Option<&str>, String> {
        if crate::config::is_forbidden_conversation_session(session) {
            return Err(format!(
                "refused pre-send: session '{session}' is a strictly forbidden conversation target"
            ));
        }
        let seat = |blocked: bool| {
            let mut seats = self.bound.iter().filter(|s| s.model.is_err() == blocked);
            let mut same_session = seats.clone();
            seats
                .find(|s| s.mailbox == mailbox)
                .or_else(|| same_session.rfind(|s| s.session.eq_ignore_ascii_case(session)))
        };
        if let Some(Err(detail)) = seat(true).map(|s| &s.model) {
            return Err(format!("refused pre-send for {detail}"));
        }
        let elsewhere = |(id, sess): &(String, String)| id == mailbox || sess.eq_ignore_ascii_case(session);
        if self.foreign.iter().any(elsewhere) {
            return Err(format!(
                "refused pre-send for mailbox '{mailbox}' session '{session}': target belongs to another bridge socket"
            ));
        }
        let Some((bound, Ok(model))) = seat(false).map(|s| (s, &s.model)) else {
            return Ok(None);
        };
        let (expected_mb, expected_sess) = (&bound.mailbox, &bound.session);
        let mismatch = if expected_mb != mailbox {
            format!("session '{session}' is bound to mailbox '{expected_mb}', not '{mailbox}'")
        } else if !expected_sess.eq_ignore_ascii_case(session) {
            format!("mailbox '{mailbox}' drifted from configured session '{expected_sess}' to '{session}'")
        } else if expected_sess != session {
            format!("session '{session}' case does not match configured session '{expected_sess}'")
        } else {
            return Ok(Some(model));
        };
        Err(format!("refused pre-send for model={model}: {mismatch}"))
    }

    pub fn is_empty(&self) -> bool {
        self.bound.is_empty() && self.foreign.is_empty()
    }
}

fn send_args_with_model(session: &str, pointer: &str, model: Option<&str>) -> Vec<String> {
    let mut args = vec!["send-message".to_owned()];
    if let Some(id) = model {
        args.extend(["--as-user".to_owned(), format!("--model={id}")]);
    }
    args.extend([session.to_owned(), pointer.to_owned()]);
    args
}

#[derive(Debug, Default)]
struct TranscriptScanOutcome {
    matched_step: Option<String>,
    latest_model_step: Option<String>,
    saw_truncated_content: bool,
    waiting_on_user: bool,
    waiting_since_sec: Option<i64>,
}

pub async fn execute_agy_sidecar_shim(
    cfg: &AgySidecarShimConfig,
    wire: &NdjsonWireRequest,
) -> Result<(i32, String)> {
    match wire {
        NdjsonWireRequest::Deliver { request } => deliver_via_agentapi(cfg, request).await,
        NdjsonWireRequest::CheckStarted { request } => {
            let resp = check_agy_transcript(cfg, request)?;
            Ok((0, serde_json::to_string(&resp)?))
        }
    }
}

/// `transcript.jsonl` and `transcript_full.jsonl` of a conversation, confined to the root.
fn transcripts(cfg: &AgySidecarShimConfig, id: &str) -> (Option<PathBuf>, Option<PathBuf>) {
    let logs = || {
        validate_safe_session_id(id).ok()?;
        let root = fs::canonicalize(cfg.transcript_root.as_ref()?).ok()?;
        Some((root.join(id).join(".system_generated/logs"), root))
    };
    let file = |name| {
        let (dir, root) = logs()?;
        match fs::canonicalize(dir.join(name)) {
            Ok(file) => file.starts_with(root).then_some(file),
            Err(_) => Some(dir.join(name)),
        }
    };
    (file("transcript.jsonl"), file("transcript_full.jsonl"))
}

async fn deliver_via_agentapi(cfg: &AgySidecarShimConfig, req: &DeliverRequest) -> Result<(i32, String)> {
    use AdapterOutcomeKind::*;
    let id = &req.target_session;
    if let Err(err) = validate_safe_session_id(id) {
        return deliver_reply(ProvenNotSent, None, err.to_string());
    }

    // Refuse leading '-' on pointer_text pre-send (ProvenNotSent, 0 agentapi spawns):
    // `agentapi send-message --help` does not document `--` end-of-options, so a
    // direct-socket request starting with '-' could be parsed as a CLI flag.
    if req.pointer_text.starts_with('-') {
        let evidence = "refused pre-send: pointer_text must not start with '-' (flag-injection guard; agentapi send-message does not document '--')";
        return deliver_reply(ProvenNotSent, None, evidence);
    }

    // Per-seat shared-socket isolation & anti-halt gate: fail closed with ProvenNotSent
    // (0 agentapi spawns, 0 DeliveryUncertain) if mailbox_id or target_session is model/effort-bound
    // or belongs to another bridge socket. Unconfigured same-socket siblings run legacy delivery.
    let active_model = match cfg.model_bindings.resolve(&req.mailbox_id, id) {
        Ok(model) => model,
        Err(reason) => return deliver_reply(ProvenNotSent, None, reason),
    };
    let sent_sec = wall_clock_sec().unwrap_or(0).saturating_sub(2);
    let (tfile, tfull) = transcripts(cfg, id);
    if active_model.is_some() && tfile.is_none() {
        let evidence = "refused pre-send: model-bound Antigravity delivery requires a valid --transcript-root directory for USER_INPUT receipt verification";
        return deliver_reply(ProvenNotSent, None, evidence);
    }
    if let Some(path) = &tfile {
        let mut pre_scan = scan_agy_transcript_with_full_fallback(path, 0, tfull.as_deref(), None, None, 0);
        apply_modal_wait_bound(&mut pre_scan, sent_sec);
        if pre_scan.waiting_on_user {
            let evidence = "waiting_on_user: Antigravity modal/ask_question open in transcript.jsonl";
            return deliver_reply(SessionWaitingOnUser, None, evidence);
        }
    }
    let size = |file: &Option<PathBuf>| file.as_deref().map_or(0, file_len);
    let (offset_before, full_offset_before) = (size(&tfile), size(&tfull));
    let pre_max_step =
        active_model.and_then(|_| compute_pre_send_max_step_index(tfile.as_deref(), tfull.as_deref()));
    let mut cmd = Command::new(&cfg.agentapi_bin);
    cmd.args(send_args_with_model(id, &req.pointer_text, active_model))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            return deliver_reply(ProvenNotSent, None, format!("agentapi spawn failed: {err}"));
        }
    };
    let limit = Duration::from_millis(cfg.exec_timeout_ms);
    let Ok(Ok(out)) = tokio::time::timeout(limit, child.wait_with_output()).await else {
        return deliver_reply(DeliveryUncertain, None, "agentapi send-message timed out");
    };
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let evidence = format!("agentapi exited {:?}: {}", out.status.code(), stderr.trim());
        return deliver_reply(DeliveryUncertain, None, evidence);
    }

    if let Some(model_id) = active_model {
        let query = ReceiptQuery {
            steps: UserInputStepConstraint::After(pre_max_step),
            target: UserInputTarget::ExactPointer(&req.pointer_text),
            min_created_sec: sent_sec.saturating_sub(CREATED_AT_SLACK_SECS),
        };
        let receipt = poll_until(cfg.confirm_wait_ms, || {
            let (tfile, tfull) = transcripts(cfg, id);
            query.find((tfile.as_deref(), offset_before), (tfull.as_deref(), Some(full_offset_before)))
        });
        if let Some((file, step)) = receipt.await {
            let marker = format!("{USER_INPUT_STEP_PREFIX}{step}");
            let evidence =
                format!("{file} confirmed USER_INPUT USER_EXPLICIT DONE at step_index={step} (model={model_id})");
            return deliver_reply(VerifiedStarted, Some(marker), evidence);
        }
        let pre_step = pre_max_step.map_or_else(|| "none".to_string(), |idx| idx.to_string());
        let evidence = format!(
            "agentapi --as-user --model={model_id} exited 0; awaiting USER_INPUT USER_EXPLICIT DONE transcript receipt (pre_send_max_step_index={pre_step})"
        );
        let marker = format!("{PRE_STEP_MARKER_PREFIX}{pre_step}");
        return deliver_reply(TransportAccepted, Some(marker), evidence);
    }

    let marker = BatchWitness::new(&req.mailbox_id, &req.batch_id);
    if let Some(path) = &tfile {
        let step = poll_until(cfg.confirm_wait_ms, || {
            scan_agy_transcript_with_full_fallback(
                path,
                offset_before,
                tfull.as_deref(),
                Some(full_offset_before),
                marker.as_ref(),
                sent_sec,
            )
            .matched_step
        });
        if let Some(step) = step.await {
            let evidence = "transcript.jsonl confirmed sender=system SYSTEM_MESSAGE";
            return deliver_reply(VerifiedStarted, Some(step), evidence);
        }
    }
    let evidence = "agentapi exited 0; awaiting sender=system SYSTEM_MESSAGE confirmation";
    deliver_reply(TransportAccepted, None, evidence)
}

mod receipt;
mod system;
#[cfg(test)]
use receipt::max_step_index_in_file;
use receipt::{
    check_agy_transcript, compute_pre_send_max_step_index, ReceiptQuery, UserInputStepConstraint, UserInputTarget,
};
use system::{apply_modal_wait_bound, file_len, scan_agy_transcript_with_full_fallback, wall_clock_sec};

#[cfg(test)]
mod tests;
