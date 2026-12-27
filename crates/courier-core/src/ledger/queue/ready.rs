//! List ready batches and recheck the head before a send slot is reserved.
use super::*;
use crate::fs_sec::{hash_and_preview_nofollow, platform_file_flags, MACOS_SF_DATALESS};
use crate::CourierConfig;
use rusqlite::OptionalExtension;

pub(in crate::ledger) fn ready(db: &Connection, mailbox: &str, now: i64) -> Result<Vec<PendingBatchRow>> {
    // Acceptance has no start witness yet. No other filename or tier
    // in this mailbox can cross this boundary, even during the grace window.
    let fenced: bool = scalar(
        db,
        "SELECT EXISTS(SELECT 1 FROM target_health WHERE mailbox_id=?1 AND queue_retry_ms>?2)
             OR EXISTS(SELECT 1 FROM batches WHERE mailbox_id=?1
                       AND stage IN ('dispatching','transport_accepted'))",
        params![mailbox, now],
    )?;
    if fenced {
        return Ok(vec![]);
    }
    let mut tiers = [Vec::new(), Vec::new()];
    let mut held = [false; 2];
    for batch in queued(db, mailbox)? {
        // A mixed batch owns a FIFO position in both tiers. If its
        // urgent head must wait, later normal mail cannot pass its sibling.
        let mut present = [false; 2];
        for file in &batch.row.files {
            present[tier(&file.name)] = true;
        }
        if batch.slot.retry > now || (0..2).any(|i| present[i] && held[i]) {
            for i in 0..2 {
                held[i] |= present[i];
            }
        } else {
            tiers[usize::from(!present[0])].push(batch.row);
        }
    }
    Ok(tiers.into_iter().flatten().collect())
}

impl PendingBatchRow {
    pub(crate) fn carries_urgent(&self) -> bool {
        self.files.iter().any(|f| tier(&f.name) == 0)
    }
}

impl CourierLedger {
    /// A timer is only a wake hint. Use the existing selection logic at the
    /// earliest possible release, without reserving or mutating anything.
    pub(crate) fn urgent_retry_at(&self, id: &str, sampled: i64, config: &CourierConfig) -> Result<Option<i64>> {
        let _guard = self.guarded(id)?;
        // The Nth newest charge expires exactly when the rolling count
        // becomes less than N, even if the limit was recently lowered.
        let offset = i64::try_from(config.rate_limit_max_sends.saturating_sub(1))?;
        let clocks: Option<(i64, Option<i64>, Option<i64>)> = self
            .conn
            .query_row(
                "SELECT queue_retry_ms,
                    (SELECT MAX(sent_at_ms) FROM rate_events WHERE mailbox_id=?1),
                    (SELECT sent_at_ms FROM rate_events WHERE mailbox_id=?1
                        ORDER BY sent_at_ms DESC LIMIT 1 OFFSET ?2)
               FROM target_health WHERE mailbox_id=?1 AND halted=0 AND manual_dispatch_hold=0
                AND EXISTS(SELECT 1 FROM batches WHERE mailbox_id=?1 AND stage='queued')",
                params![id, offset],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((mut release, last, cap)) = clocks else {
            return Ok(None);
        };
        if let Some(last) = last {
            release = release.max(last.saturating_add(i64::try_from(config.min_send_interval_ms)?));
        }
        if let Some(full) = cap {
            let window = i64::try_from(config.rate_limit_window_secs)?.saturating_mul(1000);
            release = release.max(full.saturating_add(window));
        }
        // Never spin on an already eligible head. A normal poll revisits
        // longer delays. Uncertain or outstanding starts remain fenced.
        let horizon = i64::try_from(config.poll_interval_ms.max(50))?;
        if release <= sampled || release > sampled.saturating_add(horizon) {
            return Ok(None);
        }
        Ok(ready(&self.conn, id, release)?.first().is_some_and(PendingBatchRow::carries_urgent).then_some(release))
    }
}

// Recheck the selected head, rate and scanner security boundary under the
// same SQLite writer lock as the reservation. A race costs a tick, never a send.
pub(in crate::ledger) fn claim_valid(
    db: &Connection,
    mailbox: &str,
    batch: &PendingBatchRow,
    now: i64,
    config: &CourierConfig,
    inbox: &Path,
) -> Result<bool> {
    if !ready(db, mailbox, now)?.first().is_some_and(|b| b.batch_id == batch.batch_id && b.files == batch.files) {
        return Ok(false);
    }
    let cutoff = now.saturating_sub((config.rate_limit_window_secs as i64).saturating_mul(1000));
    let (used, last): (i64, Option<i64>) = db.query_row(
        "SELECT COUNT(*) FILTER (WHERE sent_at_ms>?2), MAX(sent_at_ms)
         FROM rate_events WHERE mailbox_id=?1",
        params![mailbox, cutoff],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if used as usize >= config.rate_limit_max_sends
        || (config.min_send_interval_ms > 0
            && last.is_some_and(|t| now.saturating_sub(t) < config.min_send_interval_ms as i64))
    {
        return Ok(false);
    }
    Ok(batch.files.iter().all(|item| {
        let unchanged = |meta: std::fs::Metadata| {
            meta.is_file()
                && meta.len() != 0
                && platform_file_flags(&meta) & MACOS_SF_DATALESS == 0
                && hash_and_preview_nofollow(&item.path, &meta, config.permission_policy, 0)
                    .is_ok_and(|(digest, _, _)| digest == item.sha256)
        };
        item.path == inbox.join(&item.name)
            && item.path.parent() == Some(inbox)
            && std::fs::symlink_metadata(&item.path).is_ok_and(unchanged)
    }))
}
