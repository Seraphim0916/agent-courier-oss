//! Static path, session, and adapter checks for a loaded config.
use super::ids::*;
use super::{AdapterConfig, CourierConfig, GrokAdapterMode};
use crate::ack::CompiledPureAckMatcher;
use crate::fs_sec::{
    validate_loopback_ws_url, validate_safe_id, validate_safe_model_slug, validate_safe_session_id,
};
use anyhow::{bail, Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

impl CourierConfig {
    /// Enforce all static safety and configuration invariants.
    pub fn validate(&self) -> Result<()> {
        if !self.state_dir.is_absolute() {
            bail!("state_dir must be an absolute path: {}", self.state_dir.display());
        }
        let sock = self.effective_socket_path();
        if !sock.is_absolute() {
            bail!("socket_path must be an absolute path: {}", sock.display());
        }
        if self.poll_interval_ms == 0 {
            bail!("poll_interval_ms must be > 0");
        }
        if self.rate_limit_window_secs == 0 || self.rate_limit_max_sends == 0 {
            bail!("rate_limit_window_secs and rate_limit_max_sends must be > 0");
        }
        if self.circuit_breaker_threshold == 0 {
            bail!("circuit_breaker_threshold must be >= 1");
        }
        if self.initial_baseline_max_age_secs > MAX_AGE_SECS {
            bail!(
                "initial_baseline_max_age_secs ({}) exceeds maximum safe bound ({MAX_AGE_SECS})",
                self.initial_baseline_max_age_secs
            );
        }
        if let Some(max_age) = self.max_notify_age_secs {
            if max_age == 0 {
                bail!("max_notify_age_secs must be >= 1 when set (omit or set None to disable)");
            }
            if max_age > MAX_AGE_SECS {
                bail!("max_notify_age_secs ({max_age}) exceeds maximum safe bound ({MAX_AGE_SECS})");
            }
            if self.revision_hold_secs >= max_age {
                bail!(
                    "max_notify_age_secs ({max_age}) must be greater than revision_hold_secs ({}) so held revisions are not silently suppressed as stale",
                    self.revision_hold_secs
                );
            }
        }
        CompiledPureAckMatcher::compile(&self.pure_ack)?;
        let state = Place::of(&self.state_dir);
        if self.alerts.failure_threshold == 0 {
            bail!("alerts.failure_threshold must be >= 1");
        }
        if self.alerts.remind_after_secs == 0 {
            bail!("alerts.remind_after_secs must be > 0");
        }
        if let Some(dir) = self.alerts.dir.as_ref() {
            if !dir.is_absolute() {
                bail!("alerts.dir must be an absolute path: {}", dir.display());
            }
            // A watched inbox is allowed (that is the point); the private state_dir is not,
            // because 0644 notices must never be mixed into 0700 courier state.
            if state.overlaps(&Place::of(dir)) {
                bail!("alerts.dir ({}) must not overlap state_dir ({})", dir.display(), self.state_dir.display());
            }
        }
        let mut seen_ids = BTreeSet::new();
        // The Agents Window path selects a chat by deep link but confirms it only by the
        // `Chat: <title>` heading, so two targets sharing a title could not be told apart.
        let mut seen_window_titles: BTreeMap<&str, &str> = BTreeMap::new();
        for target in &self.targets {
            if let AdapterConfig::GrokDesktop { agents_window_title: Some(title), .. } = &target.adapter {
                if let Some(other) = seen_window_titles.insert(title.as_str(), target.id.as_str()) {
                    bail!(
                        "targets '{other}' and '{}' share agents_window_title '{title}'; titles must be unique",
                        target.id
                    );
                }
            }
            validate_safe_id(&target.id).with_context(|| format!("invalid target id '{}'", target.id))?;
            if !seen_ids.insert(target.id.clone()) {
                bail!("duplicate target id '{}'", target.id);
            }
            if !target.inbox_dir.is_absolute() {
                bail!("target '{}' inbox_dir must be an absolute path: {}", target.id, target.inbox_dir.display());
            }
            validate_safe_session_id(&target.session_id)
                .with_context(|| format!("target '{}': invalid session_id", target.id))?;
            if is_forbidden_conversation_session(&target.session_id) {
                bail!(
                    "target '{}': session_id '{}' is a strictly forbidden conversation target",
                    target.id,
                    target.session_id
                );
            }
            for (what, label) in [("role", &target.role), ("controller", &target.controller)] {
                if let Some(label) = label {
                    validate_role_label(label)
                        .with_context(|| format!("target '{}': invalid {what}", target.id))?;
                }
            }
            if target.role.is_some() != target.controller.is_some() {
                bail!("target '{}': role and controller must be set together (or both omitted)", target.id);
            }
            if state.overlaps(&Place::of(&target.inbox_dir)) {
                bail!(
                    "state_dir ({}) overlaps with watched inbox_dir ({}) for target '{}'",
                    self.state_dir.display(),
                    target.inbox_dir.display(),
                    target.id
                );
            }
            if let Some(value) = &target.model {
                if validate_safe_model_slug(value).is_err() || value.chars().any(char::is_whitespace) {
                    bail!("target '{}': invalid model identifier", target.id);
                }
            }
            if let Some(effort) = &target.effort {
                if !ALLOWED_CODEX_EFFORTS.contains(&effort.as_str()) {
                    bail!(
                        "target '{}': invalid effort {effort:?} (allowed: {})",
                        target.id,
                        ALLOWED_CODEX_EFFORTS.join(", ")
                    );
                }
            }
            if target.effort.is_some() && !matches!(target.adapter, AdapterConfig::CodexWs { .. }) {
                bail!("target '{}': target effort requires codex_ws", target.id);
            }
            if target.model.is_some() {
                match target.adapter {
                    AdapterConfig::CodexWs { .. } => {}
                    AdapterConfig::LocalBridge { .. } => {
                        if let Err(reason) = validate_agy_local_bridge_model_target(self, target) {
                            bail!("target '{}': invalid local_bridge model configuration: {reason}", target.id);
                        }
                    }
                    _ => {
                        bail!(
                            "target '{}': target model requires codex_ws or Antigravity local_bridge",
                            target.id
                        );
                    }
                }
            }
            validate_adapter(&target.id, &target.adapter)?;
        }
        Ok(())
    }
}

/// An empty model means none.
fn validate_model(model: &Option<String>) -> Result<()> {
    match model.as_deref() {
        None | Some("") => Ok(()),
        Some(model) => validate_safe_model_slug(model),
    }
}

pub(super) fn validate_adapter(target_id: &str, adapter: &AdapterConfig) -> Result<()> {
    let require_absolute = |what: &str, path: Option<&PathBuf>| {
        if let Some(path) = path.filter(|path| !path.is_absolute()) {
            bail!("target '{target_id}': {what} must be absolute: {}", path.display());
        }
        Ok(())
    };
    match adapter {
        AdapterConfig::CodexWs { ws_url, timeout_ms, writable_roots } => {
            if *timeout_ms == 0 {
                bail!("target '{target_id}': timeout_ms must be > 0");
            }
            validate_loopback_ws_url(ws_url)
                .with_context(|| format!("target '{target_id}': invalid codex_ws ws_url"))?;
            for root in writable_roots {
                require_absolute("codex_ws writable_roots path", Some(root))?;
            }
        }
        AdapterConfig::CodexCli { binary, model, extra_args, timeout_ms, .. } => {
            if binary.trim().is_empty() || *timeout_ms == 0 {
                bail!("target '{target_id}': codex_cli binary and timeout_ms must be non-empty");
            }
            validate_model(model)?;
            for arg in extra_args {
                if arg.starts_with("-s") || arg == "--sandbox" || arg.starts_with("--sandbox=") {
                    bail!(
                        "target '{target_id}': codex_cli exec resume forbids '-s'/'-s*'/'--sandbox' flags; use sandbox_mode enum instead"
                    );
                }
            }
        }
        AdapterConfig::ClaudeCli { binary, model, timeout_ms, .. }
        | AdapterConfig::AgyCli { binary, model, timeout_ms, .. } => {
            if binary.trim().is_empty() || *timeout_ms == 0 {
                bail!("target '{target_id}': adapter binary and timeout_ms must be valid");
            }
            validate_model(model)?;
        }
        AdapterConfig::GrokCli { binary, model, mode, ws_url, timeout_ms, .. } => {
            if binary.trim().is_empty() || *timeout_ms == 0 {
                bail!("target '{target_id}': grok_cli binary and timeout_ms must be valid");
            }
            validate_model(model)?;
            if *mode == GrokAdapterMode::AgentServeWs {
                let Some(raw_url) = ws_url else {
                    bail!("target '{target_id}': grok_cli agent_serve_ws requires ws_url");
                };
                validate_loopback_ws_url(raw_url).with_context(|| {
                    format!("target '{target_id}': grok_cli agent_serve_ws requires loopback ws:// URL")
                })?;
            }
        }
        AdapterConfig::GrokAgentHost { socket_path, timeout_ms } => {
            if *timeout_ms == 0 {
                bail!("target '{target_id}': grok_agent_host timeout_ms must be > 0");
            }
            require_absolute("grok_agent_host socket_path", socket_path.as_ref())?;
        }
        AdapterConfig::GrokDesktop { binary, bridge_dir, timeout_ms, agents_window_title, cua_driver_bin } => {
            if binary.trim().is_empty() || *timeout_ms == 0 {
                bail!("target '{target_id}': grok_desktop binary and timeout_ms must be valid");
            }
            if let Some(title) = agents_window_title {
                crate::adapter::grok_agents_window::validate_window_title(title)
                    .with_context(|| format!("target '{target_id}': grok_desktop"))?;
            }
            if let Some(bin) = cua_driver_bin {
                if bin.trim().is_empty() || !Path::new(bin).is_absolute() {
                    bail!("target '{target_id}': grok_desktop cua_driver_bin must be an absolute path: {bin}");
                }
                if agents_window_title.is_none() {
                    bail!("target '{target_id}': grok_desktop cua_driver_bin requires agents_window_title");
                }
            }
            require_absolute("grok_desktop bridge_dir", bridge_dir.as_ref())?;
        }
        AdapterConfig::LocalBridge { socket_path, timeout_ms } => {
            if *timeout_ms == 0 {
                bail!("target '{target_id}': local_bridge timeout_ms must be > 0");
            }
            require_absolute("local_bridge socket_path", socket_path.as_ref())?;
        }
        AdapterConfig::NdjsonExec { program, timeout_ms, .. } => {
            if program.trim().is_empty() || *timeout_ms == 0 {
                bail!("target '{target_id}': ndjson_exec program and timeout_ms must be valid");
            }
        }
    }
    Ok(())
}
