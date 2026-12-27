use anyhow::{bail, Context, Result};
use courier_core::adapter::agy_sidecar::{execute_agy_sidecar_shim, AgySidecarShimConfig};
use courier_core::adapter::claude_socket::{
    execute_claude_socket_shim, ClaudeSocketShimConfig, SecretToken, ENV_CLAUDE_SOCKET, ENV_CLAUDE_TOKEN,
};
use courier_core::adapter::grok_agents_window::{AgentsWindowPath, SendOptions};
use courier_core::adapter::local_bridge::BridgeBackend;
use courier_core::adapter::ndjson_exec::NdjsonWireRequest;
use courier_core::{
    current_epoch_ms, effective_held_control_timeout, register_target_in_config, send_control_request_detailed,
    try_send_control_request, AdapterConfig, CodexSandboxMode, ControlRequest, ControlResponse,
    ControlSocketOutcome, CourierConfig, CourierLedger, GrokAdapterMode, RegisterTargetRequest,
};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use crate::cli::{ClaudeArgs, RegisterAdapterKind, RegisterArgs, ShimOrBridgeBackend, SidecarArgs};
use crate::{MAX_GROK_SEND_TEXT_BYTES, MAX_SHIM_STDIN_LINE_BYTES};

fn grok_send_exit_code(
    kind: Option<courier_core::AdapterOutcomeKind>,
    already_delivered: bool,
) -> (&'static str, i32) {
    use courier_core::AdapterOutcomeKind as K;
    if already_delivered {
        return ("already_present", 8);
    }
    match kind {
        None => ("dry_run_ok", 0),
        Some(K::VerifiedStarted) => ("sent", 0),
        Some(K::SessionBusy) => ("busy", 3),
        Some(K::SessionWaitingOnUser) => ("draft_present", 4),
        Some(K::SessionNotLoaded) => ("not_loaded", 5),
        Some(K::DeliveryUncertain) => ("uncertain", 7),
        Some(_) => ("proven_not_sent", 6),
    }
}

pub(crate) async fn cmd_grok_send(
    thread: String,
    title: String,
    text_file: Option<PathBuf>,
    opts: SendOptions,
    cua_driver_bin: Option<PathBuf>,
) -> Result<i32> {
    let mut raw = Vec::new();
    match text_file {
        Some(ref p) => {
            std::fs::File::open(p)
                .with_context(|| format!("cannot open --text-file {}", p.display()))?
                .take(MAX_GROK_SEND_TEXT_BYTES + 1)
                .read_to_end(&mut raw)?;
        }
        None => {
            std::io::stdin().take(MAX_GROK_SEND_TEXT_BYTES + 1).read_to_end(&mut raw)?;
        }
    }
    if raw.len() as u64 > MAX_GROK_SEND_TEXT_BYTES {
        bail!("message text exceeds {MAX_GROK_SEND_TEXT_BYTES} bytes");
    }
    let text = String::from_utf8(raw).context("message text is not UTF-8")?;
    let text = text.trim_end_matches(['\r', '\n']).to_string();
    let path = AgentsWindowPath::new(title, cua_driver_bin, Vec::new())?;
    let batch_id = format!("grok-send-{}", current_epoch_ms());
    let out = path.send(&thread, &batch_id, &text, opts).await;
    let (outcome, code) = grok_send_exit_code(out.kind, out.already_delivered);
    println!(
        "{}",
        serde_json::json!({
            "outcome": outcome, "exit_code": code, "dry_run": opts.dry_run, "thread": thread, "evidence": out.evidence,
            "marker": out.marker,
        })
    );
    Ok(code)
}

pub(crate) fn resolve_backend(
    kind: ShimOrBridgeBackend,
    popped_env_token: Option<SecretToken>,
) -> Result<BridgeBackend> {
    match kind {
        ShimOrBridgeBackend::ClaudeSocket(ClaudeArgs {
            socket_path,
            token_fd,
            transcript_dir,
            confirm_wait_ms,
            skip_ancestor_check,
        }) => {
            let raw_sock = socket_path.or_else(|| std::env::var(ENV_CLAUDE_SOCKET).ok()).unwrap_or_default();
            let token = if let Some(fd) = token_fd {
                SecretToken::read_from_fd(fd)?
            } else {
                popped_env_token.unwrap_or_else(|| SecretToken::new(""))
            };
            if raw_sock.is_empty() || token.is_empty() {
                bail!(
                    "missing {} or {} (use env or --token-fd; CLI --token is forbidden)",
                    ENV_CLAUDE_SOCKET,
                    ENV_CLAUDE_TOKEN
                );
            }
            Ok(BridgeBackend::ClaudeSocket(ClaudeSocketShimConfig {
                socket_path: ClaudeSocketShimConfig::normalize_socket_path(&raw_sock),
                token,
                transcript_dir,
                confirm_wait_ms,
                require_ancestor_check: !skip_ancestor_check,
            }))
        }
        ShimOrBridgeBackend::AgySidecar(SidecarArgs {
            agentapi_bin,
            transcript_root,
            confirm_wait_ms,
            exec_timeout_ms,
        }) => Ok(BridgeBackend::AgySidecar(AgySidecarShimConfig {
            model_bindings: Default::default(),
            agentapi_bin,
            transcript_root,
            confirm_wait_ms,
            exec_timeout_ms,
        })),
    }
}

pub(crate) async fn cmd_status(cfg_path: &Path, as_json: bool) -> Result<()> {
    let cfg = CourierConfig::load_from_path(cfg_path)?;
    let sock = cfg.effective_socket_path();
    let (daemon_live, snapshots) = match try_send_control_request(&sock, &ControlRequest::Status).await? {
        Some(ControlResponse::Status { targets }) => (true, targets),
        Some(ControlResponse::Error { message }) => bail!("daemon status error: {message}"),
        _ => {
            let mut ledger = CourierLedger::open_existing(&cfg.state_dir)?;
            let now_ms = current_epoch_ms();
            for t in &cfg.targets {
                ledger.ensure_target_row(&t.id, now_ms)?;
            }
            let targets =
                ledger.all_target_snapshots(now_ms, cfg.rate_limit_window_secs, cfg.rate_limit_max_sends)?;
            (false, targets)
        }
    };
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "daemon_running": daemon_live, "targets": snapshots,
            }))?
        );
    } else {
        println!("daemon_running: {daemon_live}");
        if snapshots.is_empty() {
            println!("  (no targets configured)");
        }
        for s in &snapshots {
            let state_label = if s.halted {
                "HALTED"
            } else if s.rate_limited {
                "RATE_LIMITED"
            } else {
                "ACTIVE"
            };
            println!(
                "  - {} [{}] uncertain={} rate={}/{} queued={} pending_confirm={} skipped_private={} skipped_ack={} scan={}",
                s.mailbox_id,
                state_label,
                s.consecutive_uncertain,
                s.rate_used_in_window,
                s.rate_max_in_window,
                s.queued_batches,
                s.pending_confirm_batches,
                s.skipped_private_total,
                s.skipped_ack_total,
                s.last_scan_status
            );
        }
    }
    Ok(())
}

pub(crate) async fn cmd_unhalt(cfg_path: &Path, target: &str, dry_run: bool, as_json: bool) -> Result<()> {
    let cfg = CourierConfig::load_from_path(cfg_path)?;
    let sock = cfg.effective_socket_path();
    let outcome =
        match try_send_control_request(&sock, &ControlRequest::Unhalt { target: target.to_string(), dry_run })
            .await?
        {
            Some(ControlResponse::Unhalt { outcome }) => outcome,
            Some(ControlResponse::Error { message }) => bail!("daemon unhalt error: {message}"),
            _ => {
                let mut ledger = CourierLedger::open_existing(&cfg.state_dir)?;
                ledger.manual_unhalt(target, dry_run, current_epoch_ms())?
            }
        };
    if as_json {
        println!("{}", serde_json::to_string_pretty(&outcome)?);
    } else if outcome.dry_run {
        println!(
            "[dry-run] target '{}' was_halted={} previous_consecutive_uncertain={}",
            outcome.mailbox_id, outcome.was_halted, outcome.previous_consecutive_uncertain
        );
    } else {
        println!(
            "unhalted target '{}' (was_halted={}, reset consecutive_uncertain={} -> 0, backup={:?})",
            outcome.mailbox_id, outcome.was_halted, outcome.previous_consecutive_uncertain, outcome.backup_path
        );
    }
    Ok(())
}

pub(crate) async fn cmd_register(cfg_path: &Path, options: RegisterArgs) -> Result<()> {
    let RegisterArgs {
        id,
        inbox,
        session,
        adapter,
        ws_url,
        program,
        bridge_socket,
        grok_socket,
        writable_roots,
        args,
        workdir,
        state_dir,
        role,
        controller,
    } = options;
    let adapter = match adapter {
        RegisterAdapterKind::CodexWs => AdapterConfig::CodexWs {
            ws_url: ws_url.unwrap_or_else(|| "ws://127.0.0.1:18796".to_string()),
            timeout_ms: 8_000,
            writable_roots,
        },
        RegisterAdapterKind::CodexCli => AdapterConfig::CodexCli {
            binary: program.unwrap_or_else(|| "codex".to_string()),
            workdir,
            sandbox_mode: CodexSandboxMode::WorkspaceWrite,
            model: None,
            extra_args: args,
            timeout_ms: 60_000,
        },
        RegisterAdapterKind::ClaudeCli => AdapterConfig::ClaudeCli {
            binary: program.unwrap_or_else(|| "claude".to_string()),
            workdir,
            model: None,
            extra_args: args,
            timeout_ms: 60_000,
        },
        RegisterAdapterKind::AgyCli => AdapterConfig::AgyCli {
            binary: program.unwrap_or_else(|| "agy".to_string()),
            workdir,
            model: None,
            stream_json: false,
            extra_args: args,
            timeout_ms: 60_000,
        },
        RegisterAdapterKind::GrokCli => AdapterConfig::GrokCli {
            binary: program.unwrap_or_else(|| "grok".to_string()),
            workdir,
            model: None,
            mode: if ws_url.is_some() { GrokAdapterMode::AgentServeWs } else { GrokAdapterMode::HeadlessResume },
            ws_url,
            extra_args: args,
            timeout_ms: 60_000,
        },
        RegisterAdapterKind::GrokAgentHost => {
            AdapterConfig::GrokAgentHost { socket_path: grok_socket, timeout_ms: 30_000 }
        }
        RegisterAdapterKind::LocalBridge => {
            AdapterConfig::LocalBridge { socket_path: bridge_socket, timeout_ms: 25_000 }
        }
        RegisterAdapterKind::NdjsonExec => {
            let prog = program.context("--program is required for --adapter ndjson-exec")?;
            AdapterConfig::NdjsonExec { program: prog, args, env: BTreeMap::new(), timeout_ms: 30_000 }
        }
    };
    let cfg = register_target_in_config(
        cfg_path,
        RegisterTargetRequest { id: id.clone(), inbox, session, adapter, state_dir, role, controller },
    )?;
    let sock = cfg.effective_socket_path();
    let reloaded = match send_control_request_detailed(
        &sock,
        &ControlRequest::Reload,
        effective_held_control_timeout(),
    )
    .await
    {
        Ok(ControlSocketOutcome::Replied(ControlResponse::Reloaded { .. })) => true,
        Ok(_) => false,
        Err(err) => {
            eprintln!("warning: daemon reload check after register failed: {err:#}");
            false
        }
    };
    println!("registered target '{id}' in {} (live_daemon_reloaded={reloaded})", cfg_path.display());
    Ok(())
}

pub(crate) async fn cmd_shim(kind: ShimOrBridgeBackend, popped_env_token: Option<SecretToken>) -> Result<i32> {
    let stdin = std::io::stdin();
    let mut reader = BufReader::new(stdin.lock().take(MAX_SHIM_STDIN_LINE_BYTES));
    let mut first_line = String::new();
    loop {
        first_line.clear();
        let n = reader.read_line(&mut first_line).context("failed reading NDJSON request line from stdin")?;
        if n == 0 {
            bail!("empty NDJSON request on stdin");
        }
        if !first_line.trim().is_empty() {
            break;
        }
    }

    let wire: NdjsonWireRequest = serde_json::from_str(&first_line).context("invalid NDJSON wire request")?;
    let backend = match resolve_backend(kind, popped_env_token) {
        Ok(b) => b,
        Err(err) => {
            let err_json = serde_json::json!({
                "ok": false, "status": "proven_not_sent", "evidence": err.to_string(),
            });
            println!("{err_json}");
            return Ok(75);
        }
    };
    let (code, line) = match backend {
        BridgeBackend::ClaudeSocket(cfg) => execute_claude_socket_shim(&cfg, &wire).await?,
        BridgeBackend::AgySidecar(cfg) => execute_agy_sidecar_shim(&cfg, &wire).await?,
    };
    println!("{line}");
    Ok(code)
}
