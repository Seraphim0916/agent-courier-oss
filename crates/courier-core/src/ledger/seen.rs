//! Pin inbox baselines and evaluate scanned files against the ledger.
use super::membership;
use super::queue;
use super::schema::*;
use super::{CourierLedger, ScanEvalInput, MAX_RETAINED_TRANSITIONS_PER_MAILBOX};
use crate::fs_sec::validate_safe_id;
use crate::{BatchFileEntry, FileChangeKind, ScannedFile};
use anyhow::{bail, ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::BTreeMap;
use std::path::Path;

impl CourierLedger {
    pub(crate) fn capture_baseline_for_directory(
        &mut self,
        mailbox_id: &str,
        canonical_inbox_dir: &Path,
        files: &[ScannedFile],
        now_ms: i64,
        snapshot_verified: bool,
    ) -> Result<()> {
        validate_safe_id(mailbox_id)?;
        let inbox_dir =
            canonical_inbox_dir.to_str().context("cannot pin an inbox path that is not valid UTF-8")?;
        let tx = self.guarded(mailbox_id)?;
        if let Some(pinned_dir) = cutover_baseline_directory(&tx, mailbox_id)? {
            if pinned_dir.as_deref() == Some(inbox_dir) {
                bail!("baseline already pinned for {mailbox_id}");
            }
            if !snapshot_verified {
                bail!("cannot rebuild baseline for {mailbox_id}: {}", repin_instructions(mailbox_id));
            }
        }
        ensure!(
            !unsettled_batches(&tx, mailbox_id)?,
            "cannot capture baseline for {mailbox_id}: reconcile unsettled batches first"
        );
        let versions: Vec<_> =
            files.iter().map(|file| (&file.name, &file.sha256, file.size, file.mtime_ns)).collect();
        tx.execute(
            "INSERT INTO cutover_baselines (mailbox_id, captured_at_ms, versions_json, inbox_dir)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(mailbox_id) DO UPDATE SET
                captured_at_ms = excluded.captured_at_ms,
                versions_json = excluded.versions_json,
                inbox_dir = excluded.inbox_dir",
            params![mailbox_id, now_ms, serde_json::to_string(&versions)?, inbox_dir],
        )?;
        for file in files {
            tx.execute(
                "INSERT INTO seen_files (mailbox_id, filename, sha256, size, mtime_ns, first_seen_ms, disposition)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'baseline')
                 ON CONFLICT(mailbox_id, filename) DO UPDATE SET
                   sha256 = excluded.sha256, size = excluded.size, mtime_ns = excluded.mtime_ns,
                   disposition = 'baseline', last_notified_ms = NULL",
                params![mailbox_id, file.name, file.sha256, file.size as i64, file.mtime_ns, now_ms],
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO processed_digests (mailbox_id, filename, sha256, disposition, recorded_at_ms)
                 VALUES (?1, ?2, ?3, 'baseline', ?4)
                 ON CONFLICT(mailbox_id,filename,sha256) DO UPDATE SET
                    disposition='baseline',batch_id=NULL,recorded_at_ms=excluded.recorded_at_ms
                 WHERE processed_digests.disposition='superseded'",
                params![mailbox_id, file.name, file.sha256, now_ms],
            )?;
        }
        tx.execute(
            "INSERT INTO target_health (mailbox_id, baseline_initialized, last_scan_status, updated_at_ms)
             VALUES (?1, 1, 'ok', ?2)
             ON CONFLICT(mailbox_id) DO UPDATE SET
               baseline_initialized = 1, last_scan_status = 'ok', updated_at_ms = excluded.updated_at_ms",
            params![mailbox_id, now_ms],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Mark all currently present eligible files as seen/suppressed (`fast_forward_seen`) without
    /// sending any notifications. Returns `(marked, already_seen)`.
    pub fn fast_forward_seen_for_directory(
        &mut self,
        mailbox_id: &str,
        files: &[ScannedFile],
        dry_run: bool,
        now_ms: i64,
    ) -> Result<(usize, usize)> {
        validate_safe_id(mailbox_id)?;
        let tx = self.guarded(mailbox_id)?;
        let (mut marked, mut already_seen) = (0, 0);
        for file in files {
            let exists: bool = scalar(
                &tx,
                "SELECT EXISTS(SELECT 1 FROM processed_digests
                 WHERE mailbox_id = ?1 AND filename = ?2 AND sha256 = ?3 AND disposition != 'superseded')",
                params![mailbox_id, file.name, file.sha256],
            )?;
            if exists {
                already_seen += 1;
                continue;
            }
            marked += 1;
            if !dry_run {
                suppress(&tx, mailbox_id, file, "fast_forward_seen", now_ms)?;
            }
        }
        if !dry_run {
            tx.execute(
                "INSERT INTO target_health (mailbox_id, baseline_initialized, last_scan_status, updated_at_ms)
                 VALUES (?1, 1, 'ok', ?2)
                 ON CONFLICT(mailbox_id) DO UPDATE SET
                    last_scan_status = 'ok',
                    updated_at_ms = excluded.updated_at_ms",
                params![mailbox_id, now_ms],
            )?;
            tx.commit()?;
        }
        Ok((marked, already_seen))
    }

    pub(crate) fn pinned_baseline_directory(&self, mailbox_id: &str) -> Result<Option<Option<String>>> {
        cutover_baseline_directory(&self.conn, mailbox_id)
    }

    pub(crate) fn has_unsettled_batches(&self, mailbox_id: &str) -> Result<bool> {
        unsettled_batches(&self.conn, mailbox_id)
    }

    pub(crate) fn repin_hint(&self, mailbox_id: &str) -> String {
        repin_instructions(mailbox_id)
    }

    pub(crate) fn require_cutover_baseline(&self, mailbox_id: &str, canonical_inbox_dir: &Path) -> Result<()> {
        match cutover_baseline_directory(&self.conn, mailbox_id)? {
            None => bail!(
                "target '{mailbox_id}' is missing a pinned baseline; run baseline --target {mailbox_id} before delivery (use --snapshot for a non-empty inbox)"
            ),
            Some(None) => bail!(
                "target '{mailbox_id}' has a legacy baseline with no inbox directory identity; {}",
                repin_instructions(mailbox_id)
            ),
            Some(Some(pinned_dir)) if Path::new(&pinned_dir) != canonical_inbox_dir => bail!(
                "target '{mailbox_id}' baseline is pinned to {pinned_dir:?}, configured inbox resolves to {canonical_inbox_dir:?}; {}",
                repin_instructions(mailbox_id)
            ),
            Some(Some(_)) => Ok(()),
        }
    }

    pub fn ensure_target_row(&mut self, mailbox_id: &str, now_ms: i64) -> Result<()> {
        validate_safe_id(mailbox_id)?;
        let tx = membership::transaction(&self.conn, true)?;
        // A held owner already has a health row. Do not prevent the other
        // configured targets from being initialized.
        if !membership::held(&tx, mailbox_id)? {
            ensure_health_row(&tx, mailbox_id, now_ms)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Periodically prune expired rate events and cap historical `stage_transitions` per mailbox.
    pub fn prune_expired_history(&mut self, now_ms: i64, window_secs: u64) -> Result<()> {
        let cutoff_ms = now_ms.saturating_sub((window_secs as i64).saturating_mul(2_000));
        let tx = membership::transaction(&self.conn, true)?;
        tx.execute(
            "DELETE FROM rate_events WHERE sent_at_ms < ?1 AND mailbox_id NOT IN (SELECT mailbox_id FROM temp.held_mailboxes)",
            params![cutoff_ms],
        )?;
        tx.execute(
            "DELETE FROM stage_transitions
             WHERE mailbox_id NOT IN (SELECT mailbox_id FROM temp.held_mailboxes) AND id NOT IN (
                 SELECT id FROM stage_transitions st2
                 WHERE st2.mailbox_id = stage_transitions.mailbox_id
                 ORDER BY st2.id DESC
                 LIMIT ?1
             ) AND NOT EXISTS (
                 SELECT 1 FROM batches b
                 WHERE stage_transitions.to_stage = 'transport_accepted'
                   AND b.batch_id = stage_transitions.batch_id
                   AND b.mailbox_id = stage_transitions.mailbox_id
                   AND b.stage = 'transport_accepted'
             )",
            params![MAX_RETAINED_TRANSITIONS_PER_MAILBOX as i64],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Invariant (2): Record an unavailable scan (`EPERM`, `EACCES`, `ENOENT`, `EIO`) WITHOUT
    /// clearing or mutating `seen_files` or `processed_digests`.
    pub fn record_scan_unavailable(&mut self, mailbox_id: &str, reason: &str, now_ms: i64) -> Result<()> {
        self.ensure_target_row(mailbox_id, now_ms)?;
        let tx = self.guarded(mailbox_id)?;
        tx.execute(
            "UPDATE target_health
             SET unavailable_scan_total = unavailable_scan_total + 1,
                 last_scan_status = ?2,
                 updated_at_ms = ?3
             WHERE mailbox_id = ?1",
            params![mailbox_id, format!("unavailable: {reason}"), now_ms],
        )?;
        let alert = serde_json::json!({
            "mailbox_id": mailbox_id, "kind": "scan_unavailable", "reason": reason, "timestamp_ms": now_ms,
        });
        let name = format!("ALERT-{mailbox_id}-scan-unavailable.json");
        let _ = self.write_json("alerts", name, &alert);
        tx.commit()?;
        Ok(())
    }

    /// Record scan telemetry counters (deduplicated per private file version) and select eligible
    /// files that have not yet been processed for `(mailbox_id, filename, sha256)`.
    pub fn evaluate_scanned_files(&mut self, input: ScanEvalInput<'_>) -> Result<Vec<BatchFileEntry>> {
        let tx = self.guarded(input.mailbox_id)?;
        let items = Self::evaluate_in(&tx, input, None)?;
        tx.commit()?;
        Ok(items)
    }

    pub(in crate::ledger) fn evaluate_in(
        tx: &Connection,
        input: ScanEvalInput<'_>,
        mut queue: Option<&mut queue::Queue>,
    ) -> Result<Vec<BatchFileEntry>> {
        let ScanEvalInput {
            mailbox_id,
            files,
            skipped_private_items,
            pure_ack_flags,
            revision_hold_secs,
            initial_baseline_max_age_secs,
            max_notify_age_secs,
            now_ms,
        } = input;
        validate_safe_id(mailbox_id)?;
        ensure_health_row(tx, mailbox_id, now_ms)?;
        let mut skipped_private = 0;
        for item in skipped_private_items {
            skipped_private += tx.execute(
                "INSERT OR IGNORE INTO skipped_private_files (mailbox_id, filename, mode, size, mtime_ns, recorded_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![mailbox_id, item.name, item.mode as i64, item.size as i64, item.mtime_ns, now_ms],
            )?;
        }
        let sql = "SELECT baseline_initialized FROM target_health WHERE mailbox_id = ?1";
        let baseline_initialized: bool = scalar(tx, sql, [mailbox_id])?;
        let existing_seen: BTreeMap<String, (String, Option<i64>)> = tx
            .prepare("SELECT filename, sha256, last_notified_ms FROM seen_files WHERE mailbox_id=?1")?
            .query_map([mailbox_id], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))?
            .collect::<rusqlite::Result<_>>()?;
        let older_than = |file: &ScannedFile, secs: u64| {
            let age_ms = (secs as i128).saturating_mul(1_000);
            let cutoff_ns = (now_ms as i128).saturating_sub(age_ms).saturating_mul(1_000_000);
            secs > 0 && (file.mtime_ns as i128) < cutoff_ns
        };
        let hold_ms = (revision_hold_secs as i64).saturating_mul(1_000);
        let mut suppressed_acks = 0;
        let mut candidates = Vec::new();
        for (idx, file) in files.iter().enumerate() {
            let is_ack = pure_ack_flags.get(idx).copied().unwrap_or(false);
            let processed: Option<(String, Option<String>)> = tx
                .query_row(
                    "SELECT disposition, batch_id FROM processed_digests
                 WHERE mailbox_id=?1 AND filename=?2 AND sha256=?3",
                    params![mailbox_id, file.name, file.sha256],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if let Some((disposition, batch)) = &processed {
                let Some(q) = queue.as_ref() else { continue };
                if !q.unsent(disposition, batch.as_deref())
                    && !(disposition == "verified_started"
                        && queue::is_return(tx, mailbox_id, &file.name, &file.sha256)?)
                {
                    continue;
                }
            }
            let disposition = if !baseline_initialized && older_than(file, initial_baseline_max_age_secs) {
                Some("baseline")
            } else if max_notify_age_secs.is_some_and(|secs| older_than(file, secs)) {
                Some("stale_suppressed")
            } else if is_ack {
                suppressed_acks += 1;
                Some("pure_ack_suppressed")
            } else {
                None
            };
            if let Some(disposition) = disposition {
                suppress(tx, mailbox_id, file, disposition, now_ms)?;
                continue;
            }
            let seen = existing_seen.get(&file.name);
            let kind = if let Some(q) = queue.as_deref_mut() {
                q.classify(tx, mailbox_id, &file.name, seen.is_some(), hold_ms, now_ms)?
            } else {
                let held =
                    |last: &Option<i64>| hold_ms > 0 && last.is_some_and(|at| now_ms.saturating_sub(at) < hold_ms);
                match seen {
                    None => FileChangeKind::New,
                    Some((sha, last)) if *sha == file.sha256 || held(last) => continue,
                    Some(_) => FileChangeKind::Revised,
                }
            };
            candidates.push(BatchFileEntry {
                name: file.name.clone(),
                path: file.path.clone(),
                sha256: file.sha256.clone(),
                sha256_prefix: file.sha256.chars().take(16).collect(),
                size: file.size,
                mtime_ns: file.mtime_ns,
                kind,
            });
        }
        tx.execute(
            "UPDATE target_health
             SET baseline_initialized = 1,
                 skipped_private_total = skipped_private_total + ?2,
                 skipped_ack_total = skipped_ack_total + ?3,
                 last_scan_status = 'ok',
                 updated_at_ms = ?4
             WHERE mailbox_id = ?1",
            params![mailbox_id, skipped_private as i64, suppressed_acks, now_ms],
        )?;
        Ok(candidates)
    }
}

/// Put a file version on record without ever notifying about it.
fn suppress(tx: &Connection, mailbox_id: &str, file: &ScannedFile, disposition: &str, now_ms: i64) -> Result<()> {
    tx.execute(
        "INSERT INTO seen_files (mailbox_id, filename, sha256, size, mtime_ns, first_seen_ms, last_notified_ms, disposition)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7)
         ON CONFLICT(mailbox_id, filename) DO UPDATE SET
            sha256 = excluded.sha256, size = excluded.size, mtime_ns = excluded.mtime_ns,
            disposition = excluded.disposition",
        params![mailbox_id, file.name, file.sha256, file.size as i64, file.mtime_ns, now_ms, disposition],
    )?;
    tx.execute(
        "INSERT OR IGNORE INTO processed_digests (mailbox_id, filename, sha256, disposition, batch_id, recorded_at_ms)
         VALUES (?1, ?2, ?3, ?4, NULL, ?5)
         ON CONFLICT(mailbox_id,filename,sha256) DO UPDATE SET
            disposition=excluded.disposition,batch_id=NULL,recorded_at_ms=excluded.recorded_at_ms
         WHERE processed_digests.disposition IN ('batched','superseded')",
        params![mailbox_id, file.name, file.sha256, disposition, now_ms],
    )?;
    Ok(())
}
