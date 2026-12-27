//! Deliver and confirm a Codex turn over the shared app-server socket.
use super::*;
use crate::adapter::{not_sent, uncertain, unconfirmed};
use crate::fs_sec::validate_safe_session_id;
use crate::{AdapterDeliverOutcome, CourierAdapter};
use anyhow::anyhow;
use async_trait::async_trait;
use std::time::Duration;

#[async_trait]
impl CourierAdapter for CodexWsAdapter {
    fn adapter_kind(&self) -> &'static str {
        "codex_ws"
    }

    async fn deliver(&self, req: &DeliverRequest) -> Result<AdapterDeliverOutcome> {
        if let Err(err) = validate_safe_session_id(&req.target_session) {
            return not_sent(err.to_string());
        }
        let timeout = Duration::from_millis(self.timeout_ms);
        let mut ws = match tokio::time::timeout(timeout, self.connect()).await {
            Ok(Ok(socket)) => socket,
            Ok(Err(err)) => {
                return not_sent(format!("codex_ws connect failed before send: {err}"));
            }
            Err(_) => return not_sent("codex_ws handshake timed out before send"),
        };
        let mut transmitted = false;
        let exchange = async {
            let outcome = self.deliver_over(&mut ws, req, &mut transmitted).await?;
            let _ = ws.close(None).await;
            Ok(outcome)
        };
        let outcome = tokio::time::timeout(timeout, exchange).await;
        match outcome.unwrap_or_else(|_| Err(anyhow!("codex_ws RPC timed out"))) {
            Err(err) if transmitted => uncertain(format!("codex_ws failed after turn/start transmit: {err}")),
            Err(err) => not_sent(format!("codex_ws failed before turn/start: {err}")),
            outcome => outcome,
        }
    }

    async fn check_started(&self, req: &CheckStartedRequest) -> Result<StartedEvidence> {
        if validate_safe_session_id(&req.target_session).is_err() {
            return unconfirmed("invalid target_session");
        }
        let timeout = Duration::from_millis(self.timeout_ms);
        let Ok(Ok(mut ws)) = tokio::time::timeout(timeout, self.connect()).await else {
            return unconfirmed("codex_ws check_started could not connect");
        };
        let res = tokio::time::timeout(timeout, async {
            Self::initialize(&mut ws).await?;
            let read = Self::read_thread(&mut ws, &req.target_session).await?;
            if read["thread"]["id"] != *req.target_session {
                bail!("missing or mismatched thread identity");
            }
            let turns = Self::recent_turns(&mut ws, &req.target_session).await;
            let _ = ws.close(None).await;
            turns
        })
        .await;
        let Ok(Ok(turns)) = res else {
            // A status alone cannot witness the start of this particular batch.
            return unconfirmed("codex_ws thread/read or bounded thread/turns/list unavailable");
        };
        Ok(Self::turn_evidence(&turns, req))
    }
}

impl CodexWsAdapter {
    async fn initialize(ws: &mut Socket) -> Result<()> {
        let params = json!({
            "clientInfo": {"name":"agent-courier", "title":"Agent Courier", "version":"0.1.0"},
            "capabilities": {"experimentalApi":true},
        });
        Self::rpc_exchange(ws, 1, "initialize", params).await?;
        let ready = json!({ "method": "initialized" }).to_string();
        ws.send(Message::Text(ready.into())).await?;
        Ok(())
    }

    async fn read_thread(ws: &mut Socket, id: &str) -> Result<Value> {
        let params = json!({"threadId": id, "includeTurns": false});
        Self::rpc_exchange(ws, 2, "thread/read", params).await
    }

    /// Check the thread, resume it and start a turn. `transmitted` is set right before the first
    /// request that can start work: from there on a failure is uncertain.
    async fn deliver_over(
        &self,
        ws: &mut Socket,
        req: &DeliverRequest,
        transmitted: &mut bool,
    ) -> Result<AdapterDeliverOutcome> {
        let target = req.target_session.as_str();
        let deferred = |step: &str, kind: AdapterOutcomeKind| {
            let evidence = format!("codex_ws {step} deferred before turn/start ({kind:?})");
            Ok(AdapterDeliverOutcome::without_turn(kind, evidence))
        };
        Self::initialize(ws).await?;
        // Status may change while resuming. Never start on a bare RPC acknowledgement.
        // Urgent batches (`URGENT-*` / `RULING-*`) may steer an active Codex turn via
        // official `turn/steer` (`expectedTurnId` precondition) when not waiting on user input.
        let read = Self::read_thread(ws, target).await;
        if let Err(kind) = Self::thread_gate(&read, target, true) {
            if let (AdapterOutcomeKind::SessionBusy, true, Ok(reply)) = (&kind, Self::carries_urgent(req), &read) {
                if let Some(turn) = Self::steerable_turn_id(ws, reply, target).await {
                    *transmitted = true;
                    return Self::steer(ws, req, &turn).await;
                }
            }
            return deferred("thread/read", kind);
        }
        let mut params = json!({"threadId": target, "excludeTurns": true});
        if !self.writable_roots.is_empty() {
            params["sandbox"] = json!("workspace-write");
            params["approvalPolicy"] = json!("never");
            params["config"] = json!({
                "sandbox_workspace_write": { "writable_roots": display_all(&self.writable_roots) }
            });
        }
        let resumed = Self::rpc_exchange(ws, 3, "thread/resume", params).await;
        if let Err(kind) = Self::thread_gate(&resumed, target, false) {
            return deferred("thread/resume", kind);
        }
        *transmitted = true;
        self.start_turn(ws, req).await
    }

    async fn steer(ws: &mut Socket, req: &DeliverRequest, turn: &str) -> Result<AdapterDeliverOutcome> {
        let params = json!({
            "threadId": req.target_session, "expectedTurnId": turn, "input": text_input(req),
        });
        let reply = match Self::rpc_exchange(ws, 4, "turn/steer", params).await {
            Err(err) if err.to_string().starts_with("codex app-server RPC turn/steer error: ") => {
                return not_sent(format!("codex_ws turn/steer rejected: {err}"));
            }
            reply => reply?,
        };
        let turn_id = non_empty(&reply["turnId"]);
        let (kind, evidence) = if turn_id.as_deref() == Some(turn) {
            (AdapterOutcomeKind::VerifiedStarted, format!("codex_ws turn/steer accepted for active turn {turn}"))
        } else {
            (
                AdapterOutcomeKind::TransportAccepted,
                "codex_ws turn/steer accepted without matching turnId witness".to_string(),
            )
        };
        Ok(AdapterDeliverOutcome { kind, turn_id, evidence })
    }

    /// Start a turn, dropping a rejected model or effort override and trying again without it.
    async fn start_turn(&self, ws: &mut Socket, req: &DeliverRequest) -> Result<AdapterDeliverOutcome> {
        use TurnStartRpcRejection::{DropBoth, DropEffort, DropModel, NonOverride};
        let mut model = self.model.as_deref();
        let mut effort = self.effort.as_deref();
        let mut warnings = String::new();
        let mut rpc_id = 4;
        let reply = loop {
            let params = Self::start_params_with_roots(req, model, effort, &self.writable_roots);
            let err = match Self::rpc_exchange(ws, rpc_id, "turn/start", params).await {
                Ok(reply) => break reply,
                Err(err) => err,
            };
            let rejection = Self::classify_turn_start_rpc_error(&err, model, effort);
            let (what, retry, message) = match rejection {
                Some(DropModel { message }) => ("model", "without model", message),
                Some(DropEffort { message }) => ("effort", "without effort", message),
                Some(DropBoth { message }) => ("model+effort", "with session defaults", message),
                Some(NonOverride { message }) => {
                    return not_sent(format!("{warnings}codex_ws turn/start rejected before start ({message})"));
                }
                None => return Err(anyhow!("{warnings}{err}")),
            };
            model = model.filter(|_| what == "effort");
            effort = effort.filter(|_| what == "model");
            warnings += &format!("turn/start rejected {what} ({message}); retrying {retry}. ");
            rpc_id += 1;
        };
        let fallback_note = match (warnings.is_empty(), model, effort) {
            (true, _, _) => None,
            (false, None, Some(_)) => Some("model_omitted"),
            (false, Some(_), None) => Some("effort_omitted"),
            _ => Some("session_defaults"),
        };
        let tag = Self::format_applied_override_tag(model, effort, &reply, fallback_note);
        let turn_id = non_empty(&reply["turn"]["id"]);
        let status = reply["turn"]["status"].as_str().unwrap_or("");
        let (kind, evidence) = if turn_id.is_some() && matches!(status, "inProgress" | "completed") {
            (
                AdapterOutcomeKind::VerifiedStarted,
                format!("{warnings}codex_ws turn/start returned status={status}{tag}"),
            )
        } else {
            (
                AdapterOutcomeKind::TransportAccepted,
                format!(
                    "{warnings}codex_ws turn/start accepted without inProgress witness (status={status}){tag}"
                ),
            )
        };
        Ok(AdapterDeliverOutcome { kind, turn_id, evidence })
    }
}
