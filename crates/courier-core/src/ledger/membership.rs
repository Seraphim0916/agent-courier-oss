//! Validate immutable membership before repairing any legacy owner. The two
//! TEMP tables are connection-private, transactionally rolled back with any
//! repair, and contain only a version and mailbox IDs (never payloads).
use super::schema::{last_occurrence, scalar};
use super::{validate_safe_id, CourierLedger};
use crate::{batcher::compute_batch_id, BatchFileEntry};
use anyhow::{ensure, Result};
use rusqlite::{params, Connection, Params, Transaction, TransactionBehavior};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path};

pub(super) const HOLD: &str =
    "mailbox held: inconsistent batch membership; preserve the ledger and restore verified history";
const UNKNOWN: &str = "ledger held: untrusted batch ownership; restore verified history";

pub(super) fn initialize(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TEMP TABLE held_mailboxes(mailbox_id TEXT PRIMARY KEY);
         CREATE TEMP TABLE membership_version(version INTEGER);",
    )?;
    let tx = transaction(db, true)?;
    // Preserve the old fail-closed open contract if there is no independent target.
    let independent: bool = scalar(
        &tx,
        "SELECT NOT EXISTS(SELECT 1 FROM temp.held_mailboxes) OR EXISTS(
            SELECT 1 FROM target_health WHERE mailbox_id NOT IN
              (SELECT mailbox_id FROM temp.held_mailboxes))",
        [],
    )?;
    ensure!(independent, HOLD);
    tx.execute(
        "UPDATE target_health SET session_state = 'unknown'
         WHERE halted = 0 AND session_state IN ('not_found', 'archived')
         AND mailbox_id NOT IN (SELECT mailbox_id FROM temp.held_mailboxes)",
        [],
    )?;
    tx.commit()?;
    Ok(())
}

pub(super) fn held(db: &Connection, mailbox: &str) -> Result<bool> {
    let sql = "SELECT EXISTS(SELECT 1 FROM temp.held_mailboxes WHERE mailbox_id=?1)";
    scalar(db, sql, [mailbox])
}

pub(super) fn require(db: &Connection, mailbox: &str) -> Result<()> {
    ensure!(!held(db, mailbox)?, HOLD);
    Ok(())
}

impl CourierLedger {
    pub(crate) fn guarded(&self, mailbox: &str) -> Result<Transaction<'_>> {
        let tx = transaction(&self.conn, true)?;
        if held(&tx, mailbox)? {
            // Keep the negative result and any independent, verified repairs.
            tx.commit()?;
            anyhow::bail!(HOLD);
        }
        Ok(tx)
    }

    /// Run one statement under the membership guard and commit it.
    pub(super) fn write(&self, mailbox: &str, sql: &str, args: impl Params) -> Result<usize> {
        let tx = self.guarded(mailbox)?;
        let changed = tx.execute(sql, args)?;
        tx.commit()?;
        Ok(changed)
    }

    pub(crate) fn membership_held(&self, mailbox: &str) -> Result<bool> {
        let tx = transaction(&self.conn, true)?;
        let result = held(&tx, mailbox)?;
        tx.commit()?;
        Ok(result)
    }

    pub(crate) fn check_membership(&self, mailbox: &str) -> Result<()> {
        self.guarded(mailbox)?.commit()?;
        Ok(())
    }
}

pub(super) fn digest(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(super) fn valid_files(files: &[BatchFileEntry], pin: Option<&Path>) -> bool {
    let mut names = BTreeSet::new();
    !files.is_empty()
        && files.iter().all(|f| {
            let path = &f.path;
            names.insert(&f.name)
                && !f.name.is_empty()
                && !path.as_os_str().as_encoded_bytes().contains(&0)
                && !f.name.contains(['/', '\0'])
                && path.is_absolute()
                && path.file_name() == Some(f.name.as_ref())
                && path.parent() == files[0].path.parent()
                && !path.components().any(|c| matches!(c, Component::ParentDir))
                && pin.is_none_or(|dir| path == &dir.join(&f.name))
                && f.size > 0
                && digest(&f.sha256)
                && f.sha256_prefix == f.sha256[..16]
        })
}

// Typed decoding rejects duplicate known keys. Comparing the JSON shape also
// rejects positional arrays and unknown fields without requiring canonical whitespace.
fn decode(raw: &str) -> Option<Vec<BatchFileEntry>> {
    let files: Vec<BatchFileEntry> = serde_json::from_str(raw).ok()?;
    if serde_json::to_string(&files).ok()? != raw
        && serde_json::to_value(&files).ok()? != serde_json::from_str::<serde_json::Value>(raw).ok()?
    {
        return None;
    }
    Some(files)
}

struct Gap {
    owner: String,
    batch: String,
    name: String,
    hash: String,
    created: i64,
}

// Only a separate writer can invalidate this connection's audit. Local
// admissions validate the typed plan and insert its occurrences atomically.
// Read data_version *after* BEGIN IMMEDIATE, never before acquiring the writer.
pub(super) fn transaction(db: &Connection, repair: bool) -> Result<Transaction<'_>> {
    let tx = Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
    let version: i64 = scalar(&tx, "PRAGMA main.data_version", [])?;
    let sql = "SELECT EXISTS(SELECT 1 FROM temp.membership_version WHERE version=?1)";
    if !scalar::<bool>(&tx, sql, [version])? {
        tx.execute("DELETE FROM temp.held_mailboxes", [])?;
        tx.execute("DELETE FROM temp.membership_version", [])?;
        let gaps = audit(&tx)?;
        if repair || gaps.is_empty() {
            if !gaps.is_empty() {
                restore(&tx, gaps)?;
            }
            tx.execute("INSERT INTO temp.membership_version VALUES(?1)", [version])?;
        }
    }
    Ok(tx)
}

/// Use the existing witness checks without invoking initialization or repairing history.
/// Prune owns a fresh connection. Only the temporary hold set may be written here.
pub(super) fn check_before_prune(db: &Connection) -> Result<()> {
    db.execute_batch("CREATE TEMP TABLE held_mailboxes(mailbox_id TEXT PRIMARY KEY)")?;
    let gaps = audit(db)?;
    let held: bool = scalar(db, "SELECT EXISTS(SELECT 1 FROM temp.held_mailboxes)", [])?;
    ensure!(gaps.is_empty() && !held, HOLD);
    Ok(())
}

fn audit(db: &Connection) -> Result<Vec<Gap>> {
    // A disputed or unowned occurrence has no safe isolation boundary.
    let disputed: bool = scalar(
        db,
        "SELECT EXISTS(
           SELECT 1 FROM queue_occurrences o LEFT JOIN batches b ON b.batch_id=o.batch_id
           WHERE b.mailbox_id IS NOT o.mailbox_id
           UNION ALL
           SELECT 1 FROM processed_digests d LEFT JOIN batches b ON b.batch_id=d.batch_id
           WHERE d.batch_id IS NOT NULL AND b.mailbox_id IS NOT d.mailbox_id)",
        [],
    )?;
    ensure!(!disputed, UNKNOWN);
    let mut batches = db.prepare(
        "SELECT b.mailbox_id,b.batch_id,b.files_json,b.created_at_ms,b.queue_seq,b.stage,
                h.mailbox_id,c.inbox_dir,c.captured_at_ms
           FROM batches b LEFT JOIN target_health h USING(mailbox_id)
           LEFT JOIN cutover_baselines c USING(mailbox_id) ORDER BY b.rowid",
    )?;
    let mut occurrences =
        db.prepare("SELECT filename,sha256,recorded_at_ms FROM queue_occurrences WHERE batch_id=?1")?;
    let mut bound = db.prepare(
        "SELECT EXISTS(SELECT 1 FROM processed_digests WHERE mailbox_id=?1 AND
          filename=?2 AND sha256=?3 AND batch_id=?4 AND recorded_at_ms=?5)",
    )?;
    let mut gaps = Vec::new();
    let mut rows = batches.query([])?;
    while let Some(r) = rows.next()? {
        let owner = r.get_ref(0)?.as_str().map_err(|_| anyhow::anyhow!(UNKNOWN))?;
        ensure!(
            validate_safe_id(owner).is_ok() && !matches!(r.get_ref(6)?, rusqlite::types::ValueRef::Null),
            UNKNOWN
        );
        let valid = (|| -> Result<bool> {
            let (Ok(id), Ok(raw), Ok(created), Ok(rank), Ok(stage)) = (
                r.get_ref(1)?.as_str(),
                r.get_ref(2)?.as_str(),
                r.get::<_, i64>(3),
                r.get::<_, Option<i64>>(4),
                r.get_ref(5)?.as_str(),
            ) else {
                return Ok(false);
            };
            let Some(files) = decode(raw) else {
                return Ok(false);
            };
            // Completed history may belong to an earlier, explicitly re-pinned directory.
            let pin = if matches!(stage, "queued" | "dispatching" | "transport_accepted")
                || r.get::<_, Option<i64>>(8)?.is_some_and(|t| created >= t)
            {
                r.get::<_, Option<String>>(7)?
            } else {
                None
            };
            if !digest(id)
                || rank.is_some_and(|n| n <= 0)
                || !matches!(
                    stage,
                    "queued"
                        | "dispatching"
                        | "transport_accepted"
                        | "verified_started"
                        | "delivery_uncertain"
                        | "superseded"
                        | "dropped"
                )
                || !valid_files(&files, pin.as_deref().map(Path::new))
            {
                return Ok(false);
            }
            let mut pending: BTreeMap<_, _> = files.iter().map(|f| (f.name.as_str(), f.sha256.as_str())).collect();
            let mut found = occurrences.query([id])?;
            let mut clock = None;
            while let Some(o) = found.next()? {
                let (Ok(name), Ok(hash), Ok(time)) =
                    (o.get_ref(0)?.as_str(), o.get_ref(1)?.as_str(), o.get::<_, i64>(2))
                else {
                    return Ok(false);
                };
                if pending.remove(name) != Some(hash)
                    || clock.replace(time).is_some_and(|prior| prior != time)
                    || (rank.is_none() && time != created)
                {
                    return Ok(false);
                }
            }
            if pending.is_empty() {
                return Ok(true);
            }
            // A ranked batch inherits the slot's clock; never infer its admission.
            if rank.is_some() {
                return Ok(false);
            }
            // Legacy IDs cover the ordered member identities. For an opaque old
            // ID, require a separate, exact digest binding for every member.
            if compute_batch_id(owner, &files) != id {
                for f in &files {
                    if !bound.query_row(params![owner, f.name, f.sha256, id, created], |r| r.get::<_, bool>(0))? {
                        return Ok(false);
                    }
                }
            }
            for f in &files {
                if pending.contains_key(f.name.as_str()) {
                    gaps.push(Gap {
                        owner: owner.into(),
                        batch: id.into(),
                        name: f.name.clone(),
                        hash: f.sha256.clone(),
                        created,
                    });
                }
            }
            Ok(true)
        })()?;
        if !valid {
            db.execute("INSERT OR IGNORE INTO temp.held_mailboxes VALUES(?1)", [owner])?;
        }
    }
    Ok(gaps)
}

fn restore(tx: &Connection, gaps: Vec<Gap>) -> Result<()> {
    let watermark = last_occurrence(tx)?;
    let mut insert = tx.prepare(
        "INSERT INTO queue_occurrences(mailbox_id,filename,sha256,batch_id,recorded_at_ms)
         SELECT ?1,?2,?3,?4,?5 WHERE NOT EXISTS(
             SELECT 1 FROM temp.held_mailboxes WHERE mailbox_id=?1)",
    )?;
    for gap in gaps {
        insert.execute(params![gap.owner, gap.name, gap.hash, gap.batch, gap.created])?;
    }
    // A real protected occurrence outranks every queued copy. Otherwise,
    // the oldest live slot owns the digest, just as in reconcile_queue.
    tx.execute(
        "WITH affected AS (
               SELECT DISTINCT mailbox_id,filename,sha256 FROM queue_occurrences WHERE id>?1
             ), owners AS (
               SELECT d.rowid AS target,o.batch_id,o.recorded_at_ms,
                      CASE WHEN b.stage IN ('verified_started','delivery_uncertain')
                           THEN b.stage ELSE 'batched' END AS disposition,
                      ROW_NUMBER() OVER (PARTITION BY d.rowid ORDER BY b.stage='queued',
                         CASE WHEN b.stage!='queued' THEN b.rowid END DESC,
                         b.created_at_ms,COALESCE(b.queue_seq,b.rowid),b.rowid) AS rank
               FROM affected a JOIN processed_digests d USING(mailbox_id,filename,sha256)
                 JOIN queue_occurrences o USING(mailbox_id,filename,sha256)
                 JOIN batches b ON b.batch_id=o.batch_id AND b.mailbox_id=o.mailbox_id
                 JOIN batches old ON old.batch_id=d.batch_id AND old.mailbox_id=d.mailbox_id
               WHERE d.disposition IN ('batched','superseded') AND old.stage IN ('queued','superseded')
                 AND b.stage IN ('queued','dispatching','transport_accepted','verified_started','delivery_uncertain')
             )
             UPDATE processed_digests AS d SET batch_id=c.batch_id,
                    recorded_at_ms=c.recorded_at_ms,disposition=c.disposition
             FROM owners c WHERE c.target=d.rowid AND c.rank=1 AND d.batch_id!=c.batch_id",
        [watermark],
    )?;
    Ok(())
}
