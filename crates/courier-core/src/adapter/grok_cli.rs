//! Native xAI Grok Build CLI adapter (`grok-cli`), supporting:
//! 1. `headless_resume`: `grok --resume <id> --prompt-file <secure_tmp>`
//! 2. `acp_stdio`: `grok agent stdio` speaking ACP JSON-RPC 2.0 (`initialize` -> `session/resume` -> `session/prompt`)
//! 3. `agent_serve_ws`: `grok agent serve` loopback WebSocket endpoint
//!
//! Automatically strips caller `CLAUDE*` (such as `CLAUDE_PLUGIN_ROOT`) and `ANTHROPIC_*` env vars
//! unless explicitly listed in `preserve_env`.

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use super::{not_sent, uncertain, unconfirmed, CliTool};
use crate::config::GrokAdapterMode;
use crate::fs_sec::{ensure_private_dir, short_id_prefix, validate_loopback_ws_url, validate_safe_session_id};
use crate::{
    AdapterDeliverOutcome, AdapterOutcomeKind, CheckStartedRequest, CourierAdapter, DeliverRequest,
    StartedEvidence,
};
use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::ChildStdin;
use tokio_tungstenite::{connect_async, tungstenite::Message};

const MAX_ACP_LINE_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone)]
pub struct GrokCliAdapter {
    cli: CliTool,
    mode: GrokAdapterMode,
    ws_url: Option<String>,
    scratch_dir: PathBuf,
}

fn started(turn_id: String, evidence: &str) -> Result<AdapterDeliverOutcome> {
    Ok(AdapterDeliverOutcome {
        kind: AdapterOutcomeKind::VerifiedStarted,
        turn_id: Some(turn_id),
        evidence: evidence.into(),
    })
}

impl GrokCliAdapter {
    pub(super) fn new(
        cli: CliTool,
        mode: GrokAdapterMode,
        ws_url: Option<String>,
        scratch_dir: PathBuf,
    ) -> Result<Self> {
        if mode == GrokAdapterMode::AgentServeWs {
            let url = ws_url.as_deref();
            validate_loopback_ws_url(url.context("grok_cli agent_serve_ws requires ws_url")?)?;
        }
        Ok(Self { cli, mode, ws_url, scratch_dir })
    }

    fn create_secure_prompt_tempfile(&self, req: &DeliverRequest) -> Result<tempfile::NamedTempFile> {
        ensure_private_dir(&self.scratch_dir)?;
        let prefix = format!("grok-prompt-{}-", short_id_prefix(&req.batch_id, 16));
        let mut tmp = tempfile::Builder::new()
            .prefix(&prefix)
            .suffix(".txt")
            .permissions(std::fs::Permissions::from_mode(0o600))
            .tempfile_in(&self.scratch_dir)?;
        tmp.write_all(req.pointer_text.as_bytes())?;
        tmp.flush()?;
        Ok(tmp)
    }

    async fn deliver_headless(&self, req: &DeliverRequest) -> Result<AdapterDeliverOutcome> {
        let prompt_tmp = self.create_secure_prompt_tempfile(req)?;
        let mut argv = super::strings([
            "--no-memory",
            "--no-subagents",
            "--no-plan",
            "--no-alt-screen",
            "--output-format",
            "json",
            "--verbatim",
            "--resume",
            &req.target_session,
            "--prompt-file",
            &prompt_tmp.path().to_string_lossy(),
        ]);
        if let Some(dir) = &self.cli.workdir {
            argv.extend(["--cwd".to_string(), dir.to_string_lossy().to_string()]);
        }
        self.cli.push_model_args(&mut argv, "--model")?;
        let mut cmd = self.cli.command(&["XAI_API_KEY"]);
        let child = match cmd.args(&argv).stdin(Stdio::null()).spawn() {
            Ok(child) => child,
            Err(err) => return not_sent(format!("grok spawn failed: {err}")),
        };
        let limit = Duration::from_millis(self.cli.timeout_ms);
        let waited = tokio::time::timeout(limit, child.wait_with_output()).await;
        drop(prompt_tmp);
        let Ok(Ok(out)) = waited else {
            return uncertain(format!("grok --resume timed out after {}ms", self.cli.timeout_ms));
        };
        let non_empty = !String::from_utf8_lossy(&out.stdout).trim().is_empty();
        if out.status.success() && non_empty {
            return started(
                req.target_session.clone(),
                "grok --resume --prompt-file completed with non-empty output",
            );
        }
        uncertain(format!(
            "grok --resume uncertain (code={:?}, non_empty={non_empty}): {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }

    async fn deliver_acp_stdio(&self, req: &DeliverRequest) -> Result<AdapterDeliverOutcome> {
        let flags = ["--no-memory", "--no-subagents", "--no-plan", "--verbatim"];
        let mut argv = super::strings(flags);
        argv.push("agent".to_string());
        self.cli.push_model_args(&mut argv, "--model")?;
        argv.push("stdio".to_string());
        let mut cmd = self.cli.command(&["XAI_API_KEY"]);
        let mut child = match cmd.args(&argv).stdin(Stdio::piped()).spawn() {
            Ok(child) => child,
            Err(err) => return not_sent(format!("grok agent stdio spawn failed: {err}")),
        };
        let mut stdin = child.stdin.take().context("missing grok ACP stdin")?;
        let stdout = child.stdout.take().context("missing grok ACP stdout")?;
        let mut reader = BufReader::new(stdout);
        let timeout = Duration::from_millis(self.cli.timeout_ms);
        let mut prompt_sent = false;
        let exchange: Result<AdapterDeliverOutcome> = tokio::time::timeout(timeout, async {
            let init_req = json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {
                    "protocolVersion": 1,
                    "clientInfo": { "name": "agent-courier", "version": "0.1.0" }
                }
            });
            send_acp_line(&mut stdin, &init_req).await?;
            wait_acp_response(&mut reader, 1).await?;
            let resume_req = json!({
                "jsonrpc": "2.0", "id": 2, "method": "session/resume",
                "params": { "sessionId": req.target_session }
            });
            send_acp_line(&mut stdin, &resume_req).await?;
            wait_acp_response(&mut reader, 2).await?;
            prompt_sent = true;
            let prompt_req = json!({
                "jsonrpc": "2.0", "id": 3, "method": "session/prompt",
                "params": {
                    "sessionId": req.target_session,
                    "prompt": [{ "type": "text", "text": req.pointer_text }]
                }
            });
            send_acp_line(&mut stdin, &prompt_req).await?;
            let resp = wait_acp_response(&mut reader, 3).await?;
            drop(stdin);
            let _ = child.wait().await;
            if resp.get("stopReason").and_then(Value::as_str) == Some("cancelled") {
                return uncertain("grok ACP returned stopReason=cancelled");
            }
            started(format!("grok-acp:{}", req.target_session), "grok ACP session/prompt acknowledged")
        })
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("grok ACP stdio timed out")));
        match exchange {
            Err(err) if prompt_sent => uncertain(format!("grok ACP failure: {err}")),
            Err(err) => not_sent(format!("grok ACP failure: {err}")),
            outcome => outcome,
        }
    }

    async fn deliver_serve_ws(&self, req: &DeliverRequest) -> Result<AdapterDeliverOutcome> {
        let Some(ws_url) = &self.ws_url else {
            return not_sent("grok agent_serve_ws missing ws_url");
        };
        if let Err(err) = validate_loopback_ws_url(ws_url) {
            return not_sent(err.to_string());
        }
        let timeout = Duration::from_millis(self.cli.timeout_ms);
        let Ok(Ok((mut ws, _))) = tokio::time::timeout(timeout, connect_async(ws_url)).await else {
            return not_sent("grok agent serve connect failed before send");
        };
        let payload = json!({
            "jsonrpc": "2.0", "id": 1, "method": "session/prompt",
            "params": {
                "sessionId": req.target_session,
                "prompt": [{ "type": "text", "text": req.pointer_text }]
            }
        });
        if let Err(err) = ws.send(Message::Text(payload.to_string().into())).await {
            return uncertain(format!("grok agent serve write failed after attempting send: {err}"));
        }
        if let Ok(Some(Ok(Message::Text(reply)))) = tokio::time::timeout(timeout, ws.next()).await {
            let _ = ws.close(None).await;
            if let Ok(val) = serde_json::from_str::<Value>(&reply) {
                if val.get("error").is_none() && val.get("id").and_then(Value::as_u64) == Some(1) {
                    return started(
                        format!("grok-ws:{}", req.target_session),
                        "grok agent serve WebSocket confirmed session/prompt",
                    );
                }
            }
        }
        uncertain("grok agent serve WebSocket reply unconfirmed")
    }
}

async fn send_acp_line(stdin: &mut ChildStdin, message: &Value) -> Result<()> {
    stdin.write_all(format!("{message}\n").as_bytes()).await?;
    stdin.flush().await?;
    Ok(())
}

async fn wait_acp_response(
    reader: &mut BufReader<tokio::process::ChildStdout>,
    expected_id: u64,
) -> Result<Value> {
    let mut line_buf = Vec::with_capacity(1024);
    loop {
        line_buf.clear();
        let n = reader.take(MAX_ACP_LINE_BYTES as u64).read_until(b'\n', &mut line_buf).await?;
        if n == 0 {
            bail!("ACP stream closed waiting for id {expected_id}");
        }
        // Blank lines and stray diagnostics are not JSON either.
        let Ok(msg) = serde_json::from_slice::<Value>(&line_buf) else {
            continue;
        };
        if msg.get("id").and_then(Value::as_u64) == Some(expected_id) {
            if let Some(err) = msg.get("error") {
                bail!("ACP JSON-RPC error on id {expected_id}: {err}");
            }
            return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
        }
    }
}

#[async_trait]
impl CourierAdapter for GrokCliAdapter {
    fn adapter_kind(&self) -> &'static str {
        "grok_cli"
    }

    async fn deliver(&self, req: &DeliverRequest) -> Result<AdapterDeliverOutcome> {
        if let Err(err) = validate_safe_session_id(&req.target_session) {
            return not_sent(err.to_string());
        }
        match self.mode {
            GrokAdapterMode::HeadlessResume => self.deliver_headless(req).await,
            GrokAdapterMode::AcpStdio => self.deliver_acp_stdio(req).await,
            GrokAdapterMode::AgentServeWs => self.deliver_serve_ws(req).await,
        }
    }

    async fn check_started(&self, _req: &CheckStartedRequest) -> Result<StartedEvidence> {
        unconfirmed("grok_cli settles inline")
    }
}
