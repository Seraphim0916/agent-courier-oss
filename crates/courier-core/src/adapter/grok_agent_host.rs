//! Grok Build `agent-host-daemon` Unix-socket adapter (`grok_agent_host`).
//!
//! Speaks Connect HTTP/2 prior knowledge directly to `~/.grok/agent-host-daemon/daemon.sock`
//! (`http://localhost/agent.v1.AgentHostService/ListSessions` and `SendMessage`), the same
//! daemon socket that `agent-courier worker open` and `close` use—waking desktop conversations
//! on both Default and Beta Agents Window hosts with zero window driving, zero visible cursor,
//! and zero prompt text on `ps` argv (`curl -d @-` over `stdin`).

use super::{run_piped, unconfirmed};
use crate::adapter::apply_clean_agent_env;
use crate::fs_sec::validate_safe_session_id;
use crate::{
    AdapterDeliverOutcome, AdapterOutcomeKind, CheckStartedRequest, CourierAdapter, DeliverRequest,
    StartedEvidence,
};
use anyhow::Result;
use async_trait::async_trait;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::Duration;
use tokio::process::Command;

pub const SERVICE: &str = "agent.v1.AgentHostService";
const MARKER_PREFIX: &str = "gah";
const MAX_CURL_OUTPUT_BYTES: u64 = 4 * 1024 * 1024;

pub fn default_grok_agent_host_socket() -> PathBuf {
    let home = std::env::var_os("HOME").map_or_else(|| PathBuf::from("/tmp"), PathBuf::from);
    home.join(".grok/agent-host-daemon/daemon.sock")
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AgentHostMarker {
    turn_id: String,
    baseline_event: String,
    baseline_updated: String,
    batch_id: String,
}

impl AgentHostMarker {
    fn encode(&self) -> String {
        format!(
            "{MARKER_PREFIX}|{}|{}|{}|{}",
            self.turn_id, self.baseline_event, self.baseline_updated, self.batch_id
        )
    }

    fn decode(raw: &str) -> Option<Self> {
        let parts: Vec<_> = raw.splitn(5, '|').map(str::to_string).collect();
        let [prefix, turn_id, baseline_event, baseline_updated, batch_id] = parts.try_into().ok()?;
        (prefix == MARKER_PREFIX && !batch_id.is_empty()).then_some(Self {
            turn_id,
            baseline_event,
            baseline_updated,
            batch_id,
        })
    }
}

struct CurlPostOutcome {
    code: Option<i32>,
    http_status: u16,
    body_text: String,
    stderr: String,
}

fn split_http_status(output: &str) -> (&str, u16) {
    output
        .rsplit_once('\n')
        .and_then(|(body, code)| Some((body, code.trim().parse().ok()?)))
        .unwrap_or((output, 0))
}

fn field<'a>(value: &'a Value, camel: &str, snake: &str) -> Option<&'a Value> {
    value.get(camel).or_else(|| value.get(snake))
}

fn field_str<'a>(value: &'a Value, camel: &str, snake: &str) -> Option<&'a str> {
    field(value, camel, snake).and_then(Value::as_str)
}

fn session_is_archived(session: &Value) -> bool {
    let Some(marks) = session.get("marks") else {
        return false;
    };
    if field(marks, "isArchived", "is_archived").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    field(marks, "archivedAtMs", "archived_at_ms").is_some_and(|v| !v.is_null())
}

fn session_is_running(session: &Value) -> bool {
    field_str(session, "status", "status")
        .is_some_and(|status| status.rsplit(['_', '.']).next().unwrap_or(status).eq_ignore_ascii_case("RUNNING"))
}

fn session_activity_tokens(session: &Value) -> (String, String) {
    let token = |camel, snake| {
        field(session, camel, snake)
            .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_owned))
            .unwrap_or_default()
            .replace('|', "_")
    };
    (token("lastEventId", "last_event_id"), token("updatedAt", "updated_at"))
}

fn find_session<'a>(sessions: &'a [Value], id: &str) -> Option<&'a Value> {
    sessions.iter().find(|s| field_str(s, "sessionId", "session_id") == Some(id))
}

#[derive(Debug, Clone)]
pub struct GrokAgentHostAdapter {
    socket_path: PathBuf,
    preserve_env: Vec<String>,
    timeout_ms: u64,
}

impl GrokAgentHostAdapter {
    pub fn new(socket_path: Option<PathBuf>, preserve_env: Vec<String>, timeout_ms: u64) -> Self {
        Self { socket_path: socket_path.unwrap_or_else(default_grok_agent_host_socket), preserve_env, timeout_ms }
    }

    async fn post_rpc(&self, method: &str, body: &Value) -> std::io::Result<CurlPostOutcome> {
        let payload = serde_json::to_vec(body)?;
        let url = format!("http://localhost/{SERVICE}/{method}");
        let sock_str = self.socket_path.to_string_lossy().to_string();
        let max_secs = self.timeout_ms.max(1_000).div_ceil(1_000).to_string();
        let mut cmd = Command::new("/usr/bin/curl");
        cmd.args([
            "-sS",
            "-m",
            &max_secs,
            "--http2-prior-knowledge",
            "--unix-socket",
            &sock_str,
            "-H",
            "content-type: application/json",
            "-H",
            "connect-protocol-version: 1",
            "--data-binary",
            "@-",
            "-w",
            "\n%{http_code}",
            &url,
        ]);
        apply_clean_agent_env(&mut cmd, &[], &self.preserve_env);
        let limit = Duration::from_millis(self.timeout_ms.saturating_add(1_000));
        let run = run_piped(&mut cmd, &payload, MAX_CURL_OUTPUT_BYTES, limit).await?;
        let (code, stdout, stderr) = run.unwrap_or_else(|| {
            let late = format!("timed out after {}ms", self.timeout_ms);
            (None, String::new(), late)
        });
        let (body, http_status) = split_http_status(&stdout);
        Ok(CurlPostOutcome {
            code,
            http_status,
            body_text: body.trim().to_string(),
            stderr: stderr.trim().to_string(),
        })
    }

    async fn fetch_sessions(&self) -> Result<Vec<Value>, String> {
        if !self.socket_path.exists() {
            return Err(format!("Grok Build agent-host socket missing: {}", self.socket_path.display()));
        }
        let everything = json!({"allWorkspaces": true, "includeArchived": true});
        let res = self
            .post_rpc("ListSessions", &everything)
            .await
            .map_err(|e| format!("ListSessions spawn/io failed: {e}"))?;
        if res.code.is_none() || res.http_status != 200 {
            return Err(format!(
                "ListSessions failed (exit={:?}, http={}): {} {}",
                res.code, res.http_status, res.body_text, res.stderr
            ));
        }
        let mut parsed: Value =
            serde_json::from_str(&res.body_text).map_err(|e| format!("ListSessions output is not JSON: {e}"))?;
        match parsed.get_mut("sessions").map(Value::take) {
            Some(Value::Array(sessions)) => Ok(sessions),
            _ => Err("ListSessions response missing sessions array".to_string()),
        }
    }
}

#[async_trait]
impl CourierAdapter for GrokAgentHostAdapter {
    fn adapter_kind(&self) -> &'static str {
        "grok_agent_host"
    }

    async fn deliver(&self, req: &DeliverRequest) -> Result<AdapterDeliverOutcome> {
        use AdapterOutcomeKind::*;
        let id = &req.target_session;
        let refuse = |kind, evidence: String| Ok(AdapterDeliverOutcome::without_turn(kind, evidence));
        if let Err(err) = validate_safe_session_id(id) {
            return refuse(ProvenNotSent, err.to_string());
        }
        let sessions = match self.fetch_sessions().await {
            Ok(sessions) => sessions,
            Err(reason) => {
                let evidence = format!("grok_agent_host preflight unavailable before send: {reason}");
                return refuse(ProvenNotSent, evidence);
            }
        };
        let Some(session) = find_session(&sessions, id) else {
            let evidence = format!("session {id} is not listed by AgentHostService/ListSessions");
            return refuse(SessionNotFound, evidence);
        };
        if session_is_archived(session) {
            return refuse(SessionArchived, format!("session {id} is archived"));
        }
        if session_is_running(session) {
            let evidence = format!("session {id} is running a turn; deferring");
            return refuse(SessionBusy, evidence);
        }
        let (baseline_event, baseline_updated) = session_activity_tokens(session);
        let message = json!({ "sessionId": id, "text": req.pointer_text });
        let sent = match self.post_rpc("SendMessage", &message).await {
            Ok(sent) => sent,
            Err(e) => {
                let kind = match e.kind() {
                    std::io::ErrorKind::NotFound => ProvenNotSent,
                    _ => DeliveryUncertain,
                };
                let evidence = format!("grok_agent_host SendMessage spawn/io failed: {e}");
                return refuse(kind, evidence);
            }
        };
        let CurlPostOutcome { code, http_status, body_text, stderr } = sent;
        // Curl exit 7 (failed to connect to socket) proves nothing reached the daemon.
        if code == Some(7) && http_status == 0 {
            let evidence = format!("grok_agent_host socket connect failed before send: {stderr}");
            return refuse(ProvenNotSent, evidence);
        }
        if code.is_none() || http_status != 200 {
            if body_text.contains("Agent host session not found") {
                let evidence = format!("grok_agent_host SendMessage reported session not found: {body_text}");
                return refuse(SessionNotFound, evidence);
            }
            let evidence = format!(
                "grok_agent_host SendMessage ambiguous (exit={code:?}, http={http_status}): {body_text} {stderr}"
            );
            return refuse(DeliveryUncertain, evidence);
        }
        let Ok(parsed) = serde_json::from_str::<Value>(&body_text) else {
            let evidence = "grok_agent_host SendMessage returned non-JSON HTTP 200 reply";
            return refuse(DeliveryUncertain, evidence.to_string());
        };
        let turn = field_str(&parsed, "turnId", "turn_id").map(str::trim);
        let (kind, turn, evidence) = match turn.filter(|s| !s.is_empty()) {
            Some(turn) => (
                VerifiedStarted,
                turn.replace('|', "_"),
                format!("grok_agent_host SendMessage started turn {turn} on session {id}"),
            ),
            None => (
                TransportAccepted,
                "-".to_string(),
                format!("grok_agent_host SendMessage HTTP 200 without turnId on session {id}"),
            ),
        };
        let marker =
            AgentHostMarker { turn_id: turn, baseline_event, baseline_updated, batch_id: req.batch_id.clone() };
        Ok(AdapterDeliverOutcome { kind, turn_id: Some(marker.encode()), evidence })
    }

    async fn check_started(&self, req: &CheckStartedRequest) -> Result<StartedEvidence> {
        let id = &req.target_session;
        if validate_safe_session_id(id).is_err() {
            return unconfirmed("invalid target_session");
        }
        let sessions = match self.fetch_sessions().await {
            Ok(sessions) => sessions,
            Err(reason) => return unconfirmed(format!("ListSessions unavailable: {reason}")),
        };
        let Some(session) = find_session(&sessions, id) else {
            return unconfirmed(format!("session {id} not found in ListSessions"));
        };
        let (cur_evt, cur_upd) = session_activity_tokens(session);
        if req.batch_id.is_none() {
            return Ok(StartedEvidence {
                started: false,
                external_progress_marker: Some(format!("{MARKER_PREFIX}:obs:{cur_evt}:{cur_upd}")),
                evidence: format!("session {id} lastEventId={cur_evt} updatedAt={cur_upd}"),
            });
        }
        let Some(raw) = req.last_known_marker.as_deref() else {
            return unconfirmed("no deliver marker to compare against");
        };
        let Some(marker) = AgentHostMarker::decode(raw) else {
            return unconfirmed(format!("unrecognised grok_agent_host marker '{raw}'"));
        };
        if req.batch_id.as_deref() != Some(marker.batch_id.as_str()) {
            return unconfirmed("deliver marker belongs to another batch");
        }
        let started = marker.turn_id != "-"
            || session_is_running(session)
            || (!cur_evt.is_empty() && cur_evt != marker.baseline_event)
            || (!cur_upd.is_empty() && cur_upd != marker.baseline_updated);
        Ok(StartedEvidence {
            started,
            external_progress_marker: started.then(|| raw.to_string()),
            evidence: format!(
                "session {id} started={started} (evt={cur_evt}/{}, upd={cur_upd}/{})",
                marker.baseline_event, marker.baseline_updated
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_roundtrip_and_session_flags() {
        let m = AgentHostMarker {
            turn_id: "t-1".into(),
            baseline_event: "512".into(),
            baseline_updated: "2026-12-26T00:00:00Z".into(),
            batch_id: "batch:1".into(),
        };
        assert_eq!(AgentHostMarker::decode(&m.encode()), Some(m));
        for (marks, archived) in
            [(json!({"archivedAtMs": "123"}), true), (json!({"isArchived": true}), true), (json!({}), false)]
        {
            assert_eq!(session_is_archived(&json!({ "marks": marks })), archived);
        }
        for (status, running) in [("RUNNING", true), ("IDLE", false)] {
            let status = format!("AGENT_HOST_SESSION_STATUS_{status}");
            assert_eq!(session_is_running(&json!({ "status": status })), running);
        }
    }
}
