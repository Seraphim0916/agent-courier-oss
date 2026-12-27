//! `agent-courier` CLI entry point (`daemon`, `bridge`, `status`, `unhalt`, `register`, `doctor`, `check-config`, `shim`, `grok-send`).
#![forbid(unsafe_code)]

mod cli;
mod commands;
mod worker_cli;

use anyhow::{anyhow, bail, Context, Result};
use clap::{CommandFactory, Parser};
use cli::{BridgeSubcommand, Cli, Commands, ShimOrBridgeBackend};
use commands::{cmd_grok_send, cmd_register, cmd_shim, cmd_status, cmd_unhalt, resolve_backend};
use courier_core::adapter::claude_socket::{SecretToken, ENV_CLAUDE_TOKEN};
use courier_core::adapter::grok_agents_window::SendOptions;
use courier_core::adapter::local_bridge::{run_resident_bridge_server_with_lifeline, BridgeBackend};
use courier_core::agy_opener::{
    default_opener_requests_dir, run_opener, EmbeddedOpenerSpec, OpenerConfig, RedactedToken,
};
use courier_core::{
    capture_baseline_with_snapshot, effective_held_control_timeout, fast_forward_seen, run_daemon, run_doctor,
    send_control_request_detailed, ControlRequest, ControlResponse, ControlSocketOutcome, CourierConfig,
};
use std::path::PathBuf;
use worker_cli::run_worker_cli;

pub(crate) const MAX_SHIM_STDIN_LINE_BYTES: u64 = 1024 * 1024;
pub(crate) const MAX_GROK_SEND_TEXT_BYTES: u64 = 64 * 1024;

pub(crate) fn default_config_path() -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    home.join(".config").join("agent-courier").join("config.toml")
}

fn main() {
    // Pop any sensitive Claude token BEFORE initializing the multi-threaded Tokio runtime!
    let popped_env_token = SecretToken::pop_from_env(ENV_CLAUDE_TOKEN);
    let rt =
        tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("failed building Tokio runtime");
    if let Err(err) = rt.block_on(real_main(popped_env_token)) {
        eprintln!("agent-courier error: {err:#}");
        std::process::exit(1);
    }
}

async fn real_main(popped_env_token: Option<SecretToken>) -> Result<()> {
    let cli = Cli::parse();
    let explicit_cfg = cli.config.clone();
    let cfg_path = cli.config.unwrap_or_else(default_config_path);
    match cli.command {
        Commands::Daemon { once } => {
            run_daemon(&cfg_path, once).await?;
        }
        Commands::Baseline { target, snapshot, live } => {
            if live {
                let cfg = CourierConfig::load_unvalidated_from_path(&cfg_path)?;
                let sock = cfg.effective_socket_path();
                let resp = match send_control_request_detailed(
                    &sock,
                    &ControlRequest::Adopt { target: target.clone() },
                    effective_held_control_timeout(),
                )
                .await?
                {
                    ControlSocketOutcome::NotListening => {
                        bail!("no running agent-courier daemon listening at {}", sock.display());
                    }
                    ControlSocketOutcome::Replied(resp) => resp,
                };
                println!("{}", serde_json::to_string(&resp)?);
                if let ControlResponse::Error { message } = resp {
                    bail!("daemon adopt error: {message}");
                }
            } else {
                let versions = capture_baseline_with_snapshot(&cfg_path, &target, snapshot.as_deref())?;
                println!("baseline pinned for {target}: {versions} version(s), 0 sends");
            }
        }
        Commands::FastForwardSeen { mailbox, dry_run } => {
            let outcome = fast_forward_seen(&cfg_path, mailbox.as_deref(), dry_run)?;
            let prefix = if outcome.dry_run { "[dry-run] " } else { "" };
            for t in &outcome.targets {
                println!(
                    "{prefix}fast-forward-seen {}: scanned={} marked={} already_seen={}",
                    t.mailbox_id, t.total_scanned, t.marked, t.already_seen
                );
            }
        }
        Commands::Bridge { target, state_dir, bridge_socket, exit_on_stdin_eof, kind } => {
            let (kind, sidecar_opener) = match kind {
                BridgeSubcommand::AgyOpener {
                    requests,
                    projects_dir,
                    courier_config,
                    courier_bin,
                    transcript_root,
                    conversations_dir,
                    agentapi_bin,
                } => {
                    if target.is_some() || state_dir.is_some() || bridge_socket.is_some() {
                        Cli::command().error(
                                clap::error::ErrorKind::ArgumentConflict,
                                "--target, --state-dir, and --bridge-socket cannot be used with 'bridge agy-opener'",
                            ).exit();
                    }
                    let token = RedactedToken::from_env()?;
                    let ls_address = std::env::var("ANTIGRAVITY_LS_ADDRESS")
                        .map_err(|_| anyhow!("missing ANTIGRAVITY_LS_ADDRESS in environment"))?;
                    let home =
                        std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/tmp"));
                    let opener_cfg = OpenerConfig {
                        requests_dir: requests.unwrap_or_else(|| default_opener_requests_dir(&home)),
                        projects_dir: projects_dir
                            .unwrap_or_else(|| home.join(".gemini").join("config").join("projects")),
                        courier_config: courier_config.or(explicit_cfg).unwrap_or_else(default_config_path),
                        courier_bin,
                        transcript_root: transcript_root
                            .unwrap_or_else(|| home.join(".gemini").join("antigravity").join("brain")),
                        conversations_dir: conversations_dir
                            .unwrap_or_else(|| home.join(".gemini").join("antigravity").join("conversations")),
                        agentapi_bin,
                        ls_address,
                        csrf_token: token.clone(),
                        host_target_id: None,
                        host_bridge_socket: None,
                    };
                    if let Err(err) = run_opener(opener_cfg).await {
                        bail!("{}", token.redact(&format!("{err:#}")));
                    }
                    return Ok(());
                }
                BridgeSubcommand::ClaudeSocket(args) => (ShimOrBridgeBackend::ClaudeSocket(args), None),
                BridgeSubcommand::AgySidecar { sidecar, opener_requests } => {
                    let extra = opener_requests
                        .map(|dir| (dir, sidecar.transcript_root.clone(), sidecar.agentapi_bin.clone()));
                    (ShimOrBridgeBackend::AgySidecar(sidecar), extra)
                }
            };
            let Some(target) = target else {
                Cli::command()
                    .error(
                        clap::error::ErrorKind::MissingRequiredArgument,
                        "the following required arguments were not provided:\n  --target <TARGET>",
                    )
                    .exit();
            };
            if let Some(ref custom_sock) = bridge_socket {
                if !custom_sock.is_absolute() {
                    bail!("--bridge-socket must be an absolute path: {}", custom_sock.display());
                }
            }
            // User-mode policy can only come from the resident bridge's own trusted config.
            // Parse without full validate() so one blocked local_bridge target does not abort
            // shared-socket startup for unaffected sibling seats (L1).
            let bridge_config = if cfg_path.try_exists()? {
                Some(CourierConfig::load_unvalidated_from_path(&cfg_path)?)
            } else {
                None
            };
            let resolved_state = if let Some(s) = state_dir {
                s
            } else if let Some(config) = &bridge_config {
                config.state_dir.clone()
            } else {
                let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/tmp"));
                home.join(".local").join("state").join("agent-courier")
            };
            let mut backend = resolve_backend(kind, popped_env_token)?;
            let effective_sock = bridge_socket
                .clone()
                .unwrap_or_else(|| resolved_state.join("bridges").join(format!("{target}.sock")));
            match (&mut backend, bridge_config) {
                (BridgeBackend::AgySidecar(shim), Some(config)) => {
                    let norm_cfg_state = courier_core::config::resolve_with_canonical_ancestor(&config.state_dir);
                    let norm_resolved = courier_core::config::resolve_with_canonical_ancestor(&resolved_state);
                    if norm_cfg_state != norm_resolved {
                        if courier_core::adapter::agy_sidecar::SidecarModelBindings::any_local_bridge_override(
                            &config,
                        ) {
                            bail!("sidecar model binding requires a matching state directory");
                        }
                    } else {
                        shim.model_bindings =
                            courier_core::adapter::agy_sidecar::SidecarModelBindings::from_config_for_socket(
                                &config,
                                &effective_sock,
                            );
                    }
                }
                (BridgeBackend::ClaudeSocket(_), Some(config)) => {
                    let norm_eff_sock = courier_core::config::resolve_with_canonical_ancestor(&effective_sock);
                    if config.targets.iter().any(|t| {
                        (t.id == target
                            || courier_core::config::effective_local_bridge_socket(&config.state_dir, t)
                                .as_deref()
                                == Some(norm_eff_sock.as_path()))
                            && (t.model.is_some() || t.effort.is_some())
                    }) {
                        bail!("claude-socket bridge does not support per-target model or effort overrides");
                    }
                }
                _ => {}
            }
            let embedded_opener = sidecar_opener.map(|(req_dir, tr_opt, api_bin)| {
                let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/tmp"));
                let env_path = |key: &str| std::env::var_os(key).filter(|v| !v.is_empty()).map(PathBuf::from);
                EmbeddedOpenerSpec {
                    requests_dir: req_dir,
                    projects_dir: env_path("PROJECT_AGY_OPENER_PROJECTS_DIR")
                        .unwrap_or_else(|| home.join(".gemini").join("config").join("projects")),
                    courier_config: cfg_path.clone(),
                    courier_bin: env_path("PROJECT_AGY_OPENER_COURIER_BIN"),
                    transcript_root: tr_opt
                        .or_else(|| env_path("PROJECT_AGY_OPENER_TRANSCRIPT_ROOT"))
                        .unwrap_or_else(|| home.join(".gemini").join("antigravity").join("brain")),
                    conversations_dir: env_path("PROJECT_AGY_OPENER_CONVERSATIONS_DIR")
                        .unwrap_or_else(|| home.join(".gemini").join("antigravity").join("conversations")),
                    agentapi_bin: api_bin,
                    host_target_id: target.clone(),
                    host_bridge_socket: effective_sock.clone(),
                }
            });
            run_resident_bridge_server_with_lifeline(
                &target,
                &resolved_state,
                bridge_socket,
                backend,
                embedded_opener,
                exit_on_stdin_eof,
            )
            .await?;
        }
        Commands::Status { json } => {
            cmd_status(&cfg_path, json).await?;
        }
        Commands::PruneRetired { target, apply, .. } => {
            let outcome = courier_core::ledger::prune_retired(&cfg_path, &target, apply)?;
            println!("{}", serde_json::to_string(&outcome)?);
        }
        Commands::Unhalt { target, dry_run, json } => {
            cmd_unhalt(&cfg_path, &target, dry_run, json).await?;
        }
        Commands::Register(args) => cmd_register(&cfg_path, args).await?,
        Commands::Doctor { json } => {
            let report = run_doctor(&cfg_path).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "overall_ok={} daemon_running={} pid={:?}",
                    report.overall_ok, report.daemon_running, report.daemon_pid
                );
                for item in &report.checks {
                    let mark = if item.ok { "PASS" } else { "FAIL" };
                    println!("  [{mark}] {}: {}", item.name, item.detail);
                }
            }
            if !report.overall_ok {
                bail!("one or more doctor checks failed");
            }
        }
        Commands::CheckConfig { json } => {
            let cfg = CourierConfig::load_from_path(&cfg_path)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "valid": true, "config_path": cfg_path, "state_dir": cfg.state_dir, "targets": cfg.targets.len(),
                        "permission_policy": cfg.permission_policy,
                    }))?
                );
            } else {
                println!(
                    "OK: configuration '{}' is valid ({} target(s), policy={:?})",
                    cfg_path.display(),
                    cfg.targets.len(),
                    cfg.permission_policy
                );
            }
        }
        Commands::Shim { kind } => {
            let code = cmd_shim(kind, popped_env_token).await?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        Commands::GrokSend { thread, title, text_file, dry_run, allow_duplicate, cua_driver_bin } => {
            let opts = SendOptions { dry_run, allow_duplicate };
            let code = cmd_grok_send(thread, title, text_file, opts, cua_driver_bin).await?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        Commands::Worker(worker_cli) => {
            let code = tokio::task::spawn_blocking(move || run_worker_cli(worker_cli, explicit_cfg))
                .await
                .context("worker task panicked")?;
            if code != 0 {
                std::process::exit(code);
            }
        }
    }

    Ok(())
}
