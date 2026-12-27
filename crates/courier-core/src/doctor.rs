//! Diagnostic checks for `agent-courier doctor`.

use crate::adapter::grok_agent_host::default_grok_agent_host_socket;
use crate::config::{AdapterConfig, CourierConfig};
use crate::daemon::{try_send_control_request, ControlRequest, ControlResponse};
use crate::ledger::CourierLedger;
use crate::scanner::scan_inbox;
use crate::ScanOutcome;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorCheckItem {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorReport {
    pub overall_ok: bool,
    pub daemon_running: bool,
    pub daemon_pid: Option<u32>,
    pub checks: Vec<DoctorCheckItem>,
}

impl DoctorReport {
    fn note(&mut self, name: impl Into<String>, ok: bool, detail: String) {
        let name = name.into();
        self.checks.push(DoctorCheckItem { name, ok, detail });
    }
}

pub async fn run_doctor(config_path: &Path) -> Result<DoctorReport> {
    let mut report =
        DoctorReport { overall_ok: false, daemon_running: false, daemon_pid: None, checks: Vec::new() };
    let cfg = match CourierConfig::load_from_path(config_path) {
        Ok(cfg) => cfg,
        Err(err) => {
            report.note("config_validation", false, err.to_string());
            return Ok(report);
        }
    };
    let (targets, path) = (cfg.targets.len(), config_path.display());
    let loaded = format!("loaded {targets} target(s) from {path}");
    report.note("config_validation", true, loaded);
    let ledger = CourierLedger::open_existing(&cfg.state_dir);
    let detail = match &ledger {
        Ok(_) => format!("ledger ready at {}", cfg.ledger_db_path().display()),
        Err(err) => err.to_string(),
    };
    report.note("sqlite_wal_ledger", ledger.is_ok(), detail);
    drop(ledger);

    let sock = cfg.effective_socket_path();
    let ping = try_send_control_request(&sock, &ControlRequest::Ping).await;
    let detail = if let Ok(Some(ControlResponse::Pong { pid })) = ping {
        report.daemon_running = true;
        report.daemon_pid = Some(pid);
        format!("daemon active (pid={pid})")
    } else {
        format!("daemon not currently listening at {}", sock.display())
    };
    report.note("daemon_socket", true, detail);
    for target in &cfg.targets {
        let id = &target.id;
        let (ok, detail) = match scan_inbox(&target.inbox_dir, cfg.permission_policy) {
            ScanOutcome::Available { files, skipped_private_mode, .. } => {
                let eligible = files.len();
                let detail = format!(
                    "readable ({eligible} eligible file(s), {skipped_private_mode} private/hardlinked file(s) safely skipped)"
                );
                (true, detail)
            }
            ScanOutcome::Unavailable { reason, .. } => (false, reason),
        };
        report.note(format!("inbox:{id}"), ok, detail);
        let mut note_socket = |name: &str, what: &str, sock: PathBuf| {
            let (path, present) = (sock.display(), sock.exists());
            let detail = format!("{what} {path} (currently_online={present})");
            report.note(format!("{name}:{id}"), true, detail);
        };
        let bin = match &target.adapter {
            AdapterConfig::CodexWs { ws_url, .. } => {
                let detail = format!("codex_ws loopback endpoint configured ({ws_url})");
                report.note(format!("adapter:{id}"), true, detail);
                continue;
            }
            AdapterConfig::LocalBridge { socket_path, .. } => {
                let sock = socket_path.clone();
                let sock = sock.unwrap_or_else(|| cfg.bridge_socket_path(id));
                note_socket("local_bridge", "bridge socket", sock);
                continue;
            }
            AdapterConfig::GrokAgentHost { socket_path, .. } => {
                let sock = socket_path.clone();
                let sock = sock.unwrap_or_else(default_grok_agent_host_socket);
                note_socket("grok_agent_host", "grok agent-host socket", sock);
                continue;
            }
            AdapterConfig::CodexCli { binary, .. }
            | AdapterConfig::ClaudeCli { binary, .. }
            | AdapterConfig::AgyCli { binary, .. }
            | AdapterConfig::GrokCli { binary, .. }
            | AdapterConfig::GrokDesktop { binary, .. } => binary,
            AdapterConfig::NdjsonExec { program, .. } => program,
        };
        let found = resolve_executable_exists(bin);
        let detail = if found {
            format!("executable '{bin}' located")
        } else {
            format!("executable '{bin}' not found on PATH")
        };
        report.note(format!("adapter_bin:{id}"), found, detail);
    }
    report.overall_ok = report.checks.iter().all(|c| c.ok);
    Ok(report)
}

fn resolve_executable_exists(bin: &str) -> bool {
    let p = Path::new(bin);
    if p.components().count() > 1 {
        return p.is_file();
    }
    std::env::var_os("PATH").is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(bin).is_file()))
}
