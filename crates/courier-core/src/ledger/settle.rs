//! Record delivery outcomes, halt uncertain sends, and unhalt a mailbox.
use super::membership;
use super::schema::*;
use super::{receipt_matches, CourierLedger, UnhaltOutcome};
use crate::fs_sec::validate_safe_id;
use anyhow::{bail, ensure, Result};
use rusqlite::{params, OptionalExtension, Transaction};

/// The batch being settled, with its mailbox proven free of a membership hold.
struct Open<'a> {
    tx: Transaction<'a>,
    mailbox: String,
    stage: String,
    turn_id: Option<String>,
}

impl Open<'_> {
    /// Whether `turn_id` was already recorded by the settlement that reached this stage.
    fn repeats(&self, turn_id: Option<&str>) -> bool {
        turn_id.is_some_and(|id| !id.trim().is_empty() && Some(id) == self.turn_id.as_deref())
    }
}

impl CourierLedger {
    fn open_batch(&self, batch_id: &str) -> Result<Open<'_>> {
        let tx = membership::transaction(&self.conn, true)?;
        let (mailbox, stage, turn_id): (String, String, Option<String>) =
            tx.query_row("SELECT mailbox_id,stage,turn_id FROM batches WHERE batch_id=?1", [batch_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?;
        membership::require(&tx, &mailbox)?;
        Ok(Open { tx, mailbox, stage, turn_id })
    }

    pub fn defer_with_outcome(
        &mut self,
        batch_id: &str,
        evidence: &str,
        backoff_ms: i64,
        session_state: Option<&str>,
        failure_kind: Option<&str>,
        now_ms: i64,
    ) -> Result<()> {
        let inject = failure_kind.is_some() && std::mem::take(&mut self.fault_before_failure_accounting);
        let Open { tx, mailbox, stage, .. } = self.open_batch(batch_id)?;
        requeue(&tx, batch_id, &mailbox, &stage, evidence, now_ms, backoff_ms)?;
        // Backoff belongs to the target, even if the head is edited or withdrawn.
        tx.execute(
            "UPDATE target_health SET queue_retry_ms=MAX(queue_retry_ms,?2) WHERE mailbox_id=?1",
            params![mailbox, now_ms.saturating_add(backoff_ms)],
        )?;
        if let Some(state) = session_state {
            tx_set_session_state(&tx, &mailbox, state, now_ms)?;
        }
        if let Some(kind) = failure_kind {
            ensure!(!inject, "injected fault before failure accounting");
            tx_record_failure(&tx, &mailbox, kind, evidence)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Invariant (5): Record `TransportAccepted` (explicitly distinct from `VerifiedStarted`).
    pub fn mark_transport_accepted(
        &mut self,
        batch_id: &str,
        turn_id: Option<&str>,
        evidence: &str,
        now_ms: i64,
    ) -> Result<()> {
        let open = self.open_batch(batch_id)?;
        let stage = open.stage.as_str();
        if stage == "transport_accepted" && open.repeats(turn_id) {
            return Ok(());
        }
        if !matches!(stage, "queued" | "dispatching") {
            bail!("cannot settle batch {batch_id} from {stage}");
        }
        let to = "transport_accepted";
        let Open { tx, mailbox, .. } = &open;
        tx.execute(
            "UPDATE batches
             SET stage = 'transport_accepted',
                 attempts = attempts + 1,
                 turn_id = COALESCE(?2, turn_id),
                 updated_at_ms = ?3
             WHERE batch_id = ?1",
            params![batch_id, turn_id, now_ms],
        )?;
        record_transition(tx, batch_id, mailbox, Some(stage), to, evidence, now_ms)?;
        open.tx.commit()?;
        Ok(())
    }

    /// Invariant (5): Upgrade to `VerifiedStarted` and reset consecutive uncertain counter.
    pub fn mark_verified_started(
        &mut self,
        batch_id: &str,
        turn_id: Option<&str>,
        evidence: &str,
        now_ms: i64,
    ) -> Result<()> {
        let open = self.open_batch(batch_id)?;
        let mut stage = open.stage.as_str();
        if stage == "verified_started" && open.repeats(turn_id) {
            return Ok(());
        }
        let accepted = "transport_accepted";
        if stage == accepted && !receipt_matches(turn_id, open.turn_id.as_deref(), batch_id) {
            bail!("conflicting start receipt for batch {batch_id}");
        }
        if !matches!(stage, "queued" | "dispatching" | "transport_accepted") {
            bail!("cannot settle batch {batch_id} from {stage}");
        }
        let Open { tx, mailbox, .. } = &open;
        if stage == "queued" {
            let inline = "transport accepted inline before start verification";
            record_transition(tx, batch_id, mailbox, Some(stage), accepted, inline, now_ms)?;
            stage = accepted;
        }
        tx.execute(
            "UPDATE batches
             SET stage = 'verified_started',
                 turn_id = COALESCE(?2, turn_id),
                 updated_at_ms = ?3
             WHERE batch_id = ?1",
            params![batch_id, turn_id, now_ms],
        )?;
        let to = "verified_started";
        record_transition(tx, batch_id, mailbox, Some(stage), to, evidence, now_ms)?;
        tx.execute(
            "UPDATE processed_digests SET disposition = 'verified_started' WHERE batch_id = ?1",
            [batch_id],
        )?;
        // A late confirmation of an older batch never lifts or rewrites a session park.
        tx.execute(
            "UPDATE target_health
             SET consecutive_uncertain = 0,
                 consecutive_failures = 0,
                 updated_at_ms = ?2
             WHERE mailbox_id = ?1",
            params![mailbox, now_ms],
        )?;
        tx_set_session_state(tx, mailbox, "ok", now_ms)?;
        open.tx.commit()?;
        Ok(())
    }

    /// Invariant (5) & (6): Settle a batch as `DeliveryUncertain` and trip `Halted` if consecutive
    /// uncertain count reaches `circuit_breaker_threshold` (default 3). Returns `true` if halted.
    /// The failed-attempt count and session state are updated in the same transaction.
    pub fn mark_delivery_uncertain(
        &mut self,
        batch_id: &str,
        evidence: &str,
        circuit_breaker_threshold: u32,
        now_ms: i64,
    ) -> Result<bool> {
        self.settle_delivery_uncertain(batch_id, evidence, Some(circuit_breaker_threshold), now_ms)
    }

    /// Retain the reserved slot and require explicit operator recovery for an ambiguous send.
    pub(crate) fn halt_uncertain_dispatch(&mut self, batch_id: &str, evidence: &str, now_ms: i64) -> Result<()> {
        self.settle_delivery_uncertain(batch_id, evidence, None, now_ms)?;
        Ok(())
    }

    pub(crate) fn refresh_transport_accepted_wait(&mut self, batch_id: &str, now_ms: i64) -> Result<()> {
        let tx = self.open_batch(batch_id)?.tx;
        tx.execute(
            "UPDATE batches
             SET updated_at_ms = ?2
             WHERE batch_id = ?1 AND stage = 'transport_accepted'",
            params![batch_id, now_ms],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn settle_delivery_uncertain(
        &mut self,
        batch_id: &str,
        evidence: &str,
        circuit_breaker_threshold: Option<u32>,
        now_ms: i64,
    ) -> Result<bool> {
        let inject = std::mem::take(&mut self.fault_before_failure_accounting);
        let Open { tx, mailbox, stage, .. } = self.open_batch(batch_id)?;
        if !matches!(stage.as_str(), "queued" | "dispatching" | "transport_accepted") {
            bail!("cannot settle batch {batch_id} from {stage}");
        }
        validate_safe_id(&mailbox)?;
        tx.execute(
            "UPDATE batches
             SET stage = 'delivery_uncertain',
                 updated_at_ms = ?2
             WHERE batch_id = ?1",
            params![batch_id, now_ms],
        )?;
        let to = "delivery_uncertain";
        record_transition(&tx, batch_id, &mailbox, Some(&stage), to, evidence, now_ms)?;
        tx.execute(
            "UPDATE processed_digests SET disposition = 'delivery_uncertain' WHERE batch_id = ?1",
            [batch_id],
        )?;
        let sql = "SELECT consecutive_uncertain FROM target_health WHERE mailbox_id = ?1";
        let prev_uncertain: u32 = scalar(&tx, sql, [&mailbox])?;
        let next_uncertain = prev_uncertain.saturating_add(1);
        let manual_hold = circuit_breaker_threshold.is_none();
        let halted = circuit_breaker_threshold.is_none_or(|threshold| next_uncertain >= threshold);
        let reason = match circuit_breaker_threshold {
            None => Some(format!("ambiguous delivery for {batch_id}; reconcile before manual unhalt")),
            Some(threshold) if halted => Some(format!(
                "reached {next_uncertain} consecutive DeliveryUncertain outcomes (threshold {threshold})"
            )),
            Some(_) => None,
        };
        tx.execute(
            "UPDATE target_health
             SET consecutive_uncertain = ?2,
                 halted = CASE WHEN ?3 THEN 1 ELSE halted END,
                 halted_at_ms = CASE WHEN ?3 AND halted = 0 THEN ?4 ELSE halted_at_ms END,
                 manual_dispatch_hold = CASE WHEN ?6 THEN 1 ELSE manual_dispatch_hold END,
                 halt_reason = CASE WHEN session_state IN ('not_found', 'archived') THEN halt_reason
                                    WHEN ?6 THEN ?5
                                    WHEN manual_dispatch_hold != 0 THEN halt_reason
                                    ELSE COALESCE(?5, halt_reason) END,
                 updated_at_ms = ?4
             WHERE mailbox_id = ?1",
            params![mailbox, next_uncertain, halted, now_ms, reason, manual_hold],
        )?;
        ensure!(!inject, "injected fault before failure accounting");
        tx_record_failure(&tx, &mailbox, "delivery_uncertain", evidence)?;
        tx_set_session_state(&tx, &mailbox, "unknown", now_ms)?;
        tx.commit()?;
        if halted {
            let payload = serde_json::json!({
                "mailbox_id": mailbox, "kind": "circuit_breaker_halted", "consecutive_uncertain": next_uncertain,
                "last_batch_id": batch_id, "evidence": evidence, "timestamp_ms": now_ms,
            });
            let name = format!("ALERT-{mailbox}-circuit-halted.json");
            let _ = self.write_json("alerts", name, &payload);
        }
        Ok(halted)
    }

    /// Invariant (6): Manual `unhalt <target>` with optional `--dry-run` and automatic state backup.
    pub fn manual_unhalt(&mut self, mailbox_id: &str, dry_run: bool, now_ms: i64) -> Result<UnhaltOutcome> {
        self.verify_ledger_file()?;
        validate_safe_id(mailbox_id)?;
        let tx = self.guarded(mailbox_id)?;
        let row: Option<(bool, u32, Option<String>)> = tx
            .query_row(
                "SELECT halted, consecutive_uncertain, halt_reason
                 FROM target_health WHERE mailbox_id = ?1",
                [mailbox_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((was_halted, prev_uncertain, prev_reason)) = row else {
            bail!("unknown mailbox target '{mailbox_id}'");
        };
        let mut outcome = UnhaltOutcome {
            mailbox_id: mailbox_id.to_string(),
            was_halted,
            previous_consecutive_uncertain: prev_uncertain,
            dry_run,
            backup_path: None,
        };
        if dry_run {
            return Ok(outcome);
        }
        let snapshot = serde_json::json!({
            "mailbox_id": mailbox_id, "was_halted": was_halted, "previous_consecutive_uncertain": prev_uncertain,
            "previous_halt_reason": prev_reason, "timestamp_ms": now_ms,
        });
        let name = format!("unhalt-{mailbox_id}-{now_ms}.json");
        outcome.backup_path = Some(self.write_json("backups", name, &snapshot)?);
        tx.execute(
            "UPDATE target_health
             SET halted = 0,
                 manual_dispatch_hold = 0,
                 consecutive_uncertain = 0,
                 consecutive_failures = 0,
                 session_state = 'unknown',
                 session_state_since_ms = ?2,
                 halted_at_ms = NULL,
                 halt_reason = NULL,
                 updated_at_ms = ?2
             WHERE mailbox_id = ?1",
            params![mailbox_id, now_ms],
        )?;
        tx.commit()?;
        Ok(outcome)
    }

    /// Invariant (6): Auto-recover from `Halted` (and reset `consecutive_uncertain` to 0) when external
    /// observation proves the target session advanced to a new turn marker!
    pub fn record_external_turn_progress(
        &mut self,
        mailbox_id: &str,
        new_marker: &str,
        now_ms: i64,
    ) -> Result<bool> {
        validate_safe_id(mailbox_id)?;
        if new_marker.trim().is_empty() {
            return Ok(false);
        }
        self.ensure_target_row(mailbox_id, now_ms)?;
        let tx = self.guarded(mailbox_id)?;
        // A session park (not_found / archived) is lifted only by `unhalt` or a new session id:
        // a progress marker may come from that session's history and proves nothing.
        let (known, parked, recovered): (bool, bool, bool) = tx.query_row(
            "SELECT last_progress_marker IS ?2,
                    session_state IN ('not_found', 'archived') OR manual_dispatch_hold != 0,
                    halted != 0 OR consecutive_uncertain > 0
             FROM target_health WHERE mailbox_id = ?1",
            [mailbox_id, new_marker],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        if known {
            return Ok(false);
        }
        if parked {
            tx.execute(
                "UPDATE target_health SET last_progress_marker = ?2 WHERE mailbox_id = ?1",
                [mailbox_id, new_marker],
            )?;
            tx.commit()?;
            return Ok(false);
        }
        tx.execute(
            "UPDATE target_health
             SET last_progress_marker = ?2,
                 consecutive_uncertain = 0,
                 halted = 0,
                 halted_at_ms = NULL,
                 halt_reason = NULL,
                 updated_at_ms = ?3
             WHERE mailbox_id = ?1",
            params![mailbox_id, new_marker, now_ms],
        )?;
        tx.commit()?;
        Ok(recovered)
    }
}
