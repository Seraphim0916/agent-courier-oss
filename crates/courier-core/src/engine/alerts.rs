//! Deduplicated operator alerts for a mailbox after each tick.
use super::CourierEngine;
use crate::fs_sec::{atomic_write_into_existing_dir, atomic_write_private};
use crate::ledger::AlertEventRecord;
use anyhow::{bail, Result};

impl CourierEngine {
    pub(in crate::engine) fn evaluate_alerts(
        &mut self,
        target: &crate::TargetConfig,
        now_ms: i64,
    ) -> Result<Vec<String>> {
        let mailbox_id = target.id.as_str();
        let acfg = self.config.alerts.clone();
        let inputs = self.ledger.alert_inputs(mailbox_id)?;
        let state = inputs.session_state.as_str();
        let session_invalid = matches!(state, "not_found" | "archived");
        let busy_ms = (acfg.busy_alert_after_secs as i64).saturating_mul(1_000);
        let stale_ms = (acfg.stale_batch_alert_secs as i64).saturating_mul(1_000);
        let active = |kind: AlertKind| -> bool {
            match kind {
                AlertKind::DeliveryFailing => inputs.consecutive_failures >= acfg.failure_threshold,
                AlertKind::CircuitHalted => inputs.halted && !session_invalid,
                AlertKind::SessionNotFound => state == "not_found",
                AlertKind::SessionArchived => state == "archived",
                AlertKind::SessionWaitingOnUser => state == "waiting_on_user",
                AlertKind::SessionBusyStuck => {
                    state == "busy"
                        && inputs
                            .session_state_since_ms
                            .is_some_and(|since| now_ms.saturating_sub(since) >= busy_ms)
                }
                AlertKind::StaleUndelivered => {
                    stale_ms > 0
                        && inputs
                            .oldest_open_batch
                            .as_ref()
                            .is_some_and(|(_, created)| now_ms.saturating_sub(*created) >= stale_ms)
                }
                AlertKind::ScanUnavailable => inputs.last_scan_status.starts_with("unavailable"),
            }
        };
        let remind_ms = (acfg.remind_after_secs as i64).saturating_mul(1_000);
        let mut written = Vec::new();
        let external = acfg.dir.is_some();
        let dest = match acfg.dir.as_ref() {
            Some(dir) => format!("external:{}", dir.display()),
            None => "private".to_string(),
        };
        let render = |kind: AlertKind, ev: &AlertEventRecord, resolved: bool| {
            render_alert_body(target, kind, ev, &inputs, now_ms, resolved, external)
        };
        for kind in AlertKind::ALL {
            let key = kind.as_str();
            // Finish a notice staged earlier (crash or failed write). Same destination: same name
            // and bytes, so a receiving courier's (name, sha256) dedup sees one notice. Different
            // or unknown destination (e.g. private -> external after a config change): the stored
            // body may hold private diagnostics, so it is re-rendered for the current exposure.
            if let Some(mut ev) = self.ledger.alert_event(mailbox_id, key)? {
                if let Some((tag, name, mut body, stored_dest)) = ev.pending.take() {
                    if stored_dest.as_deref() != Some(dest.as_str()) {
                        body = render(kind, &ev, tag == "RESOLVED");
                        self.ledger.stage_alert_notice(mailbox_id, key, &tag, &name, &body, &dest)?;
                    }
                    let failed = format!("staged notice '{name}' not written (will retry)");
                    if !self.publish_notice(mailbox_id, key, &name, &body, &failed, now_ms)? {
                        continue;
                    }
                    written.push(name);
                }
            }
            let is_active = active(kind);
            if is_active {
                self.ledger.open_alert_event(mailbox_id, key, now_ms)?;
            }
            let Some(ev) = self.ledger.alert_event(mailbox_id, key)? else {
                continue;
            };
            if is_active {
                // Not `emit_count == 0`: a recurrence of a resolved event inherits the previous
                // emission time and waits out the remind window.
                let due = ev.last_emitted_ms.is_none_or(|last| now_ms.saturating_sub(last) >= remind_ms);
                if !due {
                    continue;
                }
            } else if ev.resolved_at_ms.is_some() {
                continue;
            } else if ev.emit_count == 0 || !acfg.notify_resolved {
                self.ledger.resolve_alert_event(mailbox_id, key, now_ms)?;
                continue;
            }
            let (tag, what) = if is_active { ("ALERT", "alert") } else { ("RESOLVED", "resolved notice") };
            let body = render(kind, &ev, !is_active);
            let name = format!("COURIER-{tag}-{mailbox_id}-{key}-{now_ms}.md");
            self.ledger.stage_alert_notice(mailbox_id, key, tag, &name, &body, &dest)?;
            // Daemon and --once otherwise discard successful tick reports. Surface
            // the same staged alert even when notices stay private. Never print
            // adapter diagnostics, and respect the existing reminder window.
            if is_active
                && kind == AlertKind::DeliveryFailing
                && inputs.last_failure_kind.as_deref() == Some("proven_not_sent")
            {
                eprintln!(
                    "[agent-courier:{mailbox_id}] ALERT {key}: last=proven_not_sent consecutive_failures={} failure_threshold={}",
                    inputs.consecutive_failures, acfg.failure_threshold
                );
            }
            let failed = format!("{what} '{key}' not written (staged, will retry)");
            if self.publish_notice(mailbox_id, key, &name, &body, &failed, now_ms)? {
                written.push(name);
            }
        }
        Ok(written)
    }

    /// Write a staged notice and close it in the ledger. False: not written, it stays staged.
    fn publish_notice(
        &mut self,
        mailbox_id: &str,
        key: &str,
        name: &str,
        body: &str,
        failed: &str,
        now_ms: i64,
    ) -> Result<bool> {
        if let Err(err) = self.write_notice_file(mailbox_id, name, body) {
            eprintln!("[agent-courier:{mailbox_id}] {failed}: {err:#}");
            return Ok(false);
        }
        if std::mem::take(&mut self.fault_after_alert_write) {
            bail!("injected fault after alert write");
        }
        self.ledger.finalize_alert_notice(mailbox_id, key, now_ms)?;
        Ok(true)
    }

    fn write_notice_file(&self, mailbox: &str, name: &str, body: &str) -> Result<()> {
        let _guard = self.ledger.guarded(mailbox)?;
        match self.config.alerts.dir.as_ref() {
            // Never creates the controller inbox: a missing directory is a misconfiguration
            // the operator must see, and the staged notice is retried next tick.
            // 0644: the receiving courier's default permission gate skips 0600 files.
            Some(dir) => atomic_write_into_existing_dir(&dir.join(name), body.as_bytes(), 0o644),
            None => atomic_write_private(&self.config.alerts_dir().join(name), body.as_bytes(), 0o600),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AlertKind {
    DeliveryFailing,
    CircuitHalted,
    SessionNotFound,
    SessionArchived,
    SessionWaitingOnUser,
    SessionBusyStuck,
    StaleUndelivered,
    ScanUnavailable,
}

impl AlertKind {
    const ALL: [AlertKind; 8] = [
        AlertKind::DeliveryFailing,
        AlertKind::CircuitHalted,
        AlertKind::SessionNotFound,
        AlertKind::SessionArchived,
        AlertKind::SessionWaitingOnUser,
        AlertKind::SessionBusyStuck,
        AlertKind::StaleUndelivered,
        AlertKind::ScanUnavailable,
    ];

    fn as_str(self) -> &'static str {
        match self {
            AlertKind::DeliveryFailing => "delivery-failing",
            AlertKind::CircuitHalted => "circuit-halted",
            AlertKind::SessionNotFound => "session-not-found",
            AlertKind::SessionArchived => "session-archived",
            AlertKind::SessionWaitingOnUser => "session-waiting-on-user",
            AlertKind::SessionBusyStuck => "session-busy-stuck",
            AlertKind::StaleUndelivered => "stale-undelivered",
            AlertKind::ScanUnavailable => "scan-unavailable",
        }
    }

    fn meaning_and_action(self, mailbox_id: &str) -> (&'static str, String) {
        match self {
            AlertKind::DeliveryFailing => (
                "Several delivery attempts in a row did not prove the session started a turn.",
                format!("Check the target session is open and idle; see `agent-courier status --json` for '{mailbox_id}'."),
            ),
            AlertKind::CircuitHalted => (
                "Delivery is halted after an unconfirmed delivery; later letters stay queued.",
                format!("Confirm the session saw its letters, then run `agent-courier unhalt {mailbox_id}`."),
            ),
            AlertKind::SessionNotFound => (
                "The configured session id does not resolve to any session; delivery is parked.",
                "Fix `session_id` for this target in the courier config (reload clears the park), or run unhalt after restoring the session.".to_string(),
            ),
            AlertKind::SessionArchived => (
                "The configured session is archived; delivery is parked.",
                "Unarchive the session or point the target at a live session, then reload or unhalt.".to_string(),
            ),
            AlertKind::SessionWaitingOnUser => (
                "The session is blocked on a human approval or input prompt; delivery is deferred.",
                "Answer or dismiss the pending prompt in that session.".to_string(),
            ),
            AlertKind::SessionBusyStuck => (
                "The session has reported busy for longer than the configured threshold.",
                "Check whether the session is stuck in a long tool call or another client holds its writer.".to_string(),
            ),
            AlertKind::StaleUndelivered => (
                "The oldest queued or unconfirmed letter has waited longer than the configured threshold.",
                format!("Inspect `agent-courier status --json` for '{mailbox_id}' and the target session."),
            ),
            AlertKind::ScanUnavailable => (
                "The inbox directory could not be read (permissions, missing mount or I/O error); the known baseline is preserved.",
                "Check the inbox path, its mount, and Full Disk Access for the courier binary.".to_string(),
            ),
        }
    }
}

pub(super) fn single_line(raw: &str, max: usize) -> String {
    let flat: String = raw.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    crate::ledger::truncate_chars(flat.trim(), max)
}

pub(super) fn fmt_local(ms: i64) -> String {
    let Some(utc) = chrono::DateTime::from_timestamp_millis(ms) else {
        return format!("{ms} ms");
    };
    let local = utc.with_timezone(&chrono::Local);
    local.format("%Y-%m-%d %H:%M:%S %z").to_string()
}

pub(super) fn render_alert_body(
    target: &crate::config::TargetConfig,
    kind: AlertKind,
    ev: &AlertEventRecord,
    inputs: &crate::ledger::AlertInputs,
    now_ms: i64,
    resolved: bool,
    external: bool,
) -> String {
    let (meaning, action) = kind.meaning_and_action(&target.id);
    let key = kind.as_str();
    let heading = match ev.emit_count {
        _ if resolved => format!("Courier alert resolved: {key}"),
        0 => format!("Courier alert: {key}"),
        n => format!("Courier alert reminder #{n}: {key}"),
    };
    let short = |id: &str| crate::fs_sec::short_id_prefix(id, 16).to_string();
    let oldest = match &inputs.oldest_open_batch {
        Some((id, created)) => {
            let waiting = now_ms.saturating_sub(*created) / 1_000;
            format!("{} (waiting {waiting}s)", short(id))
        }
        None => "none".to_string(),
    };
    let mut out = format!(
        "<!-- source: agent-courier, target {id}, generated {now} -->\n\
         # {heading}\n\n\
         - target: {id}\n\
         - recipient role: {role}\n\
         - controller: {controller}\n\
         - session state: {state}\n\
         - consecutive failures: {failures}\n\
         - halted: {halted}\n\
         - first detected: {first}\n\
         - oldest undelivered batch: {oldest}\n",
        id = target.id,
        now = fmt_local(now_ms),
        role = target.role.as_deref().unwrap_or("-"),
        controller = target.controller.as_deref().unwrap_or("-"),
        state = inputs.session_state,
        failures = inputs.consecutive_failures,
        halted = if inputs.halted { "yes" } else { "no" },
        first = fmt_local(ev.first_at_ms),
    );
    if !inputs.recent_uncertain.is_empty() {
        // Uncertain batches are terminal and never re-sent; this notice is where they surface.
        let list = |(id, names): &(String, Vec<String>)| {
            let names = names.iter().take(5);
            let shown: Vec<String> = names.map(|n| crate::batcher::sanitize_filename_for_pointer(n)).collect();
            format!("{} [{}]", short(id), shown.join(", "))
        };
        let listed: Vec<String> = inputs.recent_uncertain.iter().map(list).collect();
        out +=
            &format!("- unconfirmed letters (not re-sent; check the session saw them): {}\n", listed.join("; "));
    }
    let category = inputs.last_failure_kind.as_deref().unwrap_or("-");
    out += &format!("- last failure category: {category}\n");
    // Raw adapter diagnostics (child stderr, provider error JSON) stay in private notices only;
    // an external directory may be synced or shared.
    if !external {
        let evidence = inputs.last_failure_evidence.as_deref();
        let evidence = evidence.map_or_else(|| "-".to_string(), |e| single_line(e, 300));
        out += &format!("- last failure evidence: {evidence}\n");
    }
    if !resolved {
        out += &format!("\nWhat this means: {meaning}\nSuggested action: {action}\n");
    }
    out
}
