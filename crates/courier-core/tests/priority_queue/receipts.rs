use super::*;

#[tokio::test]
async fn migration_retains_legacy_busy_delay_even_after_withdrawal() {
    let mut j = Job::new(0);
    j.write("old", "one");
    j.tick(0, SessionBusy).await;
    reopen_as_pre_upgrade(&mut j);
    fs::rename(j.inbox.join("old"), j.inbox.join(".gone")).unwrap();
    j.write("URGENT-u", "latest");
    j.tick(1, VerifiedStarted).await;
    assert_eq!(j.calls().len(), 1);
    j.restart();
    j.tick(4999, VerifiedStarted).await;
    assert_eq!(j.calls().len(), 2);
    assert_eq!(j.calls()[1].files[0].name, "URGENT-u");
}

#[tokio::test]
async fn confirmed_returns_are_new_occurrences_across_restarts() {
    let mut j = Job::new(0);
    let bodies = ["A", "B", "A", "B", "A"];
    for body in bodies {
        j.write("a", body);
        j.tick(1, VerifiedStarted).await;
        j.restart();
        j.tick(1, VerifiedStarted).await;
    }
    let calls = j.calls();
    let sent: Vec<_> = calls.iter().map(|r| r.files[0].sha256.clone()).collect();
    assert_eq!(sent, bodies.map(hash));
    let ids: std::collections::BTreeSet<_> = calls.iter().map(|r| &r.batch_id).collect();
    assert_eq!(ids.len(), 5);
    assert_eq!(j.count("batches WHERE stage='verified_started'"), 5);
    assert_eq!(j.count("processed_digests"), 2);
}

#[tokio::test]
async fn return_while_b_pending_waits_for_b_then_honors_busy() {
    let mut j = Job::new(0);
    for (body, kind) in [("A", VerifiedStarted), ("B", TransportAccepted), ("A", VerifiedStarted)] {
        j.write("a", body);
        j.tick(1, kind).await;
    }
    assert_eq!(j.calls().len(), 2);
    assert_eq!(j.count("batches WHERE stage='queued'"), 1);
    j.restart();
    j.confirm(true);
    j.tick(1, SessionBusy).await;
    assert_eq!(j.calls().len(), 3);
    j.tick(4999, VerifiedStarted).await;
    assert_eq!(j.calls().len(), 3);
    j.tick(1, VerifiedStarted).await;
    assert_eq!(j.first(3), hash("A"));
    assert_eq!(j.count("rate_events"), 3);
}

#[tokio::test]
async fn fresh_mixed_is_one_call_with_tier_fifo_and_one_charge() {
    for kind in [TransportAccepted, VerifiedStarted] {
        let mut j = Job::new(0);
        for (i, name) in ["z", "URGENT-z", "RULING-a", "a"].iter().enumerate() {
            j.write(name, name);
            set_modified(&j.inbox.join(name), Duration::from_secs(1_900_000_000 + i as u64));
        }
        j.tick(1, kind).await;
        assert_eq!(j.sent(), (1, 1));
        assert_eq!(names(&j.calls()), ["URGENT-z", "RULING-a", "z", "a"]);
    }
}

#[tokio::test]
async fn unconfirmed_holds_distinct_urgent_but_allows_edits() {
    let mut j = Job::new(0);
    j.write("old", "first");
    j.tick(0, TransportAccepted).await;
    for body in ["a", "b", "c"] {
        j.write("URGENT-new", body);
        j.tick(1, VerifiedStarted).await;
    }
    assert_eq!(j.calls().len(), 1);
    j.confirm(true);
    j.tick(1, VerifiedStarted).await;
    assert_eq!(j.calls().len(), 2);
    assert_eq!(j.first(1), hash("c"));
}

#[tokio::test]
async fn matching_receipt_idempotent_conflicting_rejected() {
    let mut j = Job::new(0);
    j.write("a", "a");
    j.tick(1, TransportAccepted).await;
    let id = j.calls()[0].batch_id.clone();
    let now = j.now;
    let ledger = j.bench.engine.ledger_mut();
    let mut receipt = |turn, ms| ledger.mark_verified_started(&id, turn, "positive", now + ms);
    receipt(Some("turn-1"), 1).unwrap();
    let before = j.history();
    let ledger = j.bench.engine.ledger_mut();
    let mut receipt = |turn, ms| ledger.mark_verified_started(&id, turn, "positive", now + ms);
    receipt(Some("turn-1"), 2).unwrap();
    assert!(receipt(Some("different"), 3).is_err());
    assert!(receipt(None, 3).is_err());
    let after = j.bench.engine.ledger().transitions_for_mailbox("box");
    assert_eq!(before, after.unwrap());
}

#[tokio::test]
async fn older_normal_not_overtaken_by_mixed_ordinary_sibling() {
    let mut j = Job::new(0);
    j.write("first", "a");
    j.tick(0, SessionBusy).await;
    j.write("URGENT-new", "now");
    j.write("second", "b");
    j.tick(1, VerifiedStarted).await;
    j.tick(5000, VerifiedStarted).await;
    assert_eq!(names(&j.calls()[1..]), ["URGENT-new", "first", "second"]);
}

#[tokio::test]
async fn held_urgent_keeps_mixed_cohort_and_later_normal_in_fifo_order() {
    let mut j = Job::new(10);
    j.write("URGENT-first", "a");
    // The missing start of this one holds the urgent head back.
    j.tick(0, TransportAccepted).await;
    j.write("URGENT-first", "changed");
    j.tick(1, VerifiedStarted).await;
    j.write("URGENT-second", "b");
    j.write("sibling", "c");
    j.tick(1, VerifiedStarted).await;
    j.restart();
    j.write("later", "d");
    j.tick(1, VerifiedStarted).await;
    assert_eq!(j.calls().len(), 1);
    j.confirm(true);
    j.tick(10_000, VerifiedStarted).await;
    let calls = j.calls();
    assert_eq!(calls.len(), 4);
    assert_eq!(j.first(1), hash("changed"));
    assert_eq!(names(&calls[2..3]), ["URGENT-second", "sibling"]);
    assert_eq!(calls[3].files[0].name, "later");
}

#[tokio::test]
async fn legacy_parallel_receipts_require_each_match_before_release() {
    let mut j = Job::new(0);
    let mut first = None;
    for (name, marker) in [("old-a", "first"), ("old-b", "second")] {
        j.write(name, name);
        let id = legacy(&mut j, &[(name, name)], New).batch_id;
        let now = j.now;
        let ledger = j.bench.engine.ledger_mut();
        let mut accept = |turn, ms| ledger.mark_transport_accepted(&id, Some(turn), "legacy", now + ms);
        accept(marker, 0).unwrap();
        accept(marker, 5).unwrap();
        assert!(accept("different", 5).is_err());
        assert!(ledger.mark_verified_started(&id, Some("different"), "foreign", now + 5).is_err());
        first.get_or_insert(id);
    }
    let ledger = j.bench.engine.ledger_mut();
    ledger.mark_verified_started(&first.unwrap(), Some("first"), "matched", j.now + 6).unwrap();
    j.restart();
    j.write("URGENT-next", "c");
    j.tick(10, VerifiedStarted).await;
    let outstanding = j.waiting();
    assert_eq!(outstanding.len(), 1);
    assert_eq!(outstanding[0].turn_id.as_deref(), Some("second"));
    assert_eq!(outstanding[0].updated_at_ms, j.now - 10);
    assert!(j.calls().is_empty());
    j.confirm(true);
    j.tick(1, VerifiedStarted).await;
    assert_eq!(names(&j.calls()), ["URGENT-next"]);
}

#[tokio::test]
async fn no_turn_id_requires_positive_batch_marker() {
    let mut j = Job::new(0);
    let id = legacy(&mut j, &[("a", "a")], New).batch_id;
    let ledger = j.bench.engine.ledger_mut();
    ledger.mark_transport_accepted(&id, None, "legacy", j.now).unwrap();
    for (marker, valid) in [(None, false), (Some(" "), false), (Some("another"), false), (Some(id.as_str()), true)]
    {
        let result = ledger.mark_verified_started(&id, marker, "marker", j.now + 1);
        assert_eq!(result.is_ok(), valid, "{marker:?}");
    }
}

#[tokio::test]
async fn acceptance_does_not_block_another_mailbox() {
    let mut j = Job::new(0);
    let dir = j.tmp.path().to_owned();
    j.reopen(|config| {
        config.state_dir = dir.join("two-targets");
        let other = target("other", &dir.join("other"), config.targets[0].adapter.clone());
        fs::create_dir(&other.inbox_dir).unwrap();
        config.targets.push(TargetConfig { session_id: "00000000-0000-4000-8000-000000000012".into(), ..other });
    });
    j.write("a", "a");
    j.tick(0, TransportAccepted).await;
    j.write("URGENT-a", "b");
    j.tick(1, VerifiedStarted).await;
    j.write("../other/a", "a");
    j.bench.engine.tick_target("other", j.now).await.unwrap();
    assert_eq!(j.calls().len(), 2);
    assert_eq!(j.calls()[1].mailbox_id, "other");
    assert_eq!(j.waiting().len(), 1);
}

#[tokio::test]
async fn late_legacy_result_preserves_session_park() {
    for positive in [true, false] {
        let mut j = Job::new(0);
        j.write("old", "old");
        j.tick(0, TransportAccepted).await;
        j.write("later", "later");
        let later = legacy(&mut j, &[("later", "later")], New).batch_id;
        let ledger = j.bench.engine.ledger_mut();
        ledger.park_session_invalid("box", &later, "not_found", "legacy park", j.now + 1).unwrap();
        j.confirm(positive);
        j.tick(61_000, VerifiedStarted).await;
        let status = &j.bench.engine.status_snapshots(j.now).unwrap()[0];
        assert!(status.halted);
        assert_eq!(status.session_state, "not_found");
        assert!(status.halt_reason.as_deref().unwrap().contains("not_found"));
        assert_eq!(status.pending_confirm_batches, 0);
        assert_eq!(j.calls().len(), 1);
    }
}

#[tokio::test]
async fn receipt_grace_retains_work_and_respects_30_second_interval() {
    let mut j = Job::new(0);
    j.reopen(|config| config.min_send_interval_ms = 30_000);
    j.write("first", "a");
    j.tick(0, TransportAccepted).await;
    for n in 0..3 {
        j.write(&format!("item-{n}"), "b");
        let report = j.tick(4000, VerifiedStarted).await;
        assert!(!report.circuit_halted && report.dispatched_batches.is_empty());
    }
    let status = &j.bench.engine.status_snapshots(j.now).unwrap()[0];
    assert_eq!((status.pending_confirm_batches, status.queued_batches), (1, 3));
    j.confirm(true);
    assert!(j.tick(17_999, VerifiedStarted).await.min_interval_held);
    assert_eq!(j.calls().len(), 1);
    j.tick(1, VerifiedStarted).await;
    assert_eq!(j.calls().len(), 2);
    assert_eq!(j.calls()[1].files[0].name, "item-0");
    assert_eq!(j.bench.engine.status_snapshots(j.now).unwrap()[0].consecutive_uncertain, 0);
}

#[tokio::test]
async fn tick_lock_does_not_rewrite_existing_file_or_follow_links() {
    let mut j = Job::new(0);
    let lock = write(j.state("tick-box.lock"), "unchanged", 0o600);
    j.tick(0, VerifiedStarted).await;
    assert_eq!(fs::read(&lock).unwrap(), b"unchanged");
    let mut k = Job::new(0);
    std::os::unix::fs::symlink(&lock, k.state("tick-box.lock")).unwrap();
    assert!(k.bench.engine.tick_target("box", k.now).await.is_err());
    assert_eq!(fs::read(&lock).unwrap(), b"unchanged");
}
