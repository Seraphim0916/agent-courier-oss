//! Failure accounting, session parks, and operator alert events.
use super::schema::*;
use super::CourierLedger;
use crate::fs_sec::validate_safe_id;
use anyhow::{ensure, Result};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};

/// Delivery-health inputs used to decide which operator alerts are currently active.
#[derive(Debug, Clone, Default)]
pub struct AlertInputs {
    pub consecutive_failures: u32,
    pub session_state: String,
    pub session_state_since_ms: Option<i64>,
    pub halted: bool,
    pub last_scan_status: String,
    /// Category of the last failed attempt (`proven_not_sent`, `delivery_uncertain`, ...).
    pub last_failure_kind: Option<String>,
    /// Raw adapter diagnostics; private, never written to an external alert directory.
    pub last_failure_evidence: Option<String>,
    pub oldest_open_batch: Option<(String, i64)>,
    /// Most recent `delivery_uncertain` batches (terminal: never re-sent) with their file names.
    pub recent_uncertain: Vec<(String, Vec<String>)>,
}

/// One deduplicated operator alert event keyed by `(mailbox_id, kind)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlertEventRecord {
    pub mailbox_id: String,
    pub kind: String,
    pub first_at_ms: i64,
    pub last_emitted_ms: Option<i64>,
    pub emit_count: u32,
    pub resolved_at_ms: Option<i64>,
    /// A notice staged before its file was written: `(tag, file name, body, destination)`.
    /// Re-written with the same name and bytes after a crash when the destination is unchanged;
    /// `destination` records the exposure the body was rendered for (`private` / `external:<dir>`).
    pub pending: Option<(String, String, String, Option<String>)>,
}

impl CourierLedger {
    /// Fault injection for crash-consistency tests: the next failure-accounting write fails as
    /// if the process stopped right before persisting it (its transaction rolls back).
    #[doc(hidden)]
    pub fn debug_inject_fault_before_failure_accounting(&mut self) {
        self.fault_before_failure_accounting = true;
    }

    /// Count one attempt that did not prove delivery (busy defers are not failures).
    pub fn record_delivery_failure(
        &mut self,
        mailbox_id: &str,
        kind: &str,
        evidence: &str,
        now_ms: i64,
    ) -> Result<u32> {
        self.ensure_target_row(mailbox_id, now_ms)?;
        let inject = std::mem::take(&mut self.fault_before_failure_accounting);
        let tx = self.guarded(mailbox_id)?;
        ensure!(!inject, "injected fault before failure accounting");
        tx_record_failure(&tx, mailbox_id, kind, evidence)?;
        let sql = "SELECT consecutive_failures FROM target_health WHERE mailbox_id = ?1";
        let n = scalar(&tx, sql, [mailbox_id])?;
        tx.commit()?;
        Ok(n)
    }

    /// Record the last observed session state; `session_state_since_ms` only moves on change.
    /// Does not overwrite a session park.
    pub fn set_session_state(&mut self, mailbox_id: &str, state: &str, now_ms: i64) -> Result<()> {
        self.ensure_target_row(mailbox_id, now_ms)?;
        let tx = self.guarded(mailbox_id)?;
        tx_set_session_state(&tx, mailbox_id, state, now_ms)?;
        tx.commit()?;
        Ok(())
    }

    /// Park a target whose session cannot exist as configured (`not_found` / `archived`): the
    /// batch stays `Queued` for redelivery, the target is halted, nothing is charged, and the
    /// failed attempt is counted, all in one transaction.
    pub fn park_session_invalid(
        &mut self,
        mailbox_id: &str,
        batch_id: &str,
        state: &str,
        evidence: &str,
        now_ms: i64,
    ) -> Result<()> {
        let inject = std::mem::take(&mut self.fault_before_failure_accounting);
        let tx = self.guarded(mailbox_id)?;
        let cur_stage: String = scalar(
            &tx,
            "SELECT stage FROM batches WHERE batch_id = ?1 AND mailbox_id = ?2",
            [batch_id, mailbox_id],
        )?;
        requeue(&tx, batch_id, mailbox_id, &cur_stage, evidence, now_ms, 0)?;
        tx.execute(
            "UPDATE target_health
             SET session_state_since_ms = CASE WHEN session_state = ?3
                                               THEN COALESCE(session_state_since_ms, ?2)
                                               ELSE ?2 END,
                 session_state = ?3,
                 halted = 1,
                 halted_at_ms = COALESCE(halted_at_ms, ?2),
                 halt_reason = ?4,
                 updated_at_ms = ?2
             WHERE mailbox_id = ?1",
            params![mailbox_id, now_ms, state, format!("session {state}: {}", truncate_chars(evidence, 300))],
        )?;
        ensure!(!inject, "injected fault before failure accounting");
        tx_record_failure(&tx, mailbox_id, &format!("session_{state}"), evidence)?;
        tx.commit()?;
        Ok(())
    }

    /// After a config reload changed the target's session identifier, drop a session-invalid park.
    pub fn clear_session_park(&mut self, mailbox_id: &str, now_ms: i64) -> Result<bool> {
        validate_safe_id(mailbox_id)?;
        let changed = self.write(
            mailbox_id,
            "UPDATE target_health
             SET halted = 0, halted_at_ms = NULL, halt_reason = NULL,
                 consecutive_failures = 0, session_state = 'unknown',
                 session_state_since_ms = ?2, updated_at_ms = ?2
             WHERE mailbox_id = ?1 AND manual_dispatch_hold = 0
               AND session_state IN ('not_found', 'archived')",
            params![mailbox_id, now_ms],
        )?;
        Ok(changed > 0)
    }

    pub fn alert_inputs(&self, mailbox_id: &str) -> Result<AlertInputs> {
        let _guard = self.guarded(mailbox_id)?;
        let mut inputs = self
            .conn
            .query_row(
                "SELECT consecutive_failures, session_state, session_state_since_ms, halted,
                        last_scan_status, last_failure_evidence, last_failure_kind
                 FROM target_health WHERE mailbox_id = ?1",
                [mailbox_id],
                |r| {
                    Ok(AlertInputs {
                        consecutive_failures: r.get(0)?,
                        session_state: r.get(1)?,
                        session_state_since_ms: r.get(2)?,
                        halted: r.get(3)?,
                        last_scan_status: r.get(4)?,
                        last_failure_evidence: r.get(5)?,
                        last_failure_kind: r.get(6)?,
                        ..Default::default()
                    })
                },
            )
            .optional()?
            .unwrap_or_default();
        inputs.oldest_open_batch = self
            .conn
            .query_row(
                "SELECT batch_id, created_at_ms FROM batches
                 WHERE mailbox_id = ?1 AND stage IN ('queued', 'transport_accepted')
                 ORDER BY created_at_ms ASC LIMIT 1",
                params![mailbox_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let mut stmt = self.conn.prepare(
            "SELECT batch_id, files_json FROM batches
             WHERE mailbox_id = ?1 AND stage = 'delivery_uncertain'
             ORDER BY updated_at_ms DESC LIMIT 5",
        )?;
        let rows = stmt.query_map([mailbox_id], |r| {
            let names = files_column(r, 1)?.into_iter().map(|f| f.name).collect();
            Ok((r.get(0)?, names))
        })?;
        inputs.recent_uncertain = rows.collect::<rusqlite::Result<_>>()?;
        Ok(inputs)
    }

    pub fn alert_event(&self, mailbox_id: &str, kind: &str) -> Result<Option<AlertEventRecord>> {
        let _guard = self.guarded(mailbox_id)?;
        Ok(self
            .conn
            .query_row(
                "SELECT mailbox_id, kind, first_at_ms, last_emitted_ms, emit_count, resolved_at_ms,
                        pending_tag, pending_name, pending_body, pending_dest
                 FROM alert_events WHERE mailbox_id = ?1 AND kind = ?2",
                params![mailbox_id, kind],
                row_to_alert_event,
            )
            .optional()?)
    }

    /// Open (or re-open after resolution) an alert event; existing active events are untouched.
    /// A re-opened event keeps `last_emitted_ms`, so a flapping condition cannot bypass the
    /// remind window by resolving and recurring.
    pub fn open_alert_event(&mut self, mailbox_id: &str, kind: &str, now_ms: i64) -> Result<()> {
        self.write(
            mailbox_id,
            "INSERT INTO alert_events (mailbox_id, kind, first_at_ms, last_emitted_ms, emit_count, resolved_at_ms)
             VALUES (?1, ?2, ?3, NULL, 0, NULL)
             ON CONFLICT(mailbox_id, kind) DO UPDATE SET
                first_at_ms = CASE WHEN resolved_at_ms IS NULL THEN first_at_ms ELSE excluded.first_at_ms END,
                emit_count = CASE WHEN resolved_at_ms IS NULL THEN emit_count ELSE 0 END,
                resolved_at_ms = NULL",
            params![mailbox_id, kind, now_ms],
        )?;
        Ok(())
    }

    /// Persist a notice (stable name + exact bytes + the destination it was rendered for)
    /// before its file is written.
    pub fn stage_alert_notice(
        &mut self,
        mailbox_id: &str,
        kind: &str,
        tag: &str,
        name: &str,
        body: &str,
        dest: &str,
    ) -> Result<()> {
        self.write(
            mailbox_id,
            "UPDATE alert_events
             SET pending_tag = ?3, pending_name = ?4, pending_body = ?5, pending_dest = ?6
             WHERE mailbox_id = ?1 AND kind = ?2",
            params![mailbox_id, kind, tag, name, body, dest],
        )?;
        Ok(())
    }

    /// Record that the staged notice file now exists: an `ALERT` counts as emitted, a
    /// `RESOLVED` closes the event. Clears the staged notice in the same statement.
    pub fn finalize_alert_notice(&mut self, mailbox_id: &str, kind: &str, now_ms: i64) -> Result<()> {
        self.write(
            mailbox_id,
            "UPDATE alert_events
             SET emit_count = CASE WHEN pending_tag = 'ALERT' THEN emit_count + 1 ELSE emit_count END,
                 last_emitted_ms = CASE WHEN pending_tag = 'ALERT' THEN ?3 ELSE last_emitted_ms END,
                 resolved_at_ms = CASE WHEN pending_tag = 'RESOLVED' THEN ?3 ELSE resolved_at_ms END,
                 pending_tag = NULL, pending_name = NULL, pending_body = NULL, pending_dest = NULL
             WHERE mailbox_id = ?1 AND kind = ?2 AND pending_tag IS NOT NULL",
            params![mailbox_id, kind, now_ms],
        )?;
        Ok(())
    }

    pub fn resolve_alert_event(&mut self, mailbox_id: &str, kind: &str, now_ms: i64) -> Result<()> {
        self.write(
            mailbox_id,
            "UPDATE alert_events SET resolved_at_ms = ?3
             WHERE mailbox_id = ?1 AND kind = ?2 AND resolved_at_ms IS NULL",
            params![mailbox_id, kind, now_ms],
        )?;
        Ok(())
    }
}

fn row_to_alert_event(r: &rusqlite::Row<'_>) -> rusqlite::Result<AlertEventRecord> {
    let staged = (r.get(6)?, r.get(7)?, r.get(8)?);
    let dest: Option<String> = r.get(9)?;
    Ok(AlertEventRecord {
        mailbox_id: r.get(0)?,
        kind: r.get(1)?,
        first_at_ms: r.get(2)?,
        last_emitted_ms: r.get(3)?,
        emit_count: r.get(4)?,
        resolved_at_ms: r.get(5)?,
        pending: match staged {
            (Some(t), Some(n), Some(b)) => Some((t, n, b, dest)),
            _ => None,
        },
    })
}
