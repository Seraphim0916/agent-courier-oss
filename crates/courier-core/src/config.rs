//! TOML configuration model and static invariant validation for `agent-courier`.

use crate::fs_sec::{atomic_write_file_only, ExclusiveFileLock};
use crate::{PermissionPolicy, PureAckRules};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

macro_rules! defaults {
    ($($name:ident: $ty:ty = $value:expr;)+) => {
        $(fn $name() -> $ty { $value })+
    };
}
defaults! {
    default_poll_interval_ms: u64 = 60_000;
    default_debounce_ms: u64 = 800;
    default_revision_hold_secs: u64 = 600;
    default_rate_limit_window_secs: u64 = 3_600;
    default_rate_limit_max_sends: usize = 20;
    default_circuit_breaker_threshold: u32 = 3;
    default_initial_baseline_max_age_secs: u64 = 86_400;
    default_max_listed_files: usize = 15;
    default_confirm_grace_secs: u64 = 600;
    default_min_send_interval_ms: u64 = 3_000;
    default_grok_desktop_bin: String = crate::adapter::grok_desktop::DEFAULT_GROK_DESKTOP_CLI.to_string();
    default_adapter_timeout_ms: u64 = 30_000;
    default_ws_timeout_ms: u64 = 8_000;
    default_bridge_timeout_ms: u64 = 25_000;
    default_claude_bin: String = "claude".to_string();
    default_codex_bin: String = "codex".to_string();
    default_agy_bin: String = "agy".to_string();
    default_grok_bin: String = "grok".to_string();
}

/// Strongly typed allowlist for Codex `sandbox_mode` overrides, preventing `-c` TOML injection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum CodexSandboxMode {
    ReadOnly,
    #[default]
    WorkspaceWrite,
    DangerFullAccess,
}

impl CodexSandboxMode {
    pub fn as_toml_value(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::WorkspaceWrite => "workspace-write",
            Self::DangerFullAccess => "danger-full-access",
        }
    }
}

/// Execution mode for the Grok CLI adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum GrokAdapterMode {
    /// `grok --resume <id> --prompt-file <path> --output-format json`
    #[default]
    HeadlessResume,
    /// `grok agent stdio` speaking ACP JSON-RPC 2.0 (`initialize` -> `session/resume` -> `session/prompt`)
    AcpStdio,
    /// `grok agent serve` loopback WebSocket endpoint
    AgentServeWs,
}

/// Pluggable adapter configuration covering all 7 supported desktop/CLI surfaces plus local bridges and NDJSON shims.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AdapterConfig {
    /// OpenAI Codex shared `app-server` WebSocket (`thread/read` + `thread/resume` + `turn/start`).
    /// Covers both Codex Desktop and Codex CLI daemon mode.
    CodexWs {
        ws_url: String,
        #[serde(default = "default_ws_timeout_ms")]
        timeout_ms: u64,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        writable_roots: Vec<PathBuf>,
    },
    /// OpenAI Codex CLI headless single-turn resume (`codex exec resume -- <id> -`).
    /// Enforces the hard rule: NEVER pass `-s` / `-s*` / `--sandbox` flags on `exec resume`.
    CodexCli {
        #[serde(default = "default_codex_bin")]
        binary: String,
        #[serde(default)]
        workdir: Option<PathBuf>,
        #[serde(default)]
        sandbox_mode: CodexSandboxMode,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        extra_args: Vec<String>,
        #[serde(default = "default_adapter_timeout_ms")]
        timeout_ms: u64,
    },
    /// Claude Code CLI headless resume (`claude --resume <id> --output-format stream-json -p -- <text>`).
    /// Intended strictly for dormant sessions not currently open in a Desktop/TUI window.
    ClaudeCli {
        #[serde(default = "default_claude_bin")]
        binary: String,
        #[serde(default)]
        workdir: Option<PathBuf>,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        extra_args: Vec<String>,
        #[serde(default = "default_adapter_timeout_ms")]
        timeout_ms: u64,
    },
    /// Antigravity CLI headless resume (`agy --conversation <id> -p` / `stream-json`).
    AgyCli {
        #[serde(default = "default_agy_bin")]
        binary: String,
        #[serde(default)]
        workdir: Option<PathBuf>,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        stream_json: bool,
        #[serde(default)]
        extra_args: Vec<String>,
        #[serde(default = "default_adapter_timeout_ms")]
        timeout_ms: u64,
    },
    /// xAI Grok Build CLI (`--resume <id> --prompt-file` or `agent stdio` ACP or `agent serve` loopback WS).
    GrokCli {
        #[serde(default = "default_grok_bin")]
        binary: String,
        #[serde(default)]
        workdir: Option<PathBuf>,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        mode: GrokAdapterMode,
        #[serde(default)]
        ws_url: Option<String>,
        #[serde(default)]
        extra_args: Vec<String>,
        #[serde(default = "default_adapter_timeout_ms")]
        timeout_ms: u64,
    },
    /// Grok Build desktop sessions via `agent-host-daemon` HTTP/2 Connect Unix socket
    /// (`~/.grok/agent-host-daemon/daemon.sock`, `agent.v1.AgentHostService/ListSessions|SendMessage`).
    GrokAgentHost {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        socket_path: Option<PathBuf>,
        #[serde(default = "default_adapter_timeout_ms")]
        timeout_ms: u64,
    },
    /// Grok Build desktop app threads via the bundled `desktop ls|send` bridge CLI
    /// (`session_id` = desktop thread id; requires the app running with the bridge enabled).
    GrokDesktop {
        #[serde(default = "default_grok_desktop_bin")]
        binary: String,
        /// Bridge discovery directory; defaults to `$CURSOR_DESKTOP_BRIDGE_DIR` or `~/.cursor/desktop-bridge`.
        #[serde(default)]
        bridge_dir: Option<PathBuf>,
        #[serde(default = "default_adapter_timeout_ms")]
        timeout_ms: u64,
        /// Exact Beta Agents Window thread title (`Chat: <title>` heading). When set, a thread the
        /// bridge cannot reach is delivered through the window (deep link + accessibility).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agents_window_title: Option<String>,
        /// Absolute path of `cua-driver`; defaults to `$HOME/.local/bin/cua-driver`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cua_driver_bin: Option<String>,
    },
    /// Resident in-session Unix Domain Socket bridge (`<state_dir>/bridges/<target_id>.sock`),
    /// started inside a Claude Desktop/TUI descendant tree (`agent-courier bridge claude-socket`)
    /// or Antigravity sidecar (`agent-courier bridge agy-sidecar`) so a single `launchd`/`systemd`
    /// daemon can serve dozens of ancestor-bound desktop conversations cleanly.
    LocalBridge {
        #[serde(default)]
        socket_path: Option<PathBuf>,
        #[serde(default = "default_bridge_timeout_ms")]
        timeout_ms: u64,
    },
    /// External executable speaking single-line NDJSON (`deliver` and `check_started`).
    NdjsonExec {
        program: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
        #[serde(default = "default_adapter_timeout_ms")]
        timeout_ms: u64,
    },
}

/// Configuration for one watched mailbox target.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TargetConfig {
    pub id: String,
    pub inbox_dir: PathBuf,
    pub session_id: String,
    /// Recipient role code stamped onto every pointer line so a compacted session still knows
    /// who it is (e.g. `agent-a-w1`).
    #[serde(default)]
    pub role: Option<String>,
    /// Role code of the controller this recipient reports to (e.g. `agent-a`).
    #[serde(default)]
    pub controller: Option<String>,
    /// Optional per-mailbox dispatch policy, independent of CLI adapter options.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    pub adapter: AdapterConfig,
}

impl TargetConfig {
    /// The inbox as the ledger pins it, with links resolved.
    pub(crate) fn canonical_inbox(&self) -> Result<PathBuf> {
        self.inbox_dir.canonicalize().with_context(|| {
            format!("cannot resolve inbox directory for {}: {}", self.id, self.inbox_dir.display())
        })
    }
}

/// Operator-facing delivery alerts.
///
/// When `dir` is set, alert notices are written there as `0644` Markdown files so another
/// courier-watched inbox (typically the controller's) is woken by them. When unset, notices
/// stay private under `<state_dir>/alerts/`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AlertConfig {
    pub dir: Option<PathBuf>,
    /// Consecutive failed attempts (not proven delivered, excluding busy defers) before alerting.
    pub failure_threshold: u32,
    /// An unresolved event is re-announced after this many seconds; never more often.
    pub remind_after_secs: u64,
    /// Alert when the target has been continuously busy this long.
    pub busy_alert_after_secs: u64,
    /// Alert when the oldest undelivered or unconfirmed batch is older than this (catch-all that
    /// does not depend on any failure counter).
    pub stale_batch_alert_secs: u64,
    /// Write one resolved notice when an announced event clears.
    pub notify_resolved: bool,
}

impl Default for AlertConfig {
    fn default() -> Self {
        Self {
            dir: None,
            failure_threshold: 3,
            remind_after_secs: 3_600,
            busy_alert_after_secs: 1_800,
            stale_batch_alert_secs: 7_200,
            notify_resolved: true,
        }
    }
}

mod ids;
mod validate;
mod worker;

pub use ids::*;
pub use worker::*;

/// Top-level `agent-courier` daemon configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CourierConfig {
    pub state_dir: PathBuf,
    #[serde(default)]
    pub socket_path: Option<PathBuf>,
    #[serde(default = "default_poll_interval_ms")]
    pub poll_interval_ms: u64,
    #[serde(default = "default_debounce_ms")]
    pub debounce_ms: u64,
    #[serde(default = "default_revision_hold_secs")]
    pub revision_hold_secs: u64,
    #[serde(default = "default_rate_limit_window_secs")]
    pub rate_limit_window_secs: u64,
    #[serde(default = "default_rate_limit_max_sends")]
    pub rate_limit_max_sends: usize,
    #[serde(default = "default_circuit_breaker_threshold")]
    pub circuit_breaker_threshold: u32,
    #[serde(default = "default_initial_baseline_max_age_secs")]
    pub initial_baseline_max_age_secs: u64,
    /// Optional per-scan age cutoff in seconds. When `Some(max_age)`, newly discovered or
    /// revised files older than `max_age` seconds are recorded as `stale_suppressed` without
    /// notifying, even after `baseline_initialized == 1`.
    #[serde(default)]
    pub max_notify_age_secs: Option<u64>,
    #[serde(default = "default_max_listed_files")]
    pub max_listed_files: usize,
    /// Grace window in seconds to keep `TransportAccepted` batches pending start confirmation
    /// while a target session finishes a long tool turn, before marking `DeliveryUncertain`.
    #[serde(default = "default_confirm_grace_secs")]
    pub confirm_grace_secs: u64,
    /// Minimum spacing in milliseconds between two dispatches to the same target (default: 3000ms).
    #[serde(default = "default_min_send_interval_ms")]
    pub min_send_interval_ms: u64,
    /// Environment variable names explicitly preserved when scrubbing child CLI environments.
    #[serde(default)]
    pub preserve_env: Vec<String>,
    #[serde(default)]
    pub permission_policy: PermissionPolicy,
    #[serde(default)]
    pub pure_ack: PureAckRules,
    #[serde(default)]
    pub alerts: AlertConfig,
    #[serde(default)]
    pub targets: Vec<TargetConfig>,
}

impl CourierConfig {
    pub fn load_from_path(path: &Path) -> Result<Self> {
        let raw = worker::read_config_file(path)?;
        let cfg = Self::parse(&raw, path)?;
        load_worker_settings_from_str(&raw)?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Read and parse TOML without running full cross-target validation.
    /// Used by shared-socket resident bridges so a single target's blocked `local_bridge`
    /// model/effort entry does not crash startup for unaffected sibling seats.
    pub fn load_unvalidated_from_path(path: &Path) -> Result<Self> {
        Self::parse(&worker::read_config_file(path)?, path)
    }

    fn parse(raw: &str, path: &Path) -> Result<Self> {
        toml::from_str(raw).with_context(|| format!("failed to parse TOML config {}", path.display()))
    }

    /// Atomically write configuration file with `0600` private permissions (`O_NOFOLLOW`),
    /// preserving any existing `[worker]` table present in `path`.
    pub fn save_to_path(&self, path: &Path) -> Result<()> {
        self.validate()?;
        let mut encoded = toml::to_string_pretty(self).context("failed serializing TOML config")?;
        let existing = fs::read_to_string(path).unwrap_or_default();
        let mut existing: toml::Table = toml::from_str(&existing).unwrap_or_default();
        if let Some(worker) = existing.remove("worker") {
            let mut doc: toml::Table =
                toml::from_str(&encoded).context("failed parsing serialized TOML config")?;
            doc.insert("worker".to_string(), worker);
            encoded = toml::to_string_pretty(&doc).context("failed serializing merged TOML config")?;
        }
        atomic_write_file_only(path, encoded.as_bytes(), 0o600)
            .with_context(|| format!("failed writing config {}", path.display()))
    }

    pub fn target(&self, id: &str) -> Result<&TargetConfig> {
        self.targets.iter().find(|target| target.id == id).with_context(|| format!("unknown target '{id}'"))
    }

    pub fn effective_socket_path(&self) -> PathBuf {
        self.socket_path.clone().unwrap_or_else(|| self.state_dir.join("daemon.sock"))
    }

    pub fn bridge_socket_path(&self, target_id: &str) -> PathBuf {
        ids::default_bridge_socket(&self.state_dir, target_id)
    }

    pub fn ledger_db_path(&self) -> PathBuf {
        self.state_dir.join("ledger.db")
    }

    pub fn lock_file_path(&self) -> PathBuf {
        self.state_dir.join("daemon.lock")
    }

    pub fn alerts_dir(&self) -> PathBuf {
        self.state_dir.join("alerts")
    }

    /// Insert or replace a target definition and re-validate all invariants.
    pub fn upsert_target(&mut self, target: TargetConfig) -> Result<()> {
        if let Some(existing) = self.targets.iter_mut().find(|t| t.id == target.id) {
            *existing = target;
        } else {
            self.targets.push(target);
        }
        self.validate()
    }
}

/// Acquire the cross-process advisory write lock guarding read-modify-write mutations of `cfg_path`.
pub fn acquire_config_write_lock(cfg_path: &Path) -> Result<ExclusiveFileLock> {
    let parent = cfg_path.parent().unwrap_or_else(|| Path::new("."));
    let fname = cfg_path.file_name().and_then(|s| s.to_str()).unwrap_or("config.toml");
    let lock_path = parent.join(format!(".{fname}.write.lock"));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        if let Some(lock) = ExclusiveFileLock::try_acquire(&lock_path)? {
            return Ok(lock);
        }
        if std::time::Instant::now() >= deadline {
            bail!("timed out waiting for configuration write lock {}", lock_path.display());
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Parameters for registering or updating a target in `config.toml`.
#[derive(Debug, Clone)]
pub struct RegisterTargetRequest {
    pub id: String,
    pub inbox: PathBuf,
    pub session: String,
    pub adapter: AdapterConfig,
    pub state_dir: Option<PathBuf>,
    pub role: Option<String>,
    pub controller: Option<String>,
}

/// Single shared implementation for registering/updating a target in `cfg_path` under the config write lock.
pub fn register_target_in_config(cfg_path: &Path, req: RegisterTargetRequest) -> Result<CourierConfig> {
    let _guard = acquire_config_write_lock(cfg_path)?;
    let mut cfg = if cfg_path.exists() {
        CourierConfig::load_from_path(cfg_path)?
    } else {
        let state_dir = req.state_dir.unwrap_or_else(|| {
            let home = std::env::var_os("HOME").unwrap_or_else(|| "/tmp".into());
            Path::new(&home).join(".local/state/agent-courier")
        });
        // Every other field has a default for its absence from the file.
        let state_dir = toml::Value::try_from(state_dir)?;
        toml::Table::from_iter([("state_dir".to_string(), state_dir)]).try_into()?
    };
    let existing = cfg.target(&req.id).ok();
    let kept = |field: fn(&TargetConfig) -> &Option<String>| existing.and_then(|t| field(t).clone());
    let (model, effort) = (kept(|t| &t.model), kept(|t| &t.effort));
    let role = req.role.or_else(|| kept(|t| &t.role));
    let controller = req.controller.or_else(|| kept(|t| &t.controller));
    cfg.upsert_target(TargetConfig {
        id: req.id,
        inbox_dir: req.inbox,
        session_id: req.session,
        model,
        effort,
        role,
        controller,
        adapter: req.adapter,
    })?;
    cfg.save_to_path(cfg_path)?;
    Ok(cfg)
}

#[cfg(test)]
mod dispatch_model_tests;
#[cfg(test)]
mod window_tests;
