//! `prune-retired` takes away the rows of one retired target, or nothing at all.

use super::BIN;
use courier_core::fs_sec::ExclusiveFileLock;
use courier_core::{freeze_batch, BatchFileEntry, CourierLedger, FileChangeKind};
use courier_testkit::{target_toml, write, Lab};
use rusqlite::Connection;
use serde_json::Value;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};

const PLAN: &str = "prune-retired --target WorkerC-1";

/// `WorkerB-1` is configured; `WorkerC-1` and `WorkerC-1-W1` are retired. Each has two rows.
fn retired() -> Lab {
    let lab = Lab::new(BIN);
    lab.configure(&target_toml("WorkerB-1"));
    let mut ledger = CourierLedger::open(&lab.path("state")).unwrap();
    for id in ["WorkerC-1", "WorkerB-1", "WorkerC-1-W1"] {
        ledger.ensure_target_row(id, 1).unwrap();
        ledger.open_alert_event(id, "scan", 2).unwrap();
    }
    lab
}

fn count(db: &Connection, sql: &str) -> i64 {
    db.query_row(sql, [], |row| row.get(0)).unwrap()
}

/// Health and alert rows of a target.
fn rows(db: &Connection, id: &str) -> [i64; 2] {
    ["target_health", "alert_events"]
        .map(|table| count(db, &format!("SELECT count(*) FROM {table} WHERE mailbox_id = '{id}'")))
}

fn apply(lab: &Lab) -> Value {
    lab.json(&format!("{PLAN} --apply"))
}

fn denied(lab: &Lab, target: &str, reason: &str) {
    let err = lab.fails(&format!("prune-retired --target {target} --apply"));
    assert!(err.contains(reason), "{err}");
    assert_eq!(rows(&lab.ledger(), target), [1, 1]);
}

fn no_backup(lab: &Lab) {
    assert!(!lab.path("state/backups").exists());
}

/// A batch of `target` that ended in `stage`.
fn history(lab: &Lab, target: &str, stage: &str) {
    let name = format!("TASK-{stage}.md");
    let sha256 = format!("{:0>64}", stage.len());
    let entry = BatchFileEntry {
        path: lab.path(target).join(&name),
        name,
        sha256_prefix: sha256[..16].into(),
        sha256,
        size: 1,
        mtime_ns: 1,
        kind: FileChangeKind::New,
    };
    let (state, inbox) = (lab.path("state"), lab.path(target));
    let batch = freeze_batch(&state, target, &inbox, vec![entry], 15).unwrap();
    let mut ledger = CourierLedger::open_existing(&state).unwrap();
    assert!(ledger.enqueue_frozen_batch(&batch, 10).unwrap());
    let sql = "UPDATE batches SET stage = ?1 WHERE batch_id = ?2";
    lab.ledger().execute(sql, [stage, &batch.batch_id]).unwrap();
}

#[test]
fn a_preview_changes_nothing_and_a_prune_only_its_target() {
    let lab = retired();
    let before = fs::read(lab.path("state/ledger.db")).unwrap();
    let plan = lab.json(PLAN);
    assert_eq!(plan["dry_run"], true);
    assert!(plan["backup_path"].is_null());
    assert_eq!((&plan["target_health"], &plan["alert_events"]), (&1.into(), &1.into()));
    assert_eq!(fs::read(lab.path("state/ledger.db")).unwrap(), before);
    no_backup(&lab);

    let done = apply(&lab);
    assert_eq!(done["dry_run"], false);
    let backup = done["backup_path"].as_str().unwrap();
    assert_eq!(fs::metadata(backup).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(rows(&Connection::open(backup).unwrap(), "WorkerC-1"), [1, 1]);
    assert_eq!(rows(&lab.ledger(), "WorkerC-1"), [0, 0]);
    assert_eq!(rows(&lab.ledger(), "WorkerB-1"), [1, 1]);
    assert_eq!(rows(&lab.ledger(), "WorkerC-1-W1"), [1, 1]);
    let again = apply(&lab);
    assert_eq!(again["target_health"], 0);
    assert!(again["backup_path"].is_null());
}

#[test]
fn a_target_that_is_active_unknown_configured_or_has_history_stays() {
    let insert = "INSERT INTO batches(batch_id, mailbox_id, stage, pointer_text, manifest_path,
                  files_json, created_at_ms, updated_at_ms)
                  VALUES (?1, 'WorkerC-1', ?1, '', '', '[]', 1, 2)";
    for stage in ["queued", "dispatching", "transport_accepted", "future_stage"] {
        let lab = retired();
        for stage in ["verified_started", stage] {
            lab.ledger().execute(insert, [stage]).unwrap();
        }
        denied(&lab, "WorkerC-1", "active or unknown");
        no_backup(&lab);
    }
    for stage in ["verified_started", "delivery_uncertain", "superseded", "dropped"] {
        let lab = retired();
        history(&lab, "WorkerC-1", stage);
        denied(&lab, "WorkerC-1", "owns terminal batch history");
        no_backup(&lab);
        CourierLedger::open_existing(&lab.path("state")).unwrap();
        assert_eq!(rows(&lab.ledger(), "WorkerC-1"), [1, 1]);
    }
    let lab = retired();
    denied(&lab, "WorkerB-1", "still configured");
    lab.fails(&format!("{PLAN} --apply --dry-run"));
    no_backup(&lab);
}

#[test]
fn history_of_others_and_rows_still_in_the_wal_survive() {
    let lab = retired();
    let db = lab.ledger();
    db.execute_batch("PRAGMA wal_autocheckpoint=0").unwrap();
    history(&lab, "WorkerB-1", "verified_started");
    history(&lab, "WorkerB-1", "delivery_uncertain");
    let alert = "INSERT INTO alert_events(mailbox_id, kind, first_at_ms)
                 VALUES ('WorkerC-1', 'pressure', 42)";
    db.execute(alert, []).unwrap();
    assert!(lab.path("state/ledger.db-wal").metadata().unwrap().len() > 0);
    let done = apply(&lab);
    let backup = Connection::open(done["backup_path"].as_str().unwrap()).unwrap();
    assert_eq!(rows(&backup, "WorkerC-1"), [1, 2]);
    assert_eq!(rows(&db, "WorkerC-1"), [0, 0]);
    let witnesses = "SELECT count(*) FROM queue_occurrences WHERE mailbox_id = 'WorkerB-1'";
    for db in [&backup, &db] {
        assert_eq!(count(db, "SELECT count(*) FROM batches"), 2);
        assert_eq!(count(db, witnesses), 2);
    }
    CourierLedger::open_existing(&lab.path("state")).unwrap();
}

#[test]
fn an_owner_in_dispute_is_neither_pruned_nor_repaired() {
    let lab = retired();
    history(&lab, "WorkerB-1", "verified_started");
    let dispute = "UPDATE queue_occurrences SET mailbox_id = 'WorkerC-1'";
    lab.ledger().execute(dispute, []).unwrap();
    denied(&lab, "WorkerC-1", "untrusted batch ownership");
    no_backup(&lab);
    let sql = "SELECT count(*) FROM queue_occurrences WHERE mailbox_id = 'WorkerC-1'";
    assert_eq!(count(&lab.ledger(), sql), 1);
}

#[test]
fn no_prune_without_a_backup_or_beside_a_daemon() {
    let lab = retired();
    write(lab.path("state/backups"), "occupied", 0o600);
    denied(&lab, "WorkerC-1", "backup failed");
    let lab = retired();
    let lock = ExclusiveFileLock::try_acquire(&lab.path("state/daemon.lock")).unwrap();
    assert!(lock.is_some());
    denied(&lab, "WorkerC-1", "daemon lock");
    no_backup(&lab);
}

#[test]
fn a_failure_or_a_side_effect_rolls_everything_back() {
    for (body, reason) in [
        ("BEFORE DELETE ON target_health BEGIN SELECT RAISE(ABORT, 'fixture abort'); END", "fixture abort"),
        (
            "AFTER DELETE ON target_health
             BEGIN DELETE FROM alert_events WHERE mailbox_id = 'WorkerB-1'; END",
            "unexpected prune changes",
        ),
    ] {
        let lab = retired();
        lab.ledger().execute_batch(&format!("CREATE TRIGGER extra {body};")).unwrap();
        denied(&lab, "WorkerC-1", reason);
        assert_eq!(rows(&lab.ledger(), "WorkerB-1"), [1, 1]);
        assert_eq!(fs::read_dir(lab.path("state/backups")).unwrap().count(), 1);
    }
}

#[test]
fn a_configuration_that_says_nothing_is_no_proof_of_retirement() {
    let lab = retired();
    let config = lab.path("config.toml");
    fs::write(&config, "broken [").unwrap();
    denied(&lab, "WorkerC-1", "invalid courier configuration");
    fs::write(&config, lab.fill("state_dir = \"@/state\"")).unwrap();
    denied(&lab, "WorkerC-1", "empty target roster");
    fs::rename(&config, lab.path("saved.toml")).unwrap();
    denied(&lab, "WorkerC-1", "reading courier configuration");
    no_backup(&lab);
}

#[test]
fn missing_or_linked_files_are_refused() {
    let lab = retired();
    let (ledger, saved) = (lab.path("state/ledger.db"), lab.path("state/original.db"));
    fs::rename(&ledger, &saved).unwrap();
    lab.fails(&format!("{PLAN} --apply"));
    assert!(!ledger.exists());
    symlink(&saved, &ledger).unwrap();
    lab.fails(&format!("{PLAN} --apply"));
    assert_eq!(rows(&Connection::open(saved).unwrap(), "WorkerC-1"), [1, 1]);
    let lab = retired();
    let lock = lab.path("state/daemon.lock");
    fs::hard_link(lab.path("state/ledger.db"), lock).unwrap();
    denied(&lab, "WorkerC-1", "unsafe daemon lock");
    no_backup(&lab);
}
