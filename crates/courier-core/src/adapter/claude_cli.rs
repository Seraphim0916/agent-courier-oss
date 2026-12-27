//! Native Claude Code CLI headless resume adapter (`claude --resume <id> -p -- <text>`).
//! Intended strictly for dormant sessions not currently open in a Desktop or interactive TUI window.

use super::{unconfirmed, CliTool};
use crate::fs_sec::validate_safe_session_id;
use crate::{AdapterDeliverOutcome, CheckStartedRequest, CourierAdapter, DeliverRequest, StartedEvidence};
use anyhow::Result;
use async_trait::async_trait;

#[derive(Debug, Clone)]
pub struct ClaudeCliAdapter {
    pub(super) cli: CliTool,
}

impl ClaudeCliAdapter {
    fn build_argv(&self, session_id: &str, pointer_text: &str) -> Result<Vec<String>> {
        validate_safe_session_id(session_id)?;
        let mut argv = super::strings([
            "--disable-slash-commands",
            "--verbose",
            "--output-format",
            "stream-json",
            "--resume",
            session_id,
        ]);
        self.cli.push_model_args(&mut argv, "--model")?;
        argv.extend(super::strings(["-p", "--", pointer_text]));
        Ok(argv)
    }
}

#[async_trait]
impl CourierAdapter for ClaudeCliAdapter {
    fn adapter_kind(&self) -> &'static str {
        "claude_cli"
    }

    async fn deliver(&self, req: &DeliverRequest) -> Result<AdapterDeliverOutcome> {
        let argv = self.build_argv(&req.target_session, &req.pointer_text);
        let cmd = self.cli.command(&[]);
        let run = self.cli.run(cmd, argv, None, "claude", "--resume").await;
        Ok(super::stream_outcome(
            run,
            &["system", "assistant", "result", "user"],
            |ev| ev.get("session_id"),
            "claude stream-json confirmed resumed turn",
            "claude exited 0 without stream-json event",
        ))
    }

    async fn check_started(&self, _req: &CheckStartedRequest) -> Result<StartedEvidence> {
        unconfirmed("claude_cli single-turn adapter settles inline")
    }
}
