//! Synthetic queue regressions over the real ledger. The recipient is scripted, nothing is sent.

mod amend;
mod busy;
mod overlap;
mod receipts;

use courier_core::AdapterOutcomeKind::{SessionBusy, TransportAccepted, VerifiedStarted};
use courier_core::FileChangeKind::{New, Revised};
use courier_core::*;
use courier_testkit::{set_modified, target, write, Bench};
use rusqlite::{params, Connection};
use sha2::{Digest, Sha256};
use std::fs;
use std::ops::{Deref, DerefMut};
use std::time::Duration;

/// A bench with a clock of its own.
struct Job {
    bench: Bench,
    now: i64,
}

impl Deref for Job {
    type Target = Bench;
    fn deref(&self) -> &Bench {
        &self.bench
    }
}

impl DerefMut for Job {
    fn deref_mut(&mut self) -> &mut Bench {
        &mut self.bench
    }
}

impl Job {
    fn new(hold: u64) -> Self {
        let bench = Bench::new(&[], |config| {
            config.revision_hold_secs = hold;
            config.confirm_grace_secs = 60;
        });
        let now = current_epoch_ms();
        Self { bench, now }
    }

    fn count(&self, rows: &str) -> i64 {
        self.cell(&format!("SELECT COUNT(*) FROM {rows}"))
    }

    fn write(&self, name: &str, body: &str) {
        self.letter(name, body);
    }

    fn confirm(&self, started: bool) {
        self.recipient.script().started = started;
    }

    /// Requests handed over, and sends charged to the rate limit.
    fn sent(&self) -> (usize, i64) {
        (self.calls().len(), self.count("rate_events"))
    }

    /// Hash of the first file of a request.
    fn first(&self, call: usize) -> String {
        self.calls()[call].files[0].sha256.clone()
    }

    async fn tick(&mut self, delta: i64, kind: AdapterOutcomeKind) -> TickReport {
        self.now += delta;
        self.recipient.script().last = Some(kind);
        self.bench.tick(self.now).await
    }

    fn pending(&self) -> Vec<BatchFileEntry> {
        let ready = self.engine.ledger().next_ready_batches("box", i64::MAX);
        ready.unwrap().into_iter().flat_map(|b| b.files).collect()
    }
}

fn hash(body: &str) -> String {
    hex::encode(Sha256::digest(body))
}

/// File names of the given requests, in the order they were handed over.
fn names(calls: &[DeliverRequest]) -> Vec<&str> {
    let files = calls.iter().flat_map(|call| &call.files);
    files.map(|file| file.name.as_str()).collect()
}

/// Freezes a batch the way the former public writer did.
fn freeze(j: &Job, pairs: &[(&str, &str)], kind: FileChangeKind) -> FrozenBatchPlan {
    let inbox = j.inbox.canonicalize().unwrap();
    let entry = |(name, body): &(&str, &str)| BatchFileEntry {
        name: name.to_string(),
        path: inbox.join(name),
        sha256_prefix: hash(body)[..16].into(),
        sha256: hash(body),
        kind,
        size: body.len() as u64,
        mtime_ns: j.now * 1_000_000,
    };
    let files = pairs.iter().map(entry).collect();
    freeze_batch(&j.state(""), "box", &inbox, files, 15).unwrap()
}

/// Seeds the former shape: no rank, and possibly several frozen digests per file name.
fn legacy(j: &mut Job, pairs: &[(&str, &str)], kind: FileChangeKind) -> FrozenBatchPlan {
    let plan = freeze(j, pairs, kind);
    let now = j.now;
    let ledger = j.bench.engine.ledger_mut();
    assert!(ledger.enqueue_frozen_batch(&plan, now).unwrap());
    plan
}

/// Moves the job to a second database without the additive queue schema.
fn reopen_as_pre_upgrade(j: &mut Job) {
    let old = j.state("");
    let new = j.tmp.path().join("legacy");
    fs::create_dir(&new).unwrap();
    let mark = "ledger-initialized";
    fs::copy(old.join(mark), new.join(mark)).unwrap();
    let db = Connection::open(new.join("ledger.db")).unwrap();
    let source = old.join("ledger.db");
    db.execute("ATTACH DATABASE ?1 AS source_db", [source.to_str()]).unwrap();
    let tables: Vec<(String, String)> = db
        .prepare(
            "SELECT name,sql FROM source_db.sqlite_schema WHERE type='table'
             AND name NOT IN ('sqlite_sequence','queue_supersessions','queue_occurrences')",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    for (name, sql) in tables {
        let sql =
            sql.replace(", queue_retry_ms INTEGER NOT NULL DEFAULT 0", "").replace(", queue_seq INTEGER", "");
        assert!(!sql.contains("queue_seq") && !sql.contains("queue_retry_ms"));
        db.execute_batch(&sql).unwrap();
        let columns = "SELECT group_concat(name) FROM pragma_table_info(?1,'main')";
        let columns: String = db.query_row(columns, [&name], |row| row.get(0)).unwrap();
        db.execute_batch(&format!(
            "INSERT INTO main.{name} ({columns}) SELECT {columns} FROM source_db.{name} ORDER BY rowid"
        ))
        .unwrap();
    }
    drop(db);
    j.reopen(|config| config.state_dir = new);
}
