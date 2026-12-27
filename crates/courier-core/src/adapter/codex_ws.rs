//! Native WebSocket adapter for OpenAI Codex shared `app-server` (`codex-ws`),
//! aligned with official `codex app-server v2` JSON Schema (`ThreadStatus` tagged object + `includeTurns`).

use anyhow::{bail, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::path::PathBuf;
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{protocol::WebSocketConfig, Message},
    MaybeTlsStream, WebSocketStream,
};

use crate::fs_sec::validate_loopback_ws_url;
use crate::{AdapterOutcomeKind, CheckStartedRequest, DeliverRequest, StartedEvidence};

type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

#[derive(Debug, Clone, PartialEq, Eq)]
enum TurnStartRpcRejection {
    DropModel { message: String },
    DropEffort { message: String },
    DropBoth { message: String },
    NonOverride { message: String },
}

#[derive(Debug, Clone)]
pub struct CodexWsAdapter {
    ws_url: String,
    timeout_ms: u64,
    model: Option<String>,
    effort: Option<String>,
    writable_roots: Vec<PathBuf>,
}

impl CodexWsAdapter {
    pub fn new(ws_url: String, timeout_ms: u64) -> Result<Self> {
        validate_loopback_ws_url(&ws_url)?;
        Ok(Self { ws_url, timeout_ms, model: None, effort: None, writable_roots: Vec::new() })
    }

    pub(super) fn with_overrides(mut self, model: Option<String>, effort: Option<String>) -> Self {
        self.model = model;
        self.effort = effort;
        self
    }

    pub(super) fn with_writable_roots(mut self, writable_roots: Vec<PathBuf>) -> Self {
        self.writable_roots = writable_roots;
        self
    }

    fn format_applied_override_tag(
        sent_model: Option<&str>,
        sent_effort: Option<&str>,
        start_res: &Value,
        fallback_note: Option<&str>,
    ) -> String {
        let echo = |keys: &[&str]| {
            [&start_res["turn"], start_res]
                .iter()
                .find_map(|holder| keys.iter().find_map(|key| holder.get(key)))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        };
        let mut parts = Vec::new();
        for (key, sent, echoed) in [
            ("model", sent_model, echo(&["model"])),
            ("effort", sent_effort, echo(&["effort", "reasoningEffort"])),
        ] {
            match (sent, echoed) {
                (Some(request), Some(actual)) if request != actual => {
                    parts.push(format!("{key}={actual} [requested={request}]"))
                }
                (Some(value), _) | (None, Some(value)) => parts.push(format!("{key}={value}")),
                (None, None) => {}
            }
        }
        if let Some(note) = fallback_note {
            parts.push(format!("fallback={note}"));
        }
        if parts.is_empty() {
            return String::new();
        }
        format!(" ({})", parts.join(" "))
    }

    fn start_params_with_roots(
        req: &DeliverRequest,
        model: Option<&str>,
        effort: Option<&str>,
        writable_roots: &[PathBuf],
    ) -> Value {
        let mut params = json!({
            "threadId": req.target_session,
            "input": text_input(req),
        });
        if let Some(model) = model {
            params["model"] = json!(model);
        }
        if let Some(effort) = effort {
            params["effort"] = json!(effort);
        }
        if !writable_roots.is_empty() {
            params["approvalPolicy"] = json!("never");
            params["sandboxPolicy"] = json!({
                "type": "workspaceWrite", "networkAccess": false, "writableRoots": display_all(writable_roots),
            });
        }
        params
    }

    // Classify a correlated JSON-RPC -32600/-32602 turn/start rejection by error code
    // and shape rather than fixed exact message literals. Ambiguous replies ({error, result}),
    // server errors (-32000), and transport failures return None and remain DeliveryUncertain.
    fn classify_turn_start_rpc_error(
        err: &anyhow::Error,
        active_model: Option<&str>,
        active_effort: Option<&str>,
    ) -> Option<TurnStartRpcRejection> {
        let text = err.to_string();
        let raw = text.strip_prefix("codex app-server RPC turn/start error: ")?;
        let error: Value = serde_json::from_str(raw).ok()?;
        if !matches!(error.get("code")?.as_i64()?, -32600 | -32602) {
            return None;
        }
        let message = error["message"].as_str().map(str::trim);
        let message = message.filter(|s| !s.is_empty())?.to_owned();
        let data = error.get("data").map(Value::to_string).unwrap_or_default();
        let haystack = format!("{message} {data}").to_ascii_lowercase();
        let mentions = |word: &str| haystack.contains(&word.to_ascii_lowercase());
        let mentions_model = active_model.is_some_and(|m| mentions("model") || mentions(m));
        let mentions_effort = active_effort
            .is_some_and(|e| mentions("effort") || mentions("reasoning") || (e.len() >= 4 && mentions(e)));
        Some(match (mentions_model, mentions_effort) {
            (true, true) => TurnStartRpcRejection::DropBoth { message },
            (true, false) => TurnStartRpcRejection::DropModel { message },
            (false, true) => TurnStartRpcRejection::DropEffort { message },
            (false, false) => TurnStartRpcRejection::NonOverride { message },
        })
    }

    // Codex can send an entire thread/read result as a single frame. Accept
    // frames up to the existing 64 MiB message limit, keeping that limit intact.
    async fn connect(&self) -> Result<Socket> {
        let config = WebSocketConfig::default().max_frame_size(Some(64 << 20));
        let (socket, _) = connect_async_with_config(&self.ws_url, Some(config), false).await?;
        Ok(socket)
    }

    async fn rpc_exchange(ws: &mut Socket, id: u64, method: &str, params: Value) -> Result<Value> {
        let payload = json!({ "id": id, "method": method, "params": params });
        ws.send(Message::Text(payload.to_string().into())).await?;
        while let Some(frame) = ws.next().await {
            let text = match frame? {
                Message::Text(text) => text,
                Message::Ping(p) => {
                    ws.send(Message::Pong(p)).await?;
                    continue;
                }
                Message::Close(_) => bail!("codex app-server closed WebSocket during {method}"),
                _ => continue,
            };
            let mut reply: Value = serde_json::from_str(&text)?;
            if reply.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            match reply.get("error") {
                Some(_) if reply.get("result").is_some() => {
                    bail!("ambiguous codex app-server RPC {method} reply")
                }
                Some(err) => bail!("codex app-server RPC {method} error: {err}"),
                None => return Ok(reply["result"].take()),
            }
        }
        bail!("WebSocket stream ended waiting for RPC {method}")
    }

    fn carries_urgent(req: &DeliverRequest) -> bool {
        req.files.iter().any(|f| f.name.starts_with("URGENT-") || f.name.starts_with("RULING-"))
    }

    // Only request turn IDs when needed. Never fall back to reading the entire history.
    async fn recent_turns(ws: &mut Socket, target: &str) -> Result<Vec<Value>> {
        const LIMIT: usize = 20;
        let query = json!({"threadId": target, "limit": LIMIT, "sortDirection": "desc", "itemsView": "notLoaded"});
        let mut page = Self::rpc_exchange(ws, 3, "thread/turns/list", query).await?;
        let Some(Value::Array(rows)) = page.get_mut("data").map(Value::take) else {
            bail!("missing turn list");
        };
        let foreign = |v: &Value| v.get("threadId").is_some_and(|id| id != target);
        let malformed = |row: &Value| {
            row["id"].as_str().is_none_or(str::is_empty)
                || foreign(row)
                || !matches!(row["status"].as_str(), Some("inProgress" | "completed" | "failed" | "interrupted"))
        };
        if rows.len() > LIMIT || foreign(&page) || rows.iter().any(malformed) {
            bail!("invalid turn list");
        }
        Ok(rows)
    }

    /// Only an active, unblocked thread may be steered. Missing turn evidence
    /// leaves the batch deferred, with no fallback to turn/start.
    async fn steerable_turn_id(ws: &mut Socket, reply: &Value, target: &str) -> Option<String> {
        let thread = sound_thread(reply)?;
        let refuses_input = thread.get("canAcceptDirectInput").is_some_and(|v| v.as_bool() != Some(true));
        let status = thread.get("status")?;
        if thread["id"] != target || refuses_input || status["type"] != "active" {
            return None;
        }
        if let Some(flags) = status.get("activeFlags") {
            if !flags.as_array()?.is_empty() {
                return None;
            }
        }
        // Descending order puts the latest in-progress turn first. The server
        // still enforces expectedTurnId if the active turn changes in flight.
        Self::recent_turns(ws, target).await.ok()?.iter().find(|turn| turn["status"] == "inProgress")?["id"]
            .as_str()
            .map(str::to_owned)
    }

    /// Require positive v2 evidence at both boundaries. A stored thread can be
    /// resumed, but only the matching, idle resume reply can permit turn/start.
    fn thread_gate(result: &Result<Value>, target: &str, may_wake: bool) -> Result<(), AdapterOutcomeKind> {
        use AdapterOutcomeKind::{ProvenNotSent, SessionBusy, SessionWaitingOnUser};
        let reply = match result {
            Ok(reply) => reply,
            Err(err) => {
                let message = rpc_message(err).unwrap_or_default();
                if may_wake && message.strip_prefix("thread not loaded: ") == Some(target) {
                    return Ok(());
                }
                return Err(classify_codex_rpc_error(err, target).unwrap_or(ProvenNotSent));
            }
        };
        let thread = sound_thread(reply).ok_or(ProvenNotSent)?;
        let status = thread.get("status").ok_or(ProvenNotSent)?;
        if let Some(flags) = status.get("activeFlags") {
            let flags = flags.as_array().ok_or(ProvenNotSent)?;
            let waiting = |flag: &Value| flag == "waitingOnApproval" || flag == "waitingOnUserInput";
            if flags.iter().any(waiting) {
                return Err(SessionWaitingOnUser);
            }
            if !flags.is_empty() {
                return Err(SessionBusy);
            }
        }
        let not_loaded = status["type"] == "notLoaded";
        match status["type"].as_str() {
            Some("active") => return Err(SessionBusy),
            Some("idle") => {}
            Some("notLoaded") if may_wake => {}
            _ => return Err(ProvenNotSent),
        }
        if thread["id"] != target
            || thread
                .get("canAcceptDirectInput")
                .is_some_and(|v| v != &json!(true) && !(not_loaded && v.is_null()))
        {
            return Err(ProvenNotSent);
        }
        // Metadata-only reads may omit turns. Still reject contradictory inline
        // evidence when present and keep the matching idle resume gate intact.
        if may_wake && thread.get("turns").is_none() {
            return Ok(());
        }
        for turn in thread["turns"].as_array().ok_or(ProvenNotSent)? {
            match turn["status"].as_str() {
                Some("inProgress") => return Err(SessionBusy),
                Some("completed" | "failed" | "interrupted") => {}
                _ => return Err(ProvenNotSent),
            }
        }
        Ok(())
    }

    fn turn_evidence(turns: &[Value], req: &CheckStartedRequest) -> StartedEvidence {
        if req.batch_id.is_none() {
            // This observation is only for legacy circuit health, never evidence for a batch.
            let marker = |turn: &Value| {
                let (id, status) = (turn["id"].as_str()?, turn["status"].as_str()?);
                Some(format!("{id}:{status}"))
            };
            return StartedEvidence {
                started: false,
                external_progress_marker: turns.first().and_then(marker),
                evidence: "codex_ws thread/turns/list inspected unscoped thread health".to_string(),
            };
        }
        let exact = req.last_known_marker.clone().filter(|id| {
            let runs = |turn: &Value| {
                turn["id"] == *id && (turn["status"] == "inProgress" || turn["status"] == "completed")
            };
            !id.is_empty() && turns.iter().any(runs)
        });
        StartedEvidence {
            started: exact.is_some(),
            external_progress_marker: exact,
            evidence: "codex_ws thread/turns/list checked the exact turn ID".to_string(),
        }
    }
}

fn text_input(req: &DeliverRequest) -> Value {
    json!([{"type": "text", "text": req.pointer_text, "text_elements": []}])
}

fn non_empty(value: &Value) -> Option<String> {
    value.as_str().filter(|s| !s.is_empty()).map(str::to_string)
}

fn display_all(paths: &[PathBuf]) -> Vec<String> {
    paths.iter().map(|p| p.display().to_string()).collect()
}

/// The thread of a v2 reply, unless v1 or duplicated fields make the reply contradictory.
fn sound_thread(reply: &Value) -> Option<&Value> {
    let thread = reply.get("thread")?;
    let stray = |holder: &Value, keys: &[&str]| keys.iter().any(|key| holder.get(key).is_some());
    let contradictory = stray(reply, &["status", "turns", "activeFlags", "threadId", "id"])
        || stray(thread, &["activeFlags", "threadId"]);
    (!contradictory).then_some(thread)
}

/// Restrict recovery to the RPC error envelope, never arbitrary transport text.
fn rpc_message(err: &anyhow::Error) -> Option<String> {
    let text = err.to_string();
    let raw = text
        .strip_prefix("codex app-server RPC thread/read error: ")
        .or_else(|| text.strip_prefix("codex app-server RPC thread/resume error: "))?;
    let error: Value = serde_json::from_str(raw).ok()?;
    if error.get("code")?.as_i64()? != -32600 {
        return None;
    }
    Some(error.get("message")?.as_str()?.to_owned())
}

/// Map app-server JSON-RPC errors to a session state. Every error is code -32600, so only
/// the message can tell them apart, and only when it names this thread:
/// - `thread/resume` on an unknown id: `no rollout found for thread id <id>` -> not found
/// - another client holding the thread: `already has an active writer` -> busy
/// - `thread/read` on an unloaded or unknown id: `thread not loaded: <id>` -> no verdict
///   (resume decides; Codex can wake an unloaded thread)
///
/// Anything else stays a recoverable failure. An archived thread has no confirmed signal.
fn classify_codex_rpc_error(err: &anyhow::Error, thread_id: &str) -> Option<AdapterOutcomeKind> {
    let text = rpc_message(err)?;
    if text.contains("already has an active writer") {
        Some(AdapterOutcomeKind::SessionBusy)
    } else if text.strip_prefix("no rollout found for thread id ") == Some(thread_id) {
        Some(AdapterOutcomeKind::SessionNotFound)
    } else {
        None
    }
}

mod deliver;

#[cfg(test)]
mod tests;
