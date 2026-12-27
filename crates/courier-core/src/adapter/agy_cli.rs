//! Native Antigravity CLI headless resume adapter (`agy --conversation <id> -p` / `stream-json`).
//! Note: Desktop conversation UUIDs and CLI conversation UUIDs are separate namespaces;
//! running `agy --conversation` against a Desktop UUID clones rather than mutating the open window.

use super::{unconfirmed, CliTool};
use crate::fs_sec::validate_safe_session_id;
use crate::{
    AdapterDeliverOutcome, AdapterOutcomeKind, CheckStartedRequest, CourierAdapter, DeliverRequest,
    StartedEvidence,
};
use anyhow::Result;
use async_trait::async_trait;
use serde_json::{json, Value};

#[derive(Debug, Clone)]
pub struct AgyCliAdapter {
    pub(super) cli: CliTool,
    pub(super) stream_json: bool,
}

impl AgyCliAdapter {
    fn build_argv(&self, session_id: &str, pointer_text: &str) -> Result<Vec<String>> {
        validate_safe_session_id(session_id)?;
        let mut argv = super::strings(["--conversation", session_id]);
        if let Some(dir) = &self.cli.workdir {
            argv.extend(["--add-dir".to_string(), dir.to_string_lossy().to_string()]);
        }
        self.cli.push_model_args(&mut argv, "--model")?;
        if self.stream_json {
            argv.extend(super::strings(["--input-format", "stream-json"]));
        }
        let (format, prompt) = match self.stream_json {
            true => ("stream-json", ""),
            false => ("json", pointer_text),
        };
        argv.extend(super::strings(["--output-format", format, "-p", prompt]));
        Ok(argv)
    }
}

#[async_trait]
impl CourierAdapter for AgyCliAdapter {
    fn adapter_kind(&self) -> &'static str {
        "agy_cli"
    }

    async fn deliver(&self, req: &DeliverRequest) -> Result<AdapterDeliverOutcome> {
        let argv = self.build_argv(&req.target_session, &req.pointer_text);
        let input = self.stream_json.then(|| format!("{}\n", json!({ "prompt": req.pointer_text })));
        let mut cmd = self.cli.command(&["GEMINI_API_KEY", "GOOGLE_API_KEY", "GOOGLE_AI_API_KEY"]);
        cmd.env("NO_BROWSER", "1");
        let run = self.cli.run(cmd, argv, input, "agy", "--conversation");
        let out = match run.await {
            Ok(out) => out,
            Err(outcome) => return Ok(outcome),
        };
        let stdout = String::from_utf8_lossy(&out.stdout);
        let verified = serde_json::from_str::<Value>(stdout.trim()).is_ok_and(|doc| doc["status"] == "SUCCESS")
            || stdout
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .any(|ev| ev["event"] == "result" || ev["result"]["status"] == "SUCCESS");
        if !verified {
            return Ok(AdapterDeliverOutcome::without_turn(
                AdapterOutcomeKind::TransportAccepted,
                "agy exited 0 without SUCCESS JSON witness",
            ));
        }
        Ok(AdapterDeliverOutcome {
            kind: AdapterOutcomeKind::VerifiedStarted,
            turn_id: Some(req.target_session.clone()),
            evidence: "agy JSON output confirmed SUCCESS".into(),
        })
    }

    async fn check_started(&self, _req: &CheckStartedRequest) -> Result<StartedEvidence> {
        unconfirmed("agy_cli single-turn adapter settles inline")
    }
}
