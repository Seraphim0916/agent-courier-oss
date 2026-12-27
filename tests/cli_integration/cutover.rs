//! Nothing is sent from an inbox before its content is pinned, and a lost ledger is never remade.

use super::{BIN, LIMIT};
use courier_core::fs_sec::ExclusiveFileLock;
use courier_core::{
    capture_baseline, capture_baseline_with_snapshot, current_epoch_ms, run_doctor, CourierConfig, CourierEngine,
    CourierLedger,
};
use courier_testkit::{target_toml, wait_until, Daemon, Lab};
use serde_json::Value;
use std::fs;
use std::process::Stdio;
use std::sync::Barrier;

const PIN: &str = "baseline --target worker";
const PIN_SNAPSHOT: &str = "baseline --target worker --snapshot @/handoff.json";
const ONCE: &str = "daemon --once";
const RESTORE: &str = "restore a verified SQLite backup";

fn worker() -> Lab {
    Lab::with_targets(BIN, "", &["worker"])
}

fn pinned() -> Lab {
    let lab = worker();
    lab.ok(PIN);
    lab
}

fn config(lab: &Lab) -> CourierConfig {
    CourierConfig::load_from_path(&lab.path("config.toml")).unwrap()
}

/// The target now watches `@/moved`, where a letter already lies.
fn moved(lab: &Lab) {
    lab.letter("moved/EXISTING.md", "already in the new inbox");
    lab.edit("@/worker", "@/moved");
}

fn count(lab: &Lab, sql: &str) -> i64 {
    lab.ledger().query_row(sql, [], |row| row.get(0)).unwrap()
}

#[test]
fn a_ledger_without_a_core_table_is_refused_and_not_touched() {
    let seed = pinned();
    let template = seed.ledger();
    let mut tables = template
        .prepare(
            "SELECT name, sql FROM sqlite_schema WHERE type = 'table'
             AND name NOT IN ('sqlite_sequence', 'processed_digests')",
        )
        .unwrap();
    let rows = tables.query_map([], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
    let tables: Vec<(String, String)> = rows.map(Result::unwrap).collect();
    for with_marker in [false, true] {
        let lab = worker();
        fs::create_dir(lab.path("state")).unwrap();
        for (name, sql) in &tables {
            if with_marker || name != "cutover_baselines" {
                lab.ledger().execute_batch(sql).unwrap();
            }
        }
        let marker = lab.path("state/ledger-initialized");
        if with_marker {
            fs::copy(seed.path("state/ledger-initialized"), &marker).unwrap();
        }
        let before = fs::read(lab.path("state/ledger.db")).unwrap();
        for args in [ONCE, PIN] {
            lab.refuses(args, "missing core ledger table processed_digests");
            lab.refuses(args, RESTORE);
        }
        assert_eq!(fs::read(lab.path("state/ledger.db")).unwrap(), before);
        assert_eq!(marker.exists(), with_marker);
        assert_eq!(lab.log(), "");
    }
}

#[test]
fn a_ledger_without_its_marker_is_refused_and_not_touched() {
    let lab = pinned();
    let marker = lab.path("state/ledger-initialized");
    fs::rename(&marker, lab.path("saved")).unwrap();
    let before = fs::read(lab.path("state/ledger.db")).unwrap();
    lab.refuses(ONCE, "missing its initialization marker");
    assert_eq!(fs::read(lab.path("state/ledger.db")).unwrap(), before);
    assert!(!marker.exists());
    assert_eq!(lab.log(), "");
}

#[tokio::test]
async fn a_lost_or_damaged_ledger_stops_everything_and_stays_as_it_is() {
    for damage in ["lost", "zeroed", "cut short"] {
        let lab = worker();
        lab.fails(ONCE);
        lab.ok(PIN);
        lab.letter("worker/UNSENT.md", "pending body");
        let db = lab.path("state/ledger.db");
        let left = match damage {
            "lost" => None,
            "zeroed" => Some(vec![0; 4096]),
            _ => Some(fs::read(&db).unwrap()[..2048].to_vec()),
        };
        match &left {
            Some(bytes) => fs::write(&db, bytes).unwrap(),
            None => fs::rename(&db, lab.path("saved")).unwrap(),
        }
        for refused in [
            CourierLedger::open_existing(&lab.path("state")).err(),
            CourierLedger::open(&lab.path("state")).err(),
            CourierEngine::new(config(&lab)).err(),
        ] {
            assert!(format!("{:#}", refused.unwrap()).contains(RESTORE));
        }
        let report = run_doctor(&lab.path("config.toml")).await.unwrap();
        let check = report.checks.iter().find(|check| check.name == "sqlite_wal_ledger").unwrap();
        assert!(!report.overall_ok && !check.ok && check.detail.contains(RESTORE));
        for args in [ONCE, "status --json", "unhalt worker --dry-run --json"] {
            lab.refuses(args, RESTORE);
        }
        lab.fails(PIN);
        lab.fails("status");
        assert_eq!(fs::read(&db).ok(), left);
        assert_eq!(lab.log(), "");
    }
}

#[test]
fn a_pin_waits_for_letters_that_icloud_has_not_loaded() {
    let lab = worker();
    lab.letter("worker/.PENDING.md.icloud", "placeholder");
    lab.refuses(PIN, "1 unhydrated");
    assert!(!lab.path("state/ledger.db").exists());
    assert_eq!(lab.log(), "");
}

#[test]
fn a_pin_sends_nothing_then_only_new_and_revised_letters_go_out() {
    let lab = worker();
    for name in ["EXISTING-1.md", "EXISTING-2.md", "EXISTING-3.md"] {
        lab.letter(&format!("worker/{name}"), "existing body");
    }
    lab.refuses(PIN, "requires baseline --snapshot");
    assert!(!lab.path("state/ledger.db").exists());
    lab.snapshot("worker");
    assert!(lab.ok(PIN_SNAPSHOT).contains("3 version(s), 0 sends"));
    let sql = "SELECT versions_json FROM cutover_baselines WHERE mailbox_id = 'worker'";
    let frozen: String = lab.ledger().query_row(sql, [], |row| row.get(0)).unwrap();
    assert_eq!(serde_json::from_str::<Vec<Value>>(&frozen).unwrap().len(), 3);
    assert!(!frozen.contains("existing body"));
    lab.ok(ONCE);
    assert_eq!(lab.log(), "");

    lab.letter("worker/NEW.md", "new body");
    lab.snapshot("worker");
    assert!(lab.fails(PIN_SNAPSHOT).contains("baseline already pinned"));
    lab.ok(ONCE);
    lab.letter("worker/EXISTING-1.md", "revised body");
    lab.ok(ONCE);
    assert_eq!(lab.delivered(), [["NEW.md"], ["EXISTING-1.md"]]);
    let last: Value = serde_json::from_str(lab.log().lines().last().unwrap()).unwrap();
    assert_eq!(last["files"][0]["kind"], "revised");
}

#[test]
fn a_snapshot_that_no_longer_fits_the_inbox_is_refused() {
    for (file, body, reason) in [
        ("ARRIVED.md", "new arrival", "added \"ARRIVED.md\""),
        ("KNOWN.md", "revised!", "revised \"KNOWN.md\": expected"),
    ] {
        let lab = worker();
        lab.letter("worker/KNOWN.md", "original");
        lab.snapshot("worker");
        lab.letter(&format!("worker/{file}"), body);
        lab.refuses(PIN_SNAPSHOT, reason);
        assert!(!lab.path("state/ledger.db").exists());
        assert_eq!(lab.log(), "");
    }
}

#[test]
fn a_snapshot_with_a_missing_letter_keeps_the_previous_pin() {
    let lab = pinned();
    let expected = lab.letter("moved/EXPECTED.md", "already delivered in the new inbox");
    let snapshot = lab.snapshot("moved");
    fs::remove_file(expected).unwrap();
    lab.edit("@/worker", "@/moved");
    let refused = capture_baseline_with_snapshot(&lab.path("config.toml"), "worker", Some(&snapshot));
    assert!(refused.unwrap_err().to_string().contains("missing \"EXPECTED.md\""));
    let sql = "SELECT inbox_dir, versions_json FROM cutover_baselines WHERE mailbox_id = 'worker'";
    let row = lab.ledger().query_row(sql, [], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
    let previous = lab.path("worker").canonicalize().unwrap();
    assert_eq!(row, (previous.display().to_string(), "[]".to_string()));
    assert_eq!(lab.log(), "");
}

#[test]
fn every_target_needs_its_own_pin() {
    let lab = pinned();
    lab.configure(&[target_toml("worker"), target_toml("other")].concat());
    lab.letter("worker/READY.md", "for the pinned target");
    lab.letter("other/HOLD.md", "for the target without a pin");
    lab.refuses(ONCE, "target 'other' is missing a pinned baseline");
    assert_eq!(lab.delivered(), [["READY.md"]]);
    assert_eq!(count(&lab, "SELECT COUNT(*) FROM batches WHERE mailbox_id = 'other'"), 0);
}

#[tokio::test]
async fn the_library_does_not_send_without_a_pin_either() {
    let lab = worker();
    assert!(CourierEngine::new(config(&lab)).is_err());
    assert!(!lab.path("state/ledger.db").exists());
    drop(CourierLedger::open(&lab.path("state")).unwrap());
    let mut engine = CourierEngine::new(config(&lab)).unwrap();
    lab.letter("worker/EXISTING.md", "before any baseline");
    let refused = engine.tick_target("worker", current_epoch_ms()).await.unwrap_err();
    assert!(refused.to_string().contains("missing a pinned baseline"));
    assert_eq!(lab.log(), "");
}

#[test]
fn a_moved_inbox_waits_for_a_new_pin() {
    let lab = pinned();
    moved(&lab);
    lab.refuses(ONCE, "baseline --target worker --snapshot");
    assert_eq!(lab.log(), "");
    lab.snapshot("moved");
    lab.ok(PIN_SNAPSHOT);
    lab.ok(ONCE);
    assert_eq!(lab.log(), "");
    lab.letter("moved/NEW.md", "after the new pin");
    lab.ok(ONCE);
    assert_eq!(lab.delivered(), [["NEW.md"]]);
}

#[test]
fn a_running_daemon_does_not_send_from_a_moved_inbox() {
    let lab = pinned();
    let stderr = lab.path("daemon-stderr.txt");
    let mut daemon = lab.command("daemon");
    daemon.stdout(Stdio::null()).stderr(fs::File::create(&stderr).unwrap());
    let mut daemon = Daemon(daemon.spawn().unwrap());
    assert!(wait_until(LIMIT, || lab.path("state/daemon.sock").exists()));
    lab.letter("moved/EXISTING.md", "already in the new inbox");
    let out = lab.ok("register --id worker --inbox @/moved --session isolated --adapter ndjson-exec \
         --program @/recipient");
    assert!(out.contains("live_daemon_reloaded=true"));
    let said = || fs::read_to_string(&stderr).unwrap().contains("--target worker --snapshot");
    assert!(wait_until(LIMIT, || !lab.log().is_empty() || said()));
    assert!(daemon.stop().success());
    assert_eq!(lab.log(), "");
    assert!(said());
}

#[tokio::test]
async fn an_engine_that_reloads_waits_for_the_new_pin_too() {
    let lab = pinned();
    let mut engine = CourierEngine::new(config(&lab)).unwrap();
    let now = current_epoch_ms();
    moved(&lab);
    engine.reload_targets(config(&lab), now).unwrap();
    let refused = engine.tick_target("worker", now).await.unwrap_err();
    assert!(refused.to_string().contains("baseline is pinned to"));
    let snapshot = lab.snapshot("moved");
    let path = lab.path("config.toml");
    assert_eq!(capture_baseline_with_snapshot(&path, "worker", Some(&snapshot)).unwrap(), 1);
    engine.tick_target("worker", now + 1_000).await.unwrap();
    assert_eq!(lab.log(), "");
    lab.letter("moved/NEW.md", "after the handoff");
    let report = engine.tick_target("worker", now + 3_000).await.unwrap();
    assert!(report.tick_error.is_none());
    assert_eq!(lab.delivered(), [["NEW.md"]]);
}

#[test]
fn a_pin_from_before_directories_were_recorded_needs_a_snapshot() {
    let lab = pinned();
    let sql = "ALTER TABLE cutover_baselines DROP COLUMN inbox_dir";
    lab.ledger().execute(sql, []).unwrap();
    lab.refuses(PIN, "baseline --target worker --snapshot");
    lab.letter("worker/EXISTING.md", "still here during the upgrade");
    lab.refuses(ONCE, "no inbox directory identity");
    lab.snapshot("worker");
    lab.ok(PIN_SNAPSHOT);
    lab.ok(ONCE);
    assert_eq!(lab.log(), "");
}

#[test]
fn of_two_pins_at_once_one_is_refused() {
    let lab = worker();
    let barrier = Barrier::new(2);
    let pin = || {
        barrier.wait();
        lab.run(PIN)
    };
    let runs = std::thread::scope(|scope| {
        let first = scope.spawn(pin);
        [pin(), first.join().unwrap()]
    });
    assert_eq!(runs.iter().filter(|run| run.code == 0).count(), 1);
    let refused = runs.iter().find(|run| run.code == 1).unwrap();
    let reasons = ["stop the running agent-courier daemon", "baseline already pinned"];
    assert!(reasons.iter().any(|reason| refused.err.contains(reason)), "{refused:?}");
    let sql = "SELECT count(*), min(inbox_dir) FROM cutover_baselines";
    let row = lab.ledger().query_row(sql, [], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
    let inbox = lab.path("worker").canonicalize().unwrap();
    assert_eq!(row, (1, inbox.display().to_string()));
    assert_eq!(lab.log(), "");
}

#[test]
fn while_the_instance_lock_is_held_nothing_is_pinned_or_started() {
    let lab = worker();
    let held = ExclusiveFileLock::try_acquire(&config(&lab).lock_file_path()).unwrap().unwrap();
    let refused = capture_baseline(&lab.path("config.toml"), "worker").unwrap_err();
    assert!(refused.to_string().contains("stop the running agent-courier daemon"));
    lab.refuses(ONCE, "already holds lock");
    assert!(!lab.path("state/ledger.db").exists());
    drop(held);
    assert_eq!(capture_baseline(&lab.path("config.toml"), "worker").unwrap(), 0);
    lab.ok(ONCE);
    assert_eq!(lab.log(), "");
}

#[test]
fn an_alias_of_the_inbox_is_the_same_inbox() {
    let lab = worker();
    std::os::unix::fs::symlink(lab.path("worker"), lab.path("alias")).unwrap();
    lab.letter("worker/KNOWN.md", "already delivered");
    lab.snapshot("worker");
    lab.edit("inbox_dir = \"@/worker\"", "inbox_dir = \"@/alias\"");
    let mut pin = std::process::Command::new(BIN);
    pin.args(["--config", "./config.toml", "baseline", "--target", "worker"]);
    pin.args(["--snapshot", "./handoff.json"]).current_dir(lab.path(""));
    assert!(pin.status().unwrap().success());
    lab.edit("@/alias", "@/worker/.");
    lab.ok(ONCE);
    assert_eq!(lab.log(), "", "an alias must not send the pinned letter again");
}

#[test]
fn a_relative_inbox_is_refused_before_the_ledger_is_opened() {
    let lab = worker();
    lab.edit("@/worker", "./worker");
    let refused = capture_baseline(&lab.path("config.toml"), "worker").unwrap_err();
    assert!(format!("{refused:#}").contains("inbox_dir must be an absolute path"));
    lab.refuses(ONCE, "inbox_dir must be an absolute path");
    assert!(!lab.path("state/ledger.db").exists());
    assert_eq!(lab.log(), "");
}
