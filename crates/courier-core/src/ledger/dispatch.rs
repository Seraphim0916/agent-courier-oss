//! Freeze batches, reserve send slots, and list work ready to deliver.
use super::membership;
use super::queue;
use super::schema::*;
use super::{CourierLedger, PendingBatchRow, RateLimitDecision};
use crate::batcher::FrozenBatchPlan;
use crate::fs_sec::validate_safe_id;
use crate::DeliveryStage;
use anyhow::{bail, Result};
use rusqlite::{params, Connection};
use std::path::Path;

const CHARGE: &str = "INSERT INTO rate_events (mailbox_id, batch_id, sent_at_ms) VALUES (?1, ?2, ?3)";

impl CourierLedger {
    pub fn enqueue_frozen_batch(&mut self, plan: &FrozenBatchPlan, now_ms: i64) -> Result<bool> {
        validate_safe_id(&plan.mailbox_id)?;
        // Legacy callers may still be appending overlapping plans. Audit
        // now but delay reconstruction until the next consumer or open.
        let tx = membership::transaction(&self.conn, false)?;
        membership::require(&tx, &plan.mailbox_id)?;
        let inserted = Self::insert_frozen(&tx, plan, now_ms)?;
        tx.commit()?;
        Ok(inserted)
    }

    pub(in crate::ledger) fn insert_frozen(tx: &Connection, plan: &FrozenBatchPlan, now_ms: i64) -> Result<bool> {
        anyhow::ensure!(
            membership::digest(&plan.batch_id) && membership::valid_files(&plan.files, Some(&plan.inbox_dir)),
            membership::HOLD
        );
        let files_json = serde_json::to_string(&plan.files)?;
        let inserted = tx.execute(
            "INSERT INTO batches (
                batch_id, mailbox_id, stage, pointer_text, manifest_path,
                files_json, attempts, next_retry_at_ms, turn_id, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, 'queued', ?3, ?4, ?5, 0, ?6, NULL, ?6, ?6)
             ON CONFLICT(batch_id) DO NOTHING",
            params![
                plan.batch_id,
                plan.mailbox_id,
                plan.pointer_text,
                plan.manifest_path.to_string_lossy().as_ref(),
                files_json,
                now_ms
            ],
        )?;
        if inserted == 0 {
            return Ok(false);
        }
        let evidence = "batch frozen and queued";
        record_transition(tx, &plan.batch_id, &plan.mailbox_id, None, "queued", evidence, now_ms)?;
        for item in &plan.files {
            tx.execute(
                "INSERT INTO seen_files (mailbox_id, filename, sha256, size, mtime_ns, first_seen_ms, last_notified_ms, disposition)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, 'queued')
                 ON CONFLICT(mailbox_id, filename) DO UPDATE SET
                    sha256 = excluded.sha256,
                    size = excluded.size,
                    mtime_ns = excluded.mtime_ns,
                    last_notified_ms = excluded.last_notified_ms,
                    disposition = 'queued'",
                params![plan.mailbox_id, item.name, item.sha256, item.size as i64, item.mtime_ns, now_ms],
            )?;
            let bound = tx.execute(
                "INSERT INTO processed_digests (mailbox_id, filename, sha256, disposition, batch_id, recorded_at_ms)
                 VALUES (?1, ?2, ?3, 'batched', ?4, ?5)
                 ON CONFLICT(mailbox_id,filename,sha256) DO UPDATE SET
                    disposition='batched', batch_id=excluded.batch_id, recorded_at_ms=excluded.recorded_at_ms
                 WHERE processed_digests.disposition='superseded'",
                params![plan.mailbox_id, item.name, item.sha256, plan.batch_id, now_ms],
            )?;
            if bound != 1 && !queue::is_return(tx, &plan.mailbox_id, &item.name, &item.sha256)? {
                bail!("digest already owned by a different batch");
            }
            // The first digest binding remains intact when a later occurrence
            // returns to an older version. Settlement is by unique batch ID.
            tx.execute(
                "INSERT INTO queue_occurrences(mailbox_id,filename,sha256,batch_id,recorded_at_ms)
                VALUES (?1,?2,?3,?4,?5)",
                params![plan.mailbox_id, item.name, item.sha256, plan.batch_id, now_ms],
            )?;
        }
        Ok(true)
    }

    /// Fetch queued batches eligible for dispatch at `now_ms`.
    pub fn next_ready_batches(&self, mailbox_id: &str, now_ms: i64) -> Result<Vec<PendingBatchRow>> {
        let tx = self.guarded(mailbox_id)?;
        let rows = queue::ready(&tx, mailbox_id, now_ms)?;
        tx.commit()?;
        Ok(rows)
    }

    /// Only one recorded acceptance for this exact pending batch may anchor a
    /// delayed receipt. Creation time is a rejection bound, never a receipt.
    /// On missing, conflicting or impossible history keep the narrower floor.
    pub(crate) fn local_receipt_since_ms(&self, pending: &PendingBatchRow, now_ms: i64) -> Result<i64> {
        let floor = pending.updated_at_ms;
        if floor <= 0 || floor > now_ms {
            return Ok(floor.max(now_ms));
        }
        let mut query = self.conn.prepare(
            "SELECT CASE WHEN COUNT(*) = 1 THEN MAX(
                CASE WHEN t.from_stage IN ('queued','dispatching')
                      AND typeof(t.transitioned_at_ms) = 'integer'
                      AND t.transitioned_at_ms > 0
                      AND t.transitioned_at_ms BETWEEN b.created_at_ms AND ?3
                     THEN t.transitioned_at_ms END
             ) END
             FROM stage_transitions t JOIN batches b
               ON b.batch_id=t.batch_id AND b.mailbox_id=t.mailbox_id
             WHERE t.batch_id=?1 AND t.mailbox_id=?2
               AND b.stage='transport_accepted' AND b.updated_at_ms=?3
               AND t.to_stage='transport_accepted'",
        )?;
        let accepted: Option<i64> =
            query.query_row(params![pending.batch_id, pending.mailbox_id, floor], |row| row.get(0))?;
        Ok(accepted.unwrap_or(floor))
    }

    /// Fetch batches currently in `transport_accepted` awaiting deferred start confirmation.
    pub fn pending_confirm_batches(&self, mailbox_id: &str) -> Result<Vec<PendingBatchRow>> {
        let _guard = self.guarded(mailbox_id)?;
        let mut stmt = self.conn.prepare(
            "SELECT batch_id, pointer_text, manifest_path, files_json, attempts, next_retry_at_ms, turn_id, updated_at_ms
             FROM batches
             WHERE mailbox_id = ?1 AND stage = 'transport_accepted'
             ORDER BY updated_at_ms ASC",
        )?;
        let rows = stmt.query_map([mailbox_id], |r| {
            Ok(PendingBatchRow {
                batch_id: r.get(0)?,
                mailbox_id: mailbox_id.into(),
                stage: DeliveryStage::TransportAccepted,
                pointer_text: r.get(1)?,
                manifest_path: r.get::<_, String>(2)?.into(),
                files: files_column(r, 3)?,
                attempts: r.get(4)?,
                next_retry_at_ms: r.get(5)?,
                turn_id: r.get(6)?,
                updated_at_ms: r.get(7)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Check whether a target is currently halted by the circuit breaker.
    pub fn is_target_halted(&self, mailbox_id: &str) -> Result<bool> {
        let tx = membership::transaction(&self.conn, true)?;
        if membership::held(&tx, mailbox_id)? {
            return Ok(true);
        }
        let sql = "SELECT EXISTS(SELECT 1 FROM target_health WHERE mailbox_id = ?1 AND halted != 0)";
        scalar(&tx, sql, [mailbox_id])
    }

    /// Rolling-window rate limiter and minimum send interval spacing check.
    pub fn check_rate_limit(
        &mut self,
        mailbox_id: &str,
        now_ms: i64,
        window_secs: u64,
        max_sends: usize,
        min_send_interval_ms: u64,
    ) -> Result<RateLimitDecision> {
        self.ensure_target_row(mailbox_id, now_ms)?;
        let tx = self.guarded(mailbox_id)?;
        let cutoff_ms = now_ms.saturating_sub((window_secs as i64).saturating_mul(1_000));
        let sql = "SELECT COUNT(*) FROM rate_events WHERE mailbox_id = ?1 AND sent_at_ms > ?2";
        let used = scalar::<i64>(&tx, sql, params![mailbox_id, cutoff_ms])? as usize;
        let sql = "SELECT rate_limit_warned != 0 FROM target_health WHERE mailbox_id = ?1";
        let warned: bool = scalar(&tx, sql, [mailbox_id])?;
        let throttled = used >= max_sends;
        if warned != throttled {
            tx.execute(
                "UPDATE target_health SET rate_limit_warned = ?3, updated_at_ms = ?2 WHERE mailbox_id = ?1",
                params![mailbox_id, now_ms, throttled],
            )?;
        }
        tx.commit()?;
        if throttled {
            return Ok(RateLimitDecision::Throttled { used, max_sends, emit_single_warning: !warned });
        }
        if min_send_interval_ms > 0 {
            let sql = "SELECT MAX(sent_at_ms) FROM rate_events WHERE mailbox_id = ?1";
            let last_sent: Option<i64> = scalar(&self.conn, sql, [mailbox_id])?;
            let elapsed = last_sent.map_or(i64::MAX, |at| now_ms.saturating_sub(at));
            let min_ms = min_send_interval_ms as i64;
            if elapsed < min_ms {
                let remaining_ms = min_ms.saturating_sub(elapsed);
                return Ok(RateLimitDecision::MinIntervalSpacing { remaining_ms });
            }
        }
        Ok(RateLimitDecision::Allowed { used, max_sends })
    }

    /// Charge one send against the rolling rate window.
    pub fn record_rate_send(&mut self, mailbox_id: &str, batch_id: &str, now_ms: i64) -> Result<()> {
        validate_safe_id(mailbox_id)?;
        self.write(mailbox_id, CHARGE, params![mailbox_id, batch_id, now_ms])?;
        Ok(())
    }

    /// Reserve one rolling-window slot and publish the in-flight stage before transport I/O.
    pub(crate) fn reserve_dispatch(
        &mut self,
        mailbox_id: &str,
        batch: &PendingBatchRow,
        now_ms: i64,
        config: &crate::CourierConfig,
        inbox: &Path,
    ) -> Result<bool> {
        self.verify_ledger_file()?;
        let tx = self.guarded(mailbox_id)?;
        if !queue::claim_valid(&tx, mailbox_id, batch, now_ms, config, inbox)? {
            return Ok(false);
        }
        let batch_id = &batch.batch_id;
        tx.execute(CHARGE, params![mailbox_id, batch_id, now_ms])?;
        let reservation = tx.last_insert_rowid();
        let changed = tx.execute(
            "UPDATE batches SET stage = 'dispatching', rate_reservation_id = ?3, updated_at_ms = ?4
             WHERE batch_id = ?1 AND mailbox_id = ?2 AND stage = 'queued'
               AND EXISTS (SELECT 1 FROM target_health WHERE mailbox_id = ?2 AND halted = 0)
               AND NOT EXISTS (SELECT 1 FROM batches WHERE mailbox_id = ?2 AND stage IN ('dispatching','transport_accepted'))",
            params![batch_id, mailbox_id, reservation, now_ms],
        )?;
        if changed != 1 {
            bail!("cannot reserve dispatch for batch {batch_id} in mailbox {mailbox_id}");
        }
        let evidence = "rate slot reserved before transport";
        record_transition(&tx, batch_id, mailbox_id, Some("queued"), "dispatching", evidence, now_ms)?;
        tx.commit()?;
        Ok(true)
    }

    pub(crate) fn interrupted_dispatches(&self, mailbox_id: &str) -> Result<Vec<String>> {
        let _guard = self.guarded(mailbox_id)?;
        let mut stmt = self.conn.prepare(
            "SELECT batch_id FROM batches WHERE mailbox_id = ?1 AND stage = 'dispatching' ORDER BY created_at_ms, batch_id",
        )?;
        let rows = stmt.query_map([mailbox_id], |row| row.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn has_manual_dispatch_hold(&self, mailbox_id: &str) -> Result<bool> {
        let sql = "SELECT manual_dispatch_hold != 0 FROM target_health WHERE mailbox_id = ?1";
        scalar(&self.conn, sql, [mailbox_id])
    }
}
