//! Reconcile eligible scanner output with durable unsent slots. No adapter I/O.
use super::schema::{last_occurrence, scalar};
use super::{CourierLedger, PendingBatchRow, ScanEvalInput};
use crate::FrozenBatchPlan;
use crate::{BatchFileEntry, DeliveryStage, FileChangeKind};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

// Only exact basename prefixes carry priority. Lower tier sorts first.
fn tier(name: &str) -> usize {
    usize::from(!(name.starts_with("URGENT-") || name.starts_with("RULING-")))
}

#[derive(Clone, Copy, PartialOrd, Ord, PartialEq, Eq)]
struct Slot {
    created: i64,
    seq: i64,
    retry: i64,
    attempts: u32,
}

struct Frozen {
    ranked: bool,
    slot: Slot,
    row: PendingBatchRow,
}

fn queued(db: &Connection, mailbox: &str) -> Result<Vec<Frozen>> {
    let mut stmt = db.prepare(
        "SELECT batch_id, pointer_text, manifest_path, files_json, attempts,
                next_retry_at_ms, updated_at_ms, created_at_ms, COALESCE(queue_seq,rowid), queue_seq IS NOT NULL
         FROM batches WHERE mailbox_id=?1 AND stage='queued'
         ORDER BY created_at_ms, COALESCE(queue_seq,rowid), rowid",
    )?;
    let mut cursor = stmt.query([mailbox])?;
    let mut result = Vec::new();
    while let Some(r) = cursor.next()? {
        let files: Vec<BatchFileEntry> = serde_json::from_str(&r.get::<_, String>(3)?)?;
        ensure!(!files.is_empty(), "empty queued manifest");
        let slot = Slot { created: r.get(7)?, seq: r.get(8)?, retry: r.get(5)?, attempts: r.get(4)? };
        result.push(Frozen {
            ranked: r.get(9)?,
            slot,
            row: PendingBatchRow {
                batch_id: r.get(0)?,
                mailbox_id: mailbox.into(),
                stage: DeliveryStage::Queued,
                pointer_text: r.get(1)?,
                manifest_path: r.get::<_, String>(2)?.into(),
                files,
                attempts: slot.attempts,
                next_retry_at_ms: slot.retry,
                turn_id: None,
                updated_at_ms: r.get(6)?,
            },
        });
    }
    Ok(result)
}

fn protected_at(db: &Connection, mailbox: &str, name: &str) -> Result<Option<i64>> {
    scalar(
        db,
        "SELECT MAX(d.recorded_at_ms) FROM queue_occurrences d
         JOIN batches b ON b.batch_id=d.batch_id AND b.mailbox_id=d.mailbox_id
         WHERE d.mailbox_id=?1 AND d.filename=?2
           AND b.stage IN ('dispatching','transport_accepted','verified_started','delivery_uncertain')",
        params![mailbox, name],
    )
}

// R6 used the same deadline for holds and retries. Deferrals increment
// attempts. Require the exact protected predecessor clock for every member.
fn recover_amendment_hold(db: &Connection, mailbox: &str, batch: &mut Frozen, hold: i64, now: i64) -> Result<()> {
    let slot = batch.slot;
    if !batch.ranked || slot.attempts != 0 || slot.retry <= now || slot.retry <= slot.created {
        return Ok(());
    }
    let origin = slot.retry.checked_sub(hold);
    let Some(origin) = origin.filter(|at| hold > 0 && *at <= slot.created) else {
        return Ok(());
    };
    for f in &batch.row.files {
        if tier(&f.name) != 0
            || f.kind != FileChangeKind::Revised
            || protected_at(db, mailbox, &f.name)? != Some(origin)
        {
            return Ok(());
        }
    }
    if db.execute(
        "UPDATE batches SET next_retry_at_ms=created_at_ms
         WHERE mailbox_id=?1 AND batch_id=?2 AND stage='queued'
           AND rate_reservation_id IS NULL AND attempts=0 AND next_retry_at_ms=?3",
        params![mailbox, batch.row.batch_id, slot.retry],
    )? == 1
    {
        batch.slot.retry = slot.created;
        batch.row.next_retry_at_ms = slot.created;
    }
    Ok(())
}

#[derive(Default)]
pub(super) struct Queue {
    owners: BTreeSet<String>,
    slots: BTreeMap<String, (Slot, FileChangeKind)>,
}

impl Queue {
    pub(super) fn unsent(&self, disposition: &str, batch: Option<&str>) -> bool {
        disposition == "superseded"
            || (disposition == "batched" && batch.is_some_and(|id| self.owners.contains(id)))
    }

    pub(super) fn classify(
        &mut self,
        db: &Connection,
        mailbox: &str,
        name: &str,
        revised: bool,
        hold: i64,
        now: i64,
    ) -> Result<FileChangeKind> {
        if let Some((_, kind)) = self.slots.get(name) {
            return Ok(*kind);
        }
        // Only a protected predecessor starts a revision hold. An unsent
        // withdrawal/edit-back is not a notification and must not extend it.
        // Amendments skip only the per-file hold, never the mailbox or retry gates.
        let last = if revised && hold > 0 && tier(name) != 0 { protected_at(db, mailbox, name)? } else { None };
        let kind = match revised {
            true => FileChangeKind::Revised,
            false => FileChangeKind::New,
        };
        let slot = Slot {
            created: now,
            seq: 0,
            retry: last.map_or(now, |t| now.max(t.saturating_add(hold))),
            attempts: 0,
        };
        self.slots.insert(name.to_owned(), (slot, kind));
        Ok(kind)
    }
}

// Only a different protected predecessor can make a confirmed digest new
// again. While B is accepted, an edit back to A is pending behind its fence.
pub(super) fn is_return(db: &Connection, mailbox: &str, name: &str, digest: &str) -> Result<bool> {
    // A recovered occurrence can be appended long after its batch was admitted.
    scalar(
        db,
        "SELECT COALESCE((
            SELECT o.sha256 != ?3 AND b.stage IN ('verified_started','transport_accepted')
            FROM queue_occurrences o JOIN batches b ON b.batch_id=o.batch_id AND b.mailbox_id=o.mailbox_id
            WHERE o.mailbox_id=?1 AND o.filename=?2 AND b.stage NOT IN ('queued','superseded')
            ORDER BY b.rowid DESC LIMIT 1),0)
         AND EXISTS(SELECT 1 FROM processed_digests WHERE mailbox_id=?1 AND filename=?2
                    AND sha256=?3 AND disposition='verified_started')",
        [mailbox, name, digest],
    )
}

// The public freezer sorts by descending mtime and would overwrite a historical manifest
// on a repeated digest. Freeze the admitted order and allocate a fresh ID on reuse.
fn freeze_ordered(
    db: &Connection,
    state: &Path,
    mailbox: &str,
    inbox: &Path,
    files: Vec<BatchFileEntry>,
    limit: usize,
) -> Result<FrozenBatchPlan> {
    use sha2::{Digest, Sha256};
    let taken = |id: &str| {
        let sql = "SELECT EXISTS(SELECT 1 FROM batches WHERE batch_id=?1)";
        scalar::<bool>(db, sql, [id])
    };
    let mut id = crate::batcher::compute_batch_id(mailbox, &files);
    if taken(&id)? {
        let seed = format!("agent-courier-occurrence-v2:{id}:{}", last_occurrence(db)?);
        id = hex::encode(Sha256::digest(seed));
        ensure!(!taken(&id)?, "occurrence ID collision");
    }
    crate::batcher::freeze_in_order(state, mailbox, inbox, id, files, limit)
}

impl CourierLedger {
    pub(crate) fn reconcile_queue(
        &mut self,
        input: ScanEvalInput<'_>,
        inbox: &Path,
        max_listed: usize,
    ) -> Result<Option<String>> {
        let mailbox = input.mailbox_id;
        let now = input.now_ms;
        let tx = self.guarded(mailbox)?;
        let mut old = queued(&tx, mailbox)?;
        let hold = (input.revision_hold_secs as i64).saturating_mul(1_000);
        for batch in &mut old {
            recover_amendment_hold(&tx, mailbox, batch, hold, now)?;
        }
        // A pre-upgrade busy retry has no target-wide clock yet. Preserve it
        // even when that filename disappears in this first upgraded scan.
        if let Some(due) =
            old.iter().filter(|b| b.slot.attempts > 0 && b.slot.retry > now).map(|b| b.slot.retry).max()
        {
            tx.execute(
                "UPDATE target_health SET queue_retry_ms=MAX(queue_retry_ms,?2)
                WHERE mailbox_id=?1 AND queue_retry_ms<?2",
                params![mailbox, due],
            )?;
        }
        // Reusing an archived content ID must not give a new arrival its old
        // place when multiple ticks share a timestamp.
        let mut last_seq = old.iter().map(|b| b.slot.seq).max().unwrap_or(0);
        let mut queue = Queue::default();
        let mut positions = BTreeMap::new();
        let mut ranked_mixed = BTreeSet::new();
        for batch in &old {
            queue.owners.insert(batch.row.batch_id.clone());
            // Legacy halves can share a slot after normalization. Do not turn
            // two distinct batches back into a mixed delivery on the next scan.
            let urgency = |f: &BatchFileEntry| tier(&f.name);
            let files = &batch.row.files;
            if batch.ranked && files.iter().any(|f| urgency(f) != urgency(&files[0])) {
                ranked_mixed.insert(batch.slot);
            }
            for (index, file) in files.iter().enumerate() {
                positions.entry(file.name.clone()).or_insert(index);
                // Legacy backlogs can contain multiple queued versions. The oldest
                // occurrence owns the position, and the scan owns the bytes.
                queue.slots.entry(file.name.clone()).or_insert((batch.slot, file.kind));
            }
        }
        let items = Self::evaluate_in(&tx, input, Some(&mut queue))?;
        let mut groups: BTreeMap<(usize, Slot), Vec<BatchFileEntry>> = BTreeMap::new();
        let mut latest = BTreeMap::new();
        for item in items {
            latest.insert(item.name.clone(), item.sha256.clone());
            let slot = queue.slots[&item.name].0;
            let key = (tier(&item.name), slot);
            groups.entry(key).or_default().push(item);
        }
        // A mixed cohort stays one charge unless that would carry a
        // normal sibling past an older normal slot. Legacy unranked mixed
        // batches are normalized by tier on their first upgraded scan.
        let rank = |s: Slot| {
            let seq = if s.seq == 0 { i64::MAX } else { s.seq };
            (s.created, seq, s.retry)
        };
        let oldest_normal = groups.keys().filter(|(t, _)| *t == 1).map(|(_, s)| *s).min_by_key(|s| rank(*s));
        if let Some(slot) = oldest_normal {
            if (slot.seq == 0 || ranked_mixed.contains(&slot)) && groups.contains_key(&(0, slot)) {
                if let (Some(normals), Some(urgent)) = (groups.remove(&(1, slot)), groups.get_mut(&(0, slot))) {
                    urgent.extend(normals);
                }
            }
        }
        for items in groups.values_mut() {
            items.sort_by_key(|f| {
                let position = positions.get(&f.name).copied();
                (tier(&f.name), position, f.mtime_ns, f.name.clone())
            });
        }
        for batch in old {
            let row = batch.row;
            let key = (tier(&row.files[0].name), batch.slot);
            if groups.get(&key).is_some_and(|items| {
                items.len() == row.files.len()
                    && row.files.iter().zip(items).all(|(f, item)| {
                        f.path == inbox.join(&f.name)
                            && f.name == item.name
                            && f.kind == item.kind
                            && f.sha256 == item.sha256
                    })
            }) {
                groups.remove(&key);
                continue;
            }
            ensure!(
                tx.execute(
                    "UPDATE batches SET stage='superseded',updated_at_ms=?2
                WHERE batch_id=?1 AND stage='queued' AND rate_reservation_id IS NULL",
                    params![row.batch_id, now]
                )? == 1,
                "queue ownership changed"
            );
            tx.execute(
                "UPDATE processed_digests SET disposition='superseded'
                WHERE mailbox_id=?1 AND batch_id=?2 AND disposition='batched'",
                params![mailbox, row.batch_id],
            )?;
            for f in &row.files {
                tx.execute(
                    "INSERT INTO queue_supersessions
                    (mailbox_id,filename,batch_id,prior_sha256,replacement_sha256,recorded_at_ms)
                    VALUES (?1,?2,?3,?4,?5,?6)",
                    params![mailbox, f.name, row.batch_id, f.sha256, latest.get(&f.name), now],
                )?;
            }
        }
        let mut first = None;
        for ((_, slot), files) in groups {
            let seq = if slot.seq == 0 {
                last_seq = last_seq.checked_add(1).context("queue rank overflow")?;
                last_seq
            } else {
                slot.seq
            };
            let plan = freeze_ordered(&tx, &self.state_dir, mailbox, inbox, files, max_listed)?;
            ensure!(Self::insert_frozen(&tx, &plan, now)?, "replacement collides with a protected batch");
            tx.execute(
                "UPDATE batches SET created_at_ms=?2, queue_seq=?3,
                next_retry_at_ms=?4, attempts=?5 WHERE batch_id=?1",
                params![plan.batch_id, slot.created, seq, slot.retry, slot.attempts],
            )?;
            first.get_or_insert(plan.batch_id);
        }
        tx.commit()?;
        Ok(first)
    }
}

mod ready;
pub(super) use ready::{claim_valid, ready};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{freeze_batch, CourierConfig};
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn stale_claim_changed_head_rate_race_and_second_writer_cost_no_extra_slot() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let state = root.join("state");
        let inbox = root.join("inbox");
        std::fs::create_dir(&inbox)?;
        let cfg: CourierConfig = toml::from_str("state_dir = 'unused'\nrate_limit_max_sends = 1")?;
        let mut db = CourierLedger::open(&state)?;
        let now = 1_700_000_000_000;
        db.capture_baseline_for_directory("box", &inbox, &[], now, false)?;
        let seed = |ledger: &mut CourierLedger, name: &str| -> Result<()> {
            let path = inbox.join(name);
            std::fs::write(&path, "original")?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
            let hash = hex::encode(Sha256::digest(b"original"));
            let file = BatchFileEntry {
                name: name.into(),
                path,
                sha256_prefix: hash[..16].into(),
                sha256: hash,
                kind: FileChangeKind::New,
                size: 8,
                mtime_ns: 0,
            };
            let plan = freeze_batch(&state, "box", &inbox, vec![file], 10)?;
            assert!(ledger.enqueue_frozen_batch(&plan, now)?);
            Ok(())
        };
        seed(&mut db, "normal")?;
        let normal = db.next_ready_batches("box", now)?.remove(0);
        std::fs::write(inbox.join("normal"), "modified")?;
        assert!(!db.reserve_dispatch("box", &normal, now, &cfg, &inbox)?);
        std::fs::write(inbox.join("normal"), "original")?;
        let mut other = CourierLedger::open_existing(&state)?;
        seed(&mut other, "URGENT-first")?;
        assert!(!db.reserve_dispatch("box", &normal, now, &cfg, &inbox)?);
        let first = db.next_ready_batches("box", now)?.remove(0);
        assert!(other.reserve_dispatch("box", &first, now, &cfg, &inbox)?);
        assert!(!db.reserve_dispatch("box", &first, now, &cfg, &inbox)?);
        other.mark_verified_started(&first.batch_id, None, "fixture", now)?;
        assert!(!db.reserve_dispatch("box", &normal, now + 5000, &cfg, &inbox)?);
        let count = "SELECT COUNT(*) FROM rate_events";
        let sends: i64 = db.conn.query_row(count, [], |row| row.get(0))?;
        assert_eq!(sends, 1);
        Ok(())
    }
}
