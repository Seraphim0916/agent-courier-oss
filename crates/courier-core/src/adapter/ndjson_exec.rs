//! External executable single-line `NDJSON` transport adapter protocol (`deliver` and `check_started`).

use super::{not_sent, run_piped, uncertain, unconfirmed};
use crate::fs_sec::validate_safe_session_id;
use crate::{
    AdapterDeliverOutcome, AdapterOutcomeKind, CheckStartedRequest, CourierAdapter, DeliverRequest,
    StartedEvidence,
};
use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::Duration;
use tokio::process::Command;

/// BSD `EX_TEMPFAIL` (75): child adapter explicitly signals that target is temporarily busy
/// or unreachable BEFORE any payload bytes were delivered (safe to retry without uncertain count).
pub const EXIT_CODE_PROVEN_NOT_SENT: i32 = 75;
const MAX_SHIM_OUTPUT_BYTES: u64 = 128 * 1024;

/// Envelope written as a single JSON line to the external adapter's `stdin`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum NdjsonWireRequest {
    Deliver {
        #[serde(flatten)]
        request: DeliverRequest,
    },
    CheckStarted {
        #[serde(flatten)]
        request: CheckStartedRequest,
    },
}

/// Expected single-line JSON response from an external adapter for `action = "deliver"`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NdjsonDeliverWireResponse {
    pub ok: bool,
    pub status: AdapterOutcomeKind,
    #[serde(default)]
    pub turn_id: Option<String>,
    #[serde(default)]
    pub evidence: String,
}

impl NdjsonDeliverWireResponse {
    /// A status that claims the payload reached the target.
    pub(super) fn says_arrived(&self) -> bool {
        use AdapterOutcomeKind::{Queued, TransportAccepted, VerifiedStarted};
        matches!(self.status, VerifiedStarted | TransportAccepted | Queued)
    }
}

pub(super) fn deliver_reply(
    status: AdapterOutcomeKind,
    turn_id: Option<String>,
    evidence: impl Into<String>,
) -> Result<(i32, String)> {
    let code = if status == AdapterOutcomeKind::ProvenNotSent { EXIT_CODE_PROVEN_NOT_SENT } else { 0 };
    let ok = !matches!(status, AdapterOutcomeKind::ProvenNotSent | AdapterOutcomeKind::DeliveryUncertain);
    let reply = NdjsonDeliverWireResponse { ok, status, turn_id, evidence: evidence.into() };
    Ok((code, serde_json::to_string(&reply)?))
}

pub(super) fn check_reply(
    started: bool,
    external_progress_marker: Option<String>,
    evidence: impl Into<String>,
) -> NdjsonCheckWireResponse {
    NdjsonCheckWireResponse { ok: true, started, external_progress_marker, evidence: evidence.into() }
}

/// Expected single-line JSON response from an external adapter for `action = "check_started"`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NdjsonCheckWireResponse {
    pub ok: bool,
    pub started: bool,
    #[serde(default)]
    pub external_progress_marker: Option<String>,
    #[serde(default)]
    pub evidence: String,
}

#[derive(Debug, Clone)]
pub struct NdjsonExecAdapter {
    program: String,
    args: Vec<String>,
    env: BTreeMap<String, String>,
    timeout_ms: u64,
}

impl NdjsonExecAdapter {
    pub fn new(program: String, args: Vec<String>, env: BTreeMap<String, String>, timeout_ms: u64) -> Self {
        Self { program, args, env, timeout_ms }
    }

    async fn run_wire(&self, wire: &NdjsonWireRequest) -> Result<(Option<i32>, String, String)> {
        let mut line = serde_json::to_vec(wire)?;
        line.push(b'\n');
        let mut cmd = Command::new(&self.program);
        cmd.args(&self.args).envs(&self.env);
        let limit = Duration::from_millis(self.timeout_ms);
        let run = run_piped(&mut cmd, &line, MAX_SHIM_OUTPUT_BYTES, limit).await?;
        Ok(run.unwrap_or_else(|| (None, String::new(), "ndjson adapter timed out".to_string())))
    }

    /// The first non-blank output line, if it is the expected JSON response.
    fn reply<T: serde::de::DeserializeOwned>(stdout: &str) -> Option<T> {
        let line = stdout.lines().find(|l| !l.trim().is_empty())?;
        serde_json::from_str(line).ok()
    }
}

#[async_trait]
impl CourierAdapter for NdjsonExecAdapter {
    fn adapter_kind(&self) -> &'static str {
        "ndjson_exec"
    }

    async fn deliver(&self, req: &DeliverRequest) -> Result<AdapterDeliverOutcome> {
        if let Err(err) = validate_safe_session_id(&req.target_session) {
            return not_sent(err.to_string());
        }
        let wire = NdjsonWireRequest::Deliver { request: req.clone() };
        let (code, stdout, stderr) = match self.run_wire(&wire).await {
            Ok(reply) => reply,
            Err(err) => {
                let io_kind = err.downcast_ref::<std::io::Error>().map(|e| e.kind());
                if io_kind == Some(std::io::ErrorKind::NotFound) {
                    return not_sent(format!("adapter executable not found: {}", self.program));
                }
                return uncertain(format!("adapter spawn error: {err}"));
            }
        };
        if code.is_none() {
            return uncertain(format!("adapter timed out after {}ms", self.timeout_ms));
        }
        if code == Some(EXIT_CODE_PROVEN_NOT_SENT) {
            return not_sent(format!(
                "adapter exited {EXIT_CODE_PROVEN_NOT_SENT} (proven not sent): {}",
                stderr.trim()
            ));
        }
        let Some(parsed) = Self::reply::<NdjsonDeliverWireResponse>(&stdout) else {
            return uncertain(format!(
                "unparseable or non-zero ndjson response (code={code:?}): {}",
                stderr.trim()
            ));
        };
        let (kind, evidence) = if parsed.says_arrived() && !(parsed.ok && code == Some(0)) {
            let evidence = format!(
                "adapter says {:?} but ok={} and exit code {code:?}: {}",
                parsed.status, parsed.ok, parsed.evidence
            );
            (AdapterOutcomeKind::DeliveryUncertain, evidence)
        } else if parsed.evidence.is_empty() {
            (parsed.status, format!("ndjson ok={}", parsed.ok))
        } else {
            (parsed.status, parsed.evidence)
        };
        Ok(AdapterDeliverOutcome { kind, turn_id: parsed.turn_id, evidence })
    }

    async fn check_started(&self, req: &CheckStartedRequest) -> Result<StartedEvidence> {
        if validate_safe_session_id(&req.target_session).is_err() {
            return unconfirmed("invalid target_session");
        }
        let wire = NdjsonWireRequest::CheckStarted { request: req.clone() };
        let (code, stdout, stderr) = match self.run_wire(&wire).await {
            Ok(reply) => reply,
            Err(err) => return unconfirmed(format!("check_started error: {err}")),
        };
        let parsed: Option<NdjsonCheckWireResponse> = Self::reply(&stdout);
        let Some(parsed) = parsed.filter(|_| code == Some(0)) else {
            return unconfirmed(format!("check_started unconfirmed (code={code:?}): {}", stderr.trim()));
        };
        Ok(StartedEvidence {
            started: parsed.ok && parsed.started,
            external_progress_marker: parsed.external_progress_marker.filter(|_| parsed.ok),
            evidence: parsed.evidence,
        })
    }
}
