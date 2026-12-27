use courier_core::ledger::ScanEvalInput;
use courier_core::{BatchFileEntry, CourierConfig, CourierLedger, FileChangeKind, ScannedFile};
use courier_testkit::{config, ndjson, target, target_toml, Lab};
use std::path::Path;

const BIN: &str = env!("CARGO_BIN_EXE_agent-courier");
const NOW: i64 = 1_700_000_000_000;

fn pinned() -> Lab {
    let lab = Lab::with_targets(BIN, "", &["alpha"]);
    lab.ok("baseline --target alpha");
    lab
}

fn scanned(name: &str, age_ms: i64, sha: &str) -> ScannedFile {
    ScannedFile {
        name: name.into(),
        path: Path::new("/fixture").join(name),
        size: 10,
        mtime_ns: (NOW - age_ms) * 1_000_000,
        mode: 0o644,
        sha256: sha.repeat(64),
        header_preview: Vec::new(),
    }
}

fn candidates(ledger: &mut CourierLedger, files: &[ScannedFile], max_age: u64) -> Vec<BatchFileEntry> {
    let input = ScanEvalInput {
        mailbox_id: "alpha",
        files,
        skipped_private_items: &[],
        pure_ack_flags: &vec![false; files.len()],
        revision_hold_secs: 600,
        initial_baseline_max_age_secs: 86_400,
        max_notify_age_secs: Some(max_age),
        now_ms: NOW,
    };
    ledger.evaluate_scanned_files(input).unwrap()
}

#[test]
fn fast_forward_marks_letters_as_seen_and_a_dry_run_changes_nothing() {
    let lab = pinned();
    lab.letter("alpha/TASK-1.md", "one");
    lab.letter("alpha/TASK-2.md", "two");
    for (args, counts) in [
        ("--mailbox alpha --dry-run", "scanned=2 marked=2 already_seen=0"),
        ("--mailbox alpha --dry-run", "scanned=2 marked=2 already_seen=0"),
        ("--mailbox alpha", "scanned=2 marked=2 already_seen=0"),
        ("", "scanned=2 marked=0 already_seen=2"),
    ] {
        let out = lab.ok(&format!("fast-forward-seen {args}"));
        assert!(out.contains(&format!("fast-forward-seen alpha: {counts}")), "{args}: {out}");
        assert_eq!(out.contains("[dry-run]"), args.contains("--dry-run"));
    }
    lab.ok("daemon --once");
    let targets = &lab.json("status --json")["targets"];
    assert_eq!(targets.as_array().unwrap().len(), 1);
    for count in ["queued_batches", "pending_confirm_batches", "rate_used_in_window"] {
        assert_eq!(targets[0][count], 0, "{count}");
    }
}

#[test]
fn age_limits_that_make_no_sense_are_refused() {
    let base = config(
        Path::new("/fixture/state"),
        vec![target("alpha", Path::new("/fixture/in"), ndjson(Path::new("/usr/bin/true")))],
    );
    let huge = CourierConfig { initial_baseline_max_age_secs: u64::MAX, ..base.clone() };
    assert!(huge.validate().is_err());
    // The revision hold is 600 s, and a letter has to outlive it.
    for (max, valid) in [
        (Some(u64::MAX), false),
        (Some(0), false),
        (Some(300), false),
        (Some(600), false),
        (Some(601), true),
        (None, true),
    ] {
        let given = CourierConfig { max_notify_age_secs: max, ..base.clone() };
        assert_eq!(given.validate().is_ok(), valid, "{max:?}");
    }
}

#[test]
fn a_huge_age_limit_does_not_wrap_in_the_ledger() {
    let lab = pinned();
    let mut ledger = CourierLedger::open(&lab.path("state")).unwrap();
    let found = candidates(&mut ledger, &[scanned("FRESH.md", 1_000, "a")], u64::MAX);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].name, "FRESH.md");
}

#[test]
fn fast_forward_checks_every_target_before_it_writes() {
    let lab = Lab::with_targets(BIN, "state_dir = \"@/never-made\"", &["alpha"]);
    lab.fails("fast-forward-seen --dry-run");
    assert!(!lab.path("never-made").exists());

    lab.configure(&[target_toml("alpha"), target_toml("beta")].concat());
    lab.ok("baseline --target alpha");
    lab.letter("alpha/A.md", "alpha");
    std::fs::remove_dir(lab.path("beta")).unwrap();
    lab.fails("fast-forward-seen");
    let out = lab.ok("fast-forward-seen --mailbox alpha --dry-run");
    assert!(out.contains("marked=1 already_seen=0"), "alpha was written: {out}");
}

#[test]
fn age_limit_boundary_with_future_and_revised_letters() {
    let lab = pinned();
    let mut ledger = CourierLedger::open(&lab.path("state")).unwrap();
    let seen = scanned("REV.md", 7_200_000, "1");
    ledger.fast_forward_seen_for_directory("alpha", &[seen], false, NOW - 10_000).unwrap();
    let files = [
        scanned("EXACT.md", 3_600_000, "2"),
        scanned("STALE.md", 3_601_000, "3"),
        scanned("FUTURE.md", -86_400_000, "4"),
        scanned("REV.md", 3_610_000, "5"),
    ];
    let found = candidates(&mut ledger, &files, 3_600);
    let names: Vec<_> = found.iter().map(|entry| entry.name.as_str()).collect();
    assert_eq!(names, ["EXACT.md", "FUTURE.md"]);
    let found = candidates(&mut ledger, &[scanned("REV.md", 5_000, "6")], 3_600);
    assert_eq!((found[0].name.as_str(), found[0].kind), ("REV.md", FileChangeKind::Revised));
    assert_eq!(found.len(), 1);
}
