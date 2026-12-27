//! Pluggable dual-track transport adapters covering 7 desktop and CLI agent surfaces
//! plus resident in-session Unix socket bridges (`local_bridge`) and external `NDJSON` shims.

pub mod agy_cli;
pub mod agy_sidecar;
pub mod claude_cli;
pub mod claude_socket;
pub mod codex_cli;
pub mod codex_ws;
pub mod grok_agent_host;
pub mod grok_agents_window;
pub mod grok_cli;
pub mod grok_desktop;
pub mod local_bridge;
pub mod ndjson_exec;

use crate::config::AdapterConfig;
use crate::fs_sec::validate_safe_model_slug;
use crate::{AdapterDeliverOutcome, AdapterOutcomeKind, CourierAdapter, StartedEvidence};
use anyhow::Result;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};

/// Proof that nothing reached the target, so the batch may be sent again.
fn not_sent(evidence: impl Into<String>) -> Result<AdapterDeliverOutcome> {
    let kind = AdapterOutcomeKind::ProvenNotSent;
    Ok(AdapterDeliverOutcome::without_turn(kind, evidence))
}

/// The payload may have arrived, so the batch is never sent again by itself.
fn uncertain(evidence: impl Into<String>) -> Result<AdapterDeliverOutcome> {
    let kind = AdapterOutcomeKind::DeliveryUncertain;
    Ok(AdapterDeliverOutcome::without_turn(kind, evidence))
}

fn unconfirmed(evidence: impl Into<String>) -> Result<StartedEvidence> {
    Ok(StartedEvidence::pending(evidence))
}

/// Strip caller-inherited environment variables that contaminate or abort downstream agent CLIs
/// (such as `CLAUDE_PLUGIN_ROOT` causing Grok CLI immediate `cancelled` exits, or parent messaging
/// sockets), while honoring explicit `preserve_env` allowlist entries.
pub fn apply_clean_agent_env(cmd: &mut Command, extra_unset: &[&str], preserve_env: &[String]) {
    let vars_to_strip: Vec<String> = std::env::vars()
        .map(|(k, _)| k)
        .filter(|k| {
            if preserve_env.iter().any(|allowed| allowed == k) {
                return false;
            }
            k == "CLAUDECODE"
                || k.starts_with("CLAUDE")
                || k.starts_with("ANTHROPIC_")
                || extra_unset.contains(&k.as_str())
        })
        .collect();
    for key in vars_to_strip {
        cmd.env_remove(key);
    }
    cmd.env("AGENT_COURIER_DISPATCH", "1");
}

/// Both engine initialization and hot reload must bind the same mailbox policy.
pub(crate) fn build_target_adapter(
    target: &crate::TargetConfig,
    config: &crate::CourierConfig,
) -> Result<Arc<dyn CourierAdapter>> {
    if let AdapterConfig::CodexWs { ws_url, timeout_ms, writable_roots } = &target.adapter {
        return Ok(Arc::new(
            codex_ws::CodexWsAdapter::new(ws_url.clone(), *timeout_ms)?
                .with_overrides(target.model.clone(), target.effort.clone())
                .with_writable_roots(writable_roots.clone()),
        ));
    }
    build_adapter_with_context(&target.id, &config.state_dir, &config.preserve_env, &target.adapter)
}

/// Construct a concrete `CourierAdapter` with full daemon context (`target_id`, `state_dir`, `preserve_env`).
pub fn build_adapter_with_context(
    target_id: &str,
    state_dir: &Path,
    preserve_env: &[String],
    cfg: &AdapterConfig,
) -> Result<Arc<dyn CourierAdapter>> {
    let cli = |binary: &String,
               workdir: &Option<PathBuf>,
               model: &Option<String>,
               extra_args: &Vec<String>,
               timeout_ms: &u64| {
        CliTool {
            binary: binary.clone(),
            workdir: workdir.clone(),
            model: model.clone(),
            extra_args: extra_args.clone(),
            preserve_env: preserve_env.to_vec(),
            timeout_ms: *timeout_ms,
        }
        .validated()
    };
    match cfg {
        AdapterConfig::CodexWs { ws_url, timeout_ms, writable_roots } => Ok(Arc::new(
            codex_ws::CodexWsAdapter::new(ws_url.clone(), *timeout_ms)?
                .with_writable_roots(writable_roots.clone()),
        )),
        AdapterConfig::CodexCli { binary, workdir, sandbox_mode, model, extra_args, timeout_ms } => {
            Ok(Arc::new(codex_cli::CodexCliAdapter::new(
                binary.clone(),
                workdir.clone(),
                *sandbox_mode,
                model.clone(),
                extra_args.clone(),
                preserve_env.to_vec(),
                *timeout_ms,
            )?))
        }
        AdapterConfig::ClaudeCli { binary, workdir, model, extra_args, timeout_ms } => {
            Ok(Arc::new(claude_cli::ClaudeCliAdapter {
                cli: cli(binary, workdir, model, extra_args, timeout_ms)?,
            }))
        }
        AdapterConfig::AgyCli { binary, workdir, model, stream_json, extra_args, timeout_ms } => {
            Ok(Arc::new(agy_cli::AgyCliAdapter {
                cli: cli(binary, workdir, model, extra_args, timeout_ms)?,
                stream_json: *stream_json,
            }))
        }
        AdapterConfig::GrokCli { binary, workdir, model, mode, ws_url, extra_args, timeout_ms } => {
            Ok(Arc::new(grok_cli::GrokCliAdapter::new(
                cli(binary, workdir, model, extra_args, timeout_ms)?,
                *mode,
                ws_url.clone(),
                state_dir.join("scratch"),
            )?))
        }
        AdapterConfig::GrokAgentHost { socket_path, timeout_ms } => Ok(Arc::new(
            grok_agent_host::GrokAgentHostAdapter::new(socket_path.clone(), preserve_env.to_vec(), *timeout_ms),
        )),
        AdapterConfig::GrokDesktop { binary, bridge_dir, timeout_ms, agents_window_title, cua_driver_bin } => {
            let window = agents_window_title.as_ref().map(|title| {
                grok_agents_window::AgentsWindowPath::new(
                    title.clone(),
                    cua_driver_bin.as_ref().map(PathBuf::from),
                    preserve_env.to_vec(),
                )
            });
            Ok(Arc::new(
                grok_desktop::GrokDesktopAdapter::new(
                    binary.clone(),
                    bridge_dir.clone(),
                    preserve_env.to_vec(),
                    *timeout_ms,
                )
                .with_agents_window(window.transpose()?),
            ))
        }
        AdapterConfig::LocalBridge { socket_path, timeout_ms } => {
            let resolved_sock =
                socket_path.clone().unwrap_or_else(|| state_dir.join("bridges").join(format!("{target_id}.sock")));
            Ok(Arc::new(local_bridge::LocalBridgeAdapter::new(resolved_sock, *timeout_ms)))
        }
        AdapterConfig::NdjsonExec { program, args, env, timeout_ms } => Ok(Arc::new(
            ndjson_exec::NdjsonExecAdapter::new(program.clone(), args.clone(), env.clone(), *timeout_ms),
        )),
    }
}

/// Convenience builder for standalone adapter tests without a daemon `state_dir`.
pub fn build_adapter(cfg: &AdapterConfig) -> Result<Arc<dyn CourierAdapter>> {
    build_adapter_with_context("standalone", &std::env::temp_dir(), &[], cfg)
}

/// What every adapter that starts an agent's own CLI is configured with. Each adapter still
/// owns its argument vector, input format and success witness.
#[derive(Debug, Clone)]
struct CliTool {
    binary: String,
    workdir: Option<PathBuf>,
    model: Option<String>,
    extra_args: Vec<String>,
    preserve_env: Vec<String>,
    timeout_ms: u64,
}

impl CliTool {
    fn validated(self) -> Result<Self> {
        if let Some(model) = self.model.as_ref().filter(|m| !m.is_empty()) {
            validate_safe_model_slug(model)?;
        }
        Ok(self)
    }

    /// The binary in its working directory with a clean environment and piped output.
    fn command(&self, extra_unset: &[&str]) -> Command {
        let mut cmd = Command::new(&self.binary);
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
        if let Some(dir) = &self.workdir {
            cmd.current_dir(dir);
        }
        apply_clean_agent_env(&mut cmd, extra_unset, &self.preserve_env);
        cmd
    }

    fn push_model_args(&self, argv: &mut Vec<String>, flag: &str) -> Result<()> {
        if let Some(name) = self.model.as_ref().filter(|m| !m.trim().is_empty()) {
            validate_safe_model_slug(name)?;
            argv.extend([flag.to_owned(), name.clone()]);
        }
        argv.extend_from_slice(&self.extra_args);
        Ok(())
    }

    /// Run to the end, telling refusal before the spawn from uncertainty after it.
    async fn run(
        &self,
        mut cmd: Command,
        argv: Result<Vec<String>>,
        input: Option<String>,
        vendor: &str,
        operation: &str,
    ) -> Result<Output, AdapterDeliverOutcome> {
        use AdapterOutcomeKind::{DeliveryUncertain, ProvenNotSent};
        let failed = |kind, why: String| AdapterDeliverOutcome::without_turn(kind, why);
        cmd.args(argv.map_err(|e| failed(ProvenNotSent, e.to_string()))?).stdin(match input {
            Some(_) => Stdio::piped(),
            None => Stdio::null(),
        });
        let mut child =
            cmd.spawn().map_err(|err| failed(ProvenNotSent, format!("{vendor} spawn error: {err}")))?;
        if let (Some(mut stdin), Some(frame)) = (child.stdin.take(), input) {
            let _ = stdin.write_all(frame.as_bytes()).await;
            let _ = stdin.shutdown().await;
        }
        let limit = Duration::from_millis(self.timeout_ms);
        let evidence = match tokio::time::timeout(limit, child.wait_with_output()).await {
            Ok(Ok(out)) if out.status.success() => return Ok(out),
            Ok(Ok(out)) => format!(
                "{vendor} {operation} failed (code={:?}): {}",
                out.status.code(),
                String::from_utf8_lossy(&out.stderr).trim()
            ),
            _ => format!("{vendor} {operation} timed out after {}ms", self.timeout_ms),
        };
        Err(failed(DeliveryUncertain, evidence))
    }
}

/// Feed `input` to a child and collect its exit code and at most `cap` bytes of each output
/// stream. `Ok(None)` means the time limit passed; dropping the child then kills it.
async fn run_piped(
    cmd: &mut Command,
    input: &[u8],
    cap: u64,
    limit: Duration,
) -> std::io::Result<Option<(Option<i32>, String, String)>> {
    let mut child =
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true).spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input).await;
        let _ = stdin.shutdown().await;
    }
    collect_output(child, cap, limit).await
}

async fn collect_output(
    mut child: Child,
    cap: u64,
    limit: Duration,
) -> std::io::Result<Option<(Option<i32>, String, String)>> {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let waited = tokio::time::timeout(limit, async {
        if let Some(pipe) = child.stdout.take() {
            let _ = pipe.take(cap).read_to_end(&mut out).await;
        }
        if let Some(pipe) = child.stderr.take() {
            let _ = pipe.take(cap).read_to_end(&mut err).await;
        }
        child.wait().await
    })
    .await;
    let Ok(status) = waited else { return Ok(None) };
    let text = |raw: &[u8]| String::from_utf8_lossy(raw).to_string();
    Ok(Some((status?.code(), text(&out), text(&err))))
}

/// Look every 50 ms, at least once, until `probe` finds something or `wait_ms` has passed.
async fn poll_until<T>(wait_ms: u64, probe: impl Fn() -> Option<T>) -> Option<T> {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(wait_ms);
    loop {
        let hit = probe();
        if hit.is_some() || tokio::time::Instant::now() >= deadline {
            return hit;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn strings<const N: usize>(words: [&str; N]) -> Vec<String> {
    words.map(str::to_owned).to_vec()
}

fn stream_outcome(
    run: Result<Output, AdapterDeliverOutcome>,
    events: &[&str],
    id: impl Fn(&serde_json::Value) -> Option<&serde_json::Value>,
    verified: &str,
    accepted: &str,
) -> AdapterDeliverOutcome {
    use serde_json::Value;
    let mut turn_id = None;
    let mut started = false;
    let out = match run {
        Ok(out) => out,
        Err(outcome) => return outcome,
    };
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        started |= event["type"].as_str().is_some_and(|name| events.contains(&name));
        if turn_id.is_none() {
            turn_id = id(&event).and_then(Value::as_str).map(str::to_owned);
        }
    }
    let (kind, evidence) = if started {
        (AdapterOutcomeKind::VerifiedStarted, verified)
    } else {
        (AdapterOutcomeKind::TransportAccepted, accepted)
    };
    AdapterDeliverOutcome { kind, turn_id, evidence: evidence.into() }
}
