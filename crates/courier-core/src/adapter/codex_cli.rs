//! Native OpenAI Codex CLI headless resume adapter (`codex exec resume -- <id> -`).
//! Hard constraints:
//! - NEVER passes `-s`, `-s*`, or `--sandbox` flags on `exec resume`; uses typed `CodexSandboxMode`.
//! - Separates positional `<session_id>` and `-` with `--` and validates `session_id` & `model`.

use super::{unconfirmed, CliTool};
use crate::config::CodexSandboxMode;
use crate::fs_sec::validate_safe_session_id;
use crate::{AdapterDeliverOutcome, CheckStartedRequest, CourierAdapter, DeliverRequest, StartedEvidence};
use anyhow::{bail, Result};
use async_trait::async_trait;
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct CodexCliAdapter {
    cli: CliTool,
    sandbox_mode: CodexSandboxMode,
}

fn sets_sandbox(arg: &str) -> bool {
    arg.starts_with("-s") || arg == "--sandbox" || arg.starts_with("--sandbox=")
}

impl CodexCliAdapter {
    pub fn new(
        binary: String,
        workdir: Option<PathBuf>,
        sandbox_mode: CodexSandboxMode,
        model: Option<String>,
        extra_args: Vec<String>,
        preserve_env: Vec<String>,
        timeout_ms: u64,
    ) -> Result<Self> {
        let cli = CliTool { binary, workdir, model, extra_args, preserve_env, timeout_ms }.validated()?;
        if cli.extra_args.iter().any(|arg| sets_sandbox(arg)) {
            bail!("codex_cli forbids '-s'/'-s*'/'--sandbox' on exec resume; configure sandbox_mode enum instead");
        }
        Ok(Self { cli, sandbox_mode })
    }

    /// Build the exact `codex exec resume` argument vector with `--` positional separator.
    fn build_argv(&self, session_id: &str) -> Result<Vec<String>> {
        validate_safe_session_id(session_id)?;
        let mut argv = super::strings([
            "exec",
            "resume",
            "--json",
            "--skip-git-repo-check",
            "-c",
            "approval_policy=\"never\"",
            "-c",
            &format!("sandbox_mode=\"{}\"", self.sandbox_mode.as_toml_value()),
        ]);
        self.cli.push_model_args(&mut argv, "-m")?;
        debug_assert!(
            !argv.iter().any(|arg| sets_sandbox(arg)),
            "codex exec resume options must never contain -s/--sandbox"
        );
        argv.extend(super::strings(["--", session_id, "-"]));
        Ok(argv)
    }
}

#[async_trait]
impl CourierAdapter for CodexCliAdapter {
    fn adapter_kind(&self) -> &'static str {
        "codex_cli"
    }

    async fn deliver(&self, req: &DeliverRequest) -> Result<AdapterDeliverOutcome> {
        let argv = self.build_argv(&req.target_session);
        let input = Some(format!("{}\n", req.pointer_text));
        let cmd = self.cli.command(&[
            "OPENAI_API_KEY",
            "OPENAI_ORG_ID",
            "OPENAI_ORGANIZATION",
            "OPENAI_PROJECT",
            "OPENAI_API_BASE",
        ]);
        let run = self.cli.run(cmd, argv, input, "codex", "exec resume").await;
        Ok(super::stream_outcome(
            run,
            &["thread.started", "turn.started", "item.started", "item.completed", "turn.completed"],
            |ev| ev.get("turn_id").or_else(|| ev.get("thread_id")),
            "codex exec resume JSON stream confirmed turn execution",
            "codex exec resume exited 0 without JSON turn event",
        ))
    }

    async fn check_started(&self, _req: &CheckStartedRequest) -> Result<StartedEvidence> {
        unconfirmed("codex_cli single-turn adapter settles inline")
    }
}
