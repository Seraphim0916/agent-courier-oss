//! One mailbox tick: scan, confirm starts, and dispatch ready batches.
use super::{
    decorate_pointer_text, CourierEngine, TickReport, RETRY_BACKOFF_STEPS_MS, SESSION_NOT_LOADED_BACKOFF_MS,
};
use crate::downloads::{notice_body, notice_name, DatalessFile};
use crate::fs_sec::atomic_write_into_existing_dir;
use crate::ledger::{RateLimitDecision, ScanEvalInput};
use crate::scanner::scan_inbox_cached;
use crate::{
    AdapterConfig, AdapterDeliverOutcome, AdapterOutcomeKind, CheckStartedRequest, DeliverRequest, DeliveryStage,
    ScanOutcome, StartedEvidence,
};
use anyhow::{bail, Result};

impl CourierEngine {
    pub(in crate::engine) async fn tick_target_inner(
        &mut self,
        target: &crate::TargetConfig,
        clock: &(dyn Fn() -> i64 + Sync),
        urgent_only: bool,
    ) -> Result<TickReport> {
        let now_ms = clock();
        let mailbox_id = target.id.as_str();
        let mut report = TickReport { mailbox_id: mailbox_id.to_string(), ..Default::default() };
        let inbox_dir = match target.inbox_dir.canonicalize() {
            Ok(dir) => dir,
            Err(err) => {
                let reason = format!("cannot resolve inbox {}: {err}", target.inbox_dir.display());
                return self.unavailable_scan(report, &reason, now_ms);
            }
        };
        self.ledger.require_cutover_baseline(mailbox_id, &inbox_dir)?;
        let Some(adapter) = self.adapters.get(mailbox_id).cloned() else {
            bail!("missing adapter for target '{mailbox_id}'");
        };
        for batch_id in self.ledger.interrupted_dispatches(mailbox_id)? {
            self.ledger.halt_uncertain_dispatch(
                &batch_id,
                "interrupted dispatch: durable reservation exists without a transport outcome",
                now_ms,
            )?;
        }
        // Step 1 (Invariant 6): If target is halted or carries uncertain count, probe external turn progress.
        let snapshots = self.status_snapshots(now_ms)?;
        let health = snapshots.into_iter().find(|s| s.mailbox_id == mailbox_id);
        if let Some(h) = health.filter(|h| h.halted || h.consecutive_uncertain > 0) {
            if !self.ledger.has_manual_dispatch_hold(mailbox_id)? {
                let since_ms = h.halted_at_ms.unwrap_or(h.updated_at_ms);
                let probe_req = check_request(target, None, since_ms, h.last_progress_marker);
                self.ledger.check_membership(mailbox_id)?;
                let probe = adapter.check_started(&probe_req).await.ok();
                if let Some(marker) = probe.and_then(|ev| ev.external_progress_marker) {
                    if self.ledger.record_external_turn_progress(mailbox_id, &marker, now_ms)? {
                        eprintln!(
                            "[agent-courier:{mailbox_id}] auto-recovered circuit breaker on external progress marker: {marker}"
                        );
                        report.auto_recovered_from_progress = true;
                    }
                }
            }
        }
        // Re-check TransportAccepted batches awaiting a turn-start witness.
        let grace_ms = (self.config.confirm_grace_secs as i64).saturating_mul(1_000);
        let is_bridge = matches!(target.adapter, AdapterConfig::LocalBridge { .. });
        for pending in self.ledger.pending_confirm_batches(mailbox_id)? {
            self.ledger.check_membership(mailbox_id)?;
            // Refreshing a modal moves the grace deadline, never the receipt cutoff.
            let since_ms = if is_bridge {
                self.ledger.local_receipt_since_ms(&pending, now_ms)?
            } else {
                pending.updated_at_ms
            };
            let (batch_id, turn_id) = (pending.batch_id, pending.turn_id);
            let check_req = check_request(target, Some(&batch_id), since_ms, turn_id.clone());
            let verify = adapter
                .check_started(&check_req)
                .await
                .unwrap_or_else(|_| StartedEvidence::pending("deferred check_started call failed"));
            if matches_start(&verify, turn_id.as_deref(), &batch_id) {
                let marker = verify.external_progress_marker.as_deref();
                self.record_start(&mut report, batch_id, marker, &verify.evidence, now_ms)?;
            } else if now_ms.saturating_sub(pending.updated_at_ms) >= grace_ms {
                let waiting = if grace_ms == 0 {
                    explicit_bridge_wait(&target.adapter, &verify)
                } else {
                    is_waiting_on_user_evidence(&verify.evidence)
                };
                if waiting {
                    self.ledger.set_session_state(mailbox_id, "waiting_on_user", now_ms)?;
                    self.ledger.refresh_transport_accepted_wait(&batch_id, now_ms)?;
                    report.record(batch_id, DeliveryStage::TransportAccepted);
                } else {
                    let evidence = format!(
                        "transport accepted unconfirmed after {}s grace window: {}",
                        self.config.confirm_grace_secs, verify.evidence
                    );
                    self.halt_uncertain(&mut report, batch_id, &evidence, now_ms)?;
                }
            }
        }
        // Refresh after any await that can change inbox contents. Cap this
        // tick at its initial ready count: edits never create extra attempts.
        let mut remaining = None;
        loop {
            let now_ms = clock();
            let cache = self.scan_caches.entry(mailbox_id.to_owned()).or_default();
            let (files, skipped) = match scan_inbox_cached(&inbox_dir, self.config.permission_policy, cache) {
                ScanOutcome::Unavailable { reason, .. } => {
                    return self.unavailable_scan(report, &reason, now_ms);
                }
                ScanOutcome::Available { files, skipped_private_items, .. } => (files, skipped_private_items),
            };
            let ack_flags: Vec<_> =
                files.iter().map(|f| self.ack_matcher.is_match(&f.name, &f.header_preview)).collect();
            if remaining.is_none() {
                self.fetch_missing(mailbox_id, &inbox_dir, now_ms);
            }
            let frozen = self.ledger.reconcile_queue(
                ScanEvalInput {
                    mailbox_id,
                    files: &files,
                    skipped_private_items: &skipped,
                    pure_ack_flags: &ack_flags,
                    revision_hold_secs: self.config.revision_hold_secs,
                    initial_baseline_max_age_secs: self.config.initial_baseline_max_age_secs,
                    max_notify_age_secs: self.config.max_notify_age_secs,
                    now_ms,
                },
                &inbox_dir,
                self.config.max_listed_files,
            )?;
            if report.frozen_batch_id.is_none() {
                report.frozen_batch_id = frozen;
            }
            if self.ledger.is_target_halted(mailbox_id)? {
                report.circuit_halted = true;
                break;
            }
            if is_bridge
                && self
                    .ledger
                    .pending_confirm_batches(mailbox_id)?
                    .iter()
                    .any(|p| now_ms.saturating_sub(p.updated_at_ms) >= 30_000)
            {
                report.min_interval_held = true;
                break;
            }
            let ready = self.ledger.next_ready_batches(mailbox_id, now_ms)?;
            let already_attempted = remaining.is_some();
            let budget = remaining.get_or_insert(ready.len());
            let Some(batch) = ready.into_iter().next() else {
                break;
            };
            // A stale timer cannot advance an ordinary batch when the
            // urgent entry was withdrawn or demoted during the wait.
            if urgent_only && (already_attempted || !batch.carries_urgent()) {
                break;
            }
            *budget -= 1;
            match self.ledger.check_rate_limit(
                mailbox_id,
                now_ms,
                self.config.rate_limit_window_secs,
                self.config.rate_limit_max_sends,
                self.config.min_send_interval_ms,
            )? {
                RateLimitDecision::Throttled { used, max_sends, emit_single_warning } => {
                    report.rate_throttled = true;
                    if emit_single_warning {
                        report.rate_limit_single_warning_emitted = true;
                        eprintln!(
                            "[agent-courier:{mailbox_id}] [rate-limit] paused delivery ({used}/{max_sends} in rolling {}s window)",
                            self.config.rate_limit_window_secs
                        );
                    }
                    break;
                }
                RateLimitDecision::MinIntervalSpacing { .. } => {
                    report.min_interval_held = true;
                    break;
                }
                RateLimitDecision::Allowed { .. } => {}
            }
            // A LocalBridge receipt identifies the last delivery, not a fresh idle
            // boundary. Keep rescans and throttle reporting, but grant at most one
            // fresh attempt per target per tick, even with zero spacing.
            if already_attempted && is_bridge {
                break;
            }
            let req = DeliverRequest {
                protocol_version: 1,
                mailbox_id: mailbox_id.to_string(),
                batch_id: batch.batch_id.clone(),
                pointer_text: decorate_pointer_text(
                    &batch.pointer_text,
                    target.role.as_deref(),
                    target.controller.as_deref(),
                ),
                target_session: target.session_id.clone(),
                files: batch.files.clone(),
            };
            // Scans and previous targets may take longer than the spacing
            // interval. The transactional check is authoritative.
            let now_ms = clock();
            if !self.ledger.reserve_dispatch(mailbox_id, &batch, now_ms, &self.config, &inbox_dir)? {
                break;
            }
            if std::mem::take(&mut self.fault_before_transport) {
                bail!("injected crash after reservation and before transport");
            }
            self.ledger.check_membership(mailbox_id)?;
            let outcome = adapter.deliver(&req).await.unwrap_or_else(|err| {
                let evidence = format!("adapter error: {err}");
                AdapterDeliverOutcome::without_turn(AdapterOutcomeKind::DeliveryUncertain, evidence)
            });
            if std::mem::take(&mut self.fault_after_transport) {
                bail!("injected crash after transport and before settlement");
            }
            // Every settlement writes the batch, the session state and (for failures) the
            // failure count in one ledger transaction. Outcomes that say nothing about the
            // session reset it to `unknown`, so busy/waiting alerts cannot outlive their cause.
            let batch_id = batch.batch_id;
            let evidence = outcome.evidence.as_str();
            let turn_id = outcome.turn_id.as_deref();
            let step_idx = (batch.attempts as usize).min(RETRY_BACKOFF_STEPS_MS.len() - 1);
            let backoff_ms = RETRY_BACKOFF_STEPS_MS[step_idx];
            let deferred = match outcome.kind {
                AdapterOutcomeKind::ProvenNotSent => {
                    let evidence = evidence.to_string();
                    Some((evidence, backoff_ms, "unknown", Some("proven_not_sent")))
                }
                AdapterOutcomeKind::SessionBusy => {
                    let evidence = format!("session busy: {evidence}");
                    Some((evidence, backoff_ms, "busy", None))
                }
                AdapterOutcomeKind::SessionWaitingOnUser => {
                    let evidence = format!("session waiting_on_user: {evidence}");
                    Some((evidence, backoff_ms, "waiting_on_user", None))
                }
                AdapterOutcomeKind::SessionNotLoaded => Some((
                    format!("session not loaded: {evidence}"),
                    SESSION_NOT_LOADED_BACKOFF_MS,
                    "not_loaded",
                    Some("session_not_loaded"),
                )),
                _ => None,
            };
            if let Some((evidence, backoff_ms, session_state, failure_kind)) = deferred {
                self.ledger.defer_with_outcome(
                    &batch_id,
                    &evidence,
                    backoff_ms,
                    Some(session_state),
                    failure_kind,
                    now_ms,
                )?;
                report.record(batch_id, DeliveryStage::Queued);
                break;
            }
            match outcome.kind {
                AdapterOutcomeKind::SessionNotFound | AdapterOutcomeKind::SessionArchived => {
                    let state = match outcome.kind {
                        AdapterOutcomeKind::SessionNotFound => "not_found",
                        _ => "archived",
                    };
                    self.ledger.park_session_invalid(mailbox_id, &batch_id, state, evidence, now_ms)?;
                    report.record(batch_id, DeliveryStage::Queued);
                    report.circuit_halted = true;
                    break;
                }
                AdapterOutcomeKind::VerifiedStarted => {
                    self.record_start(&mut report, batch_id, turn_id, evidence, now_ms)?;
                }
                AdapterOutcomeKind::TransportAccepted | AdapterOutcomeKind::Queued => {
                    self.ledger.mark_transport_accepted(&batch_id, turn_id, evidence, now_ms)?;
                    self.ledger.set_session_state(mailbox_id, "unknown", now_ms)?;
                    let check_req = check_request(target, Some(&batch_id), now_ms, outcome.turn_id.clone());
                    self.ledger.check_membership(mailbox_id)?;
                    let verify = adapter
                        .check_started(&check_req)
                        .await
                        .unwrap_or_else(|_| StartedEvidence::pending("check_started call failed"));
                    if matches_start(&verify, turn_id, &batch_id) {
                        let marker = verify.external_progress_marker.as_deref();
                        self.record_start(&mut report, batch_id, marker, &verify.evidence, now_ms)?;
                    } else if grace_ms == 0 && !explicit_bridge_wait(&target.adapter, &verify) {
                        let evidence =
                            format!("transport accepted without start witness (grace=0): {}", verify.evidence);
                        self.halt_uncertain(&mut report, batch_id, &evidence, now_ms)?;
                        break;
                    } else {
                        // Keep TransportAccepted until confirm_grace_secs elapses.
                        if grace_ms == 0 {
                            // A modal opened after acceptance, before the first check.
                            // Keep the original charge and let the next poll recheck it.
                            self.ledger.set_session_state(mailbox_id, "waiting_on_user", now_ms)?;
                        }
                        report.record(batch_id, DeliveryStage::TransportAccepted);
                        break;
                    }
                }
                // Only an uncertain delivery is left: the deferred kinds are settled above.
                _ => {
                    self.halt_uncertain(&mut report, batch_id, evidence, now_ms)?;
                    break;
                }
            }
            if remaining == Some(0) {
                break;
            }
        }
        Ok(report)
    }

    fn halt_uncertain(
        &mut self,
        report: &mut TickReport,
        batch_id: String,
        evidence: &str,
        now_ms: i64,
    ) -> Result<()> {
        self.ledger.halt_uncertain_dispatch(&batch_id, evidence, now_ms)?;
        report.record(batch_id, DeliveryStage::DeliveryUncertain);
        report.circuit_halted = true;
        Ok(())
    }

    fn record_start(
        &mut self,
        report: &mut TickReport,
        batch: String,
        marker: Option<&str>,
        evidence: &str,
        now: i64,
    ) -> Result<()> {
        self.ledger.mark_verified_started(&batch, marker, evidence, now)?;
        if let Some(marker) = marker {
            let _ = self.ledger.record_external_turn_progress(&report.mailbox_id, marker, now);
        }
        report.record(batch, DeliveryStage::VerifiedStarted);
        Ok(())
    }

    /// Asks iCloud for letters that are listed but not here, and tells the seat about those that
    /// stay away. Old letters that were already handled and then evicted are left alone.
    pub(in crate::engine) fn fetch_missing(&mut self, mailbox_id: &str, inbox: &std::path::Path, now_ms: i64) {
        let Some(cache) = self.scan_caches.get(mailbox_id) else {
            return;
        };
        let oldest = self
            .config
            .max_notify_age_secs
            .map_or(i64::MIN, |s| now_ms.saturating_sub((s as i64).saturating_mul(1_000)));
        let is_new = |f: &&DatalessFile| {
            let known = self.ledger.known_version(mailbox_id, &f.name, f.mtime_ms);
            !known.unwrap_or_else(|err| {
                let name = &f.name;
                eprintln!("[agent-courier:{mailbox_id}] cannot look up '{name}': {err:#}");
                true
            })
        };
        let recent = cache.dataless.iter().filter(|f| f.mtime_ms >= oldest);
        let missing: Vec<_> = recent.filter(is_new).cloned().collect();
        for file in self.downloads.step(mailbox_id, &missing, now_ms) {
            let notice = inbox.join(notice_name(&file.name));
            // Presence of the notice, downloaded or not, means the seat was told.
            if std::fs::symlink_metadata(&notice).is_ok() {
                continue;
            }
            match atomic_write_into_existing_dir(&notice, notice_body(&file).as_bytes(), 0o644) {
                Ok(()) => eprintln!(
                    "[agent-courier:{mailbox_id}] not downloaded after {} s, seat told: {}",
                    crate::downloads::TELL_AFTER_MS / 1000,
                    file.name
                ),
                Err(err) => eprintln!(
                    "[agent-courier:{mailbox_id}] notice about '{}' not written (will retry): {err:#}",
                    file.name
                ),
            }
        }
    }

    fn unavailable_scan(&mut self, mut report: TickReport, reason: &str, now_ms: i64) -> Result<TickReport> {
        let mailbox_id = &report.mailbox_id;
        eprintln!("[agent-courier:{mailbox_id}] scan unavailable (baseline preserved): {reason}");
        self.ledger.record_scan_unavailable(mailbox_id, reason, now_ms)?;
        report.scan_unavailable = true;
        Ok(report)
    }
}

impl TickReport {
    fn record(&mut self, batch_id: String, stage: DeliveryStage) {
        self.dispatched_batches.push((batch_id, stage));
    }
}

fn check_request(
    target: &crate::TargetConfig,
    batch_id: Option<&str>,
    since_ms: i64,
    last_known_marker: Option<String>,
) -> CheckStartedRequest {
    CheckStartedRequest {
        protocol_version: 1,
        mailbox_id: target.id.clone(),
        batch_id: batch_id.map(str::to_string),
        target_session: target.session_id.clone(),
        since_ms,
        last_known_marker,
    }
}

pub(super) fn is_waiting_on_user_evidence(evidence: &str) -> bool {
    evidence.starts_with("waiting_on_user:")
}

// Zero grace admits no generic progress, diagnostics or conflicting receipt.
pub(super) fn explicit_bridge_wait(adapter: &AdapterConfig, check: &StartedEvidence) -> bool {
    matches!(adapter, AdapterConfig::LocalBridge { .. })
        && !check.started
        && check.external_progress_marker.is_none()
        && is_waiting_on_user_evidence(&check.evidence)
        && check
            .evidence
            .split_once(':')
            .is_some_and(|(_, reason)| !reason.trim().is_empty() && !reason.contains(['\n', '\r']))
}

pub(super) fn matches_start(evidence: &StartedEvidence, turn_id: Option<&str>, batch_id: &str) -> bool {
    evidence.started
        && crate::ledger::receipt_matches(evidence.external_progress_marker.as_deref(), turn_id, batch_id)
}
