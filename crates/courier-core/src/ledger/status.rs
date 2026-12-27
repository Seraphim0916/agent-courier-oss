//! Read mailbox history and health snapshots from the ledger.
use super::membership;
use super::schema::*;
use super::{CourierLedger, StageTransitionRecord, TargetHealthSnapshot};
use anyhow::Result;
use rusqlite::params;

impl CourierLedger {
    pub fn transitions_for_mailbox(&self, mailbox_id: &str) -> Result<Vec<StageTransitionRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, batch_id, mailbox_id, from_stage, to_stage, evidence, transitioned_at_ms
             FROM stage_transitions
             WHERE mailbox_id = ?1
             ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![mailbox_id], |r| {
            let from_opt: Option<String> = r.get(3)?;
            let to_s: String = r.get(4)?;
            Ok(StageTransitionRecord {
                id: r.get(0)?,
                batch_id: r.get(1)?,
                mailbox_id: r.get(2)?,
                from_stage: from_opt.as_deref().map(str_to_stage),
                to_stage: str_to_stage(&to_s),
                evidence: r.get(5)?,
                transitioned_at_ms: r.get(6)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Whether this version of the file, or a newer one, is on record.
    pub fn known_version(&self, mailbox_id: &str, name: &str, mtime_ms: i64) -> Result<bool> {
        scalar(
            &self.conn,
            "SELECT EXISTS(SELECT 1 FROM seen_files
                WHERE mailbox_id = ?1 AND filename = ?2 AND mtime_ns >= ?3)",
            params![mailbox_id, name, mtime_ms.saturating_mul(1_000_000)],
        )
    }

    pub fn seen_file_count(&self, mailbox_id: &str) -> Result<usize> {
        let sql = "SELECT COUNT(*) FROM seen_files WHERE mailbox_id = ?1";
        Ok(scalar::<i64>(&self.conn, sql, [mailbox_id])? as usize)
    }

    /// Snapshot status across all known mailboxes.
    pub fn all_target_snapshots(
        &self,
        now_ms: i64,
        window_secs: u64,
        max_sends: usize,
    ) -> Result<Vec<TargetHealthSnapshot>> {
        let tx = membership::transaction(&self.conn, true)?;
        let cutoff_ms = now_ms.saturating_sub((window_secs as i64).saturating_mul(1_000));
        let mut stmt = tx.prepare(
            "SELECT mailbox_id, consecutive_uncertain, halted, halted_at_ms, halt_reason,
                    skipped_private_total, skipped_ack_total, unavailable_scan_total,
                    last_scan_status, last_progress_marker, updated_at_ms, consecutive_failures, session_state,
                    (SELECT COUNT(*) FROM rate_events WHERE mailbox_id=h.mailbox_id AND sent_at_ms>?1),
                    (SELECT COUNT(*) FROM seen_files WHERE mailbox_id=h.mailbox_id),
                    (SELECT COUNT(*) FROM batches WHERE mailbox_id=h.mailbox_id AND stage='queued'),
                    (SELECT COUNT(*) FROM batches WHERE mailbox_id=h.mailbox_id AND stage='transport_accepted')
             FROM target_health h ORDER BY mailbox_id",
        )?;
        let mut rows = stmt.query([cutoff_ms])?;
        let mut snapshots = Vec::new();
        while let Some(r) = rows.next()? {
            let mailbox_id: String = r.get(0)?;
            let held = membership::held(&tx, &mailbox_id)?;
            let halted = r.get::<_, i64>(2)? != 0;
            let halt_reason = r.get(4)?;
            let rate_used = r.get::<_, i64>(13)? as usize;
            snapshots.push(TargetHealthSnapshot {
                mailbox_id,
                consecutive_uncertain: r.get(1)?,
                halted: halted || held,
                halted_at_ms: r.get(3)?,
                halt_reason: if held { Some(membership::HOLD.into()) } else { halt_reason },
                skipped_private_total: r.get::<_, i64>(5)? as u64,
                skipped_ack_total: r.get::<_, i64>(6)? as u64,
                unavailable_scan_total: r.get::<_, i64>(7)? as u64,
                last_scan_status: r.get(8)?,
                last_progress_marker: r.get(9)?,
                updated_at_ms: r.get(10)?,
                consecutive_failures: r.get(11)?,
                session_state: r.get(12)?,
                rate_used_in_window: rate_used,
                rate_max_in_window: max_sends,
                rate_limited: rate_used >= max_sends,
                baseline_file_count: r.get::<_, i64>(14)? as usize,
                queued_batches: r.get::<_, i64>(15)? as usize,
                pending_confirm_batches: r.get::<_, i64>(16)? as usize,
            });
        }
        Ok(snapshots)
    }
}
