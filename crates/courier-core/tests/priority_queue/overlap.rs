//! A former writer could enqueue overlapping frozen scans: the newer [a,b] replaced the digest
//! index of [a], so an earlier upgrade seeded only [a,b].

use super::*;

/// Leaves the two overlapping batches behind and returns the older one, [a].
fn legacy_loss(j: &mut Job) -> FrozenBatchPlan {
    j.write("a", "A");
    j.write("b", "B");
    let a = freeze(j, &[("a", "A")], New);
    let files = serde_json::to_string(&a.files).unwrap();
    let row = params![a.batch_id, a.pointer_text, a.manifest_path.to_str(), files, j.now];
    j.db()
        .execute(
            "INSERT INTO batches(batch_id,mailbox_id,stage,pointer_text,manifest_path,files_json,
                                 created_at_ms,updated_at_ms,next_retry_at_ms)
             VALUES (?1,'box','queued',?2,?3,?4,?5,?5,?5)",
            row,
        )
        .unwrap();
    j.now += 1;
    legacy(j, &[("a", "A"), ("b", "B")], New);
    a
}

fn started(j: &mut Job, plan: &FrozenBatchPlan) {
    let id = &plan.batch_id;
    let ledger = j.bench.engine.ledger_mut();
    ledger.mark_verified_started(id, Some(id), "matched", j.now).unwrap();
}

#[tokio::test]
async fn overlap_fresh_and_partial_keep_oldest_slot_without_replay() {
    for partial in [false, true] {
        let mut j = Job::new(0);
        let old = legacy_loss(&mut j);
        let manifest = fs::read(&old.manifest_path).unwrap();
        if !partial {
            reopen_as_pre_upgrade(&mut j);
        }
        for _ in 0..3 {
            j.restart();
            j.tick(10, VerifiedStarted).await;
        }
        assert_eq!(j.sent(), (2, 2));
        assert_eq!(j.calls()[0].batch_id, old.batch_id);
        assert_eq!(j.calls()[1].files[0].name, "b");
        assert_eq!(fs::read(&old.manifest_path).unwrap(), manifest);
        assert_eq!(j.count("queue_occurrences WHERE filename='a'"), 2);
        let owner = "processed_digests WHERE filename='a' AND disposition='verified_started'";
        assert_eq!(j.count(owner), 1);
        let own = format!("{owner} AND batch_id='{}'", old.batch_id);
        assert_eq!(j.count(&own), 1);
        for body in ["C", "A"] {
            j.write("a", body);
            j.tick(1, VerifiedStarted).await;
            j.restart();
            j.tick(1, VerifiedStarted).await;
        }
        assert_eq!(j.sent(), (4, 4));
        assert_eq!(j.first(3), hash("A"));
    }
}

#[tokio::test]
async fn overlap_pending_and_prior_witness_are_not_resubmitted() {
    for pending in [false, true] {
        let mut j = Job::new(0);
        let old = legacy_loss(&mut j);
        let id = &old.batch_id;
        let ledger = j.bench.engine.ledger_mut();
        ledger.mark_transport_accepted(id, Some(id), "old", j.now).unwrap();
        if !pending {
            started(&mut j, &old);
        }
        j.restart();
        j.tick(1, VerifiedStarted).await;
        if pending {
            assert!(j.calls().is_empty());
            let ledger = j.bench.engine.ledger_mut();
            assert!(ledger.mark_verified_started(id, Some("wrong"), "bad", j.now).is_err());
            j.confirm(true);
        }
        for _ in 0..2 {
            j.restart();
            j.tick(1, VerifiedStarted).await;
        }
        assert_eq!(j.sent(), (1, 1));
        assert_eq!(names(&j.calls()), ["b"]);
    }
}

#[tokio::test]
async fn overlap_uncertain_and_suppressed_are_not_revived() {
    let mut j = Job::new(0);
    let old = legacy_loss(&mut j);
    let ledger = j.bench.engine.ledger_mut();
    ledger.mark_delivery_uncertain(&old.batch_id, "unknown", 1, j.now).unwrap();
    let suppress = "UPDATE processed_digests SET disposition='stale_suppressed',batch_id=NULL WHERE filename='b'";
    j.db().execute(suppress, []).unwrap();
    j.restart();
    assert!(j.tick(1, VerifiedStarted).await.circuit_halted);
    assert_eq!(j.sent(), (0, 0));
    assert_eq!(j.count("batches WHERE stage='queued'"), 0);
    let terminal = "processed_digests WHERE disposition IN ('delivery_uncertain','stale_suppressed')";
    assert_eq!(j.count(terminal), 2);
}

#[tokio::test]
async fn overlap_ranked_half_is_not_a_fresh_mixed_batch() {
    let mut j = Job::new(0);
    j.write("hold", "busy");
    j.tick(1, TransportAccepted).await;
    j.now += 1;
    legacy(&mut j, &[("ordinary", "X"), ("URGENT-first", "a")], New);
    j.now += 1;
    legacy(&mut j, &[("RULING-second", "b")], New);
    j.write("ordinary", "X");
    j.write("RULING-second", "b");
    for edited in ["a", "v2", "v3", "v3"] {
        j.restart();
        j.write("URGENT-first", edited);
        j.tick(1, VerifiedStarted).await;
        assert_eq!(j.sent(), (1, 1));
    }
    j.confirm(true);
    j.tick(1, VerifiedStarted).await;
    let order = ["hold", "URGENT-first", "RULING-second", "ordinary"];
    assert_eq!(names(&j.calls()), order);
    assert_eq!(j.count("rate_events"), 4);
    assert_eq!(j.first(1), hash("v3"));
}

#[test]
fn overlap_repair_and_index_move_roll_back_together() {
    let mut j = Job::new(0);
    let old = legacy_loss(&mut j);
    let trigger = "CREATE TRIGGER reject_repair BEFORE UPDATE ON processed_digests
         WHEN OLD.filename='a' BEGIN SELECT RAISE(ABORT,'fail ownership'); END;";
    j.db().execute_batch(trigger).unwrap();
    assert!(CourierLedger::open_existing(&j.state("")).is_err());
    for table in ["queue_occurrences", "processed_digests"] {
        let own = format!("{table} WHERE batch_id='{}'", old.batch_id);
        assert_eq!(j.count(&own), 0);
    }
}

#[tokio::test]
async fn overlap_recovered_old_admission_does_not_overtake_newer_confirmation() {
    let mut j = Job::new(0);
    let first = legacy_loss(&mut j);
    started(&mut j, &first);
    j.now += 1;
    let latest = legacy(&mut j, &[("a", "C")], Revised);
    started(&mut j, &latest);
    j.write("a", "C");
    j.restart();
    j.tick(10, VerifiedStarted).await;
    assert_eq!(j.calls().len(), 1);
    assert_eq!(names(&j.calls()), ["b"]);
    j.write("a", "A");
    for _ in 0..2 {
        j.restart();
        j.tick(10, VerifiedStarted).await;
    }
    assert_eq!(j.count("rate_events"), 2);
    assert_eq!(j.first(1), hash("A"));
}

#[test]
fn overlap_inconsistent_membership_and_lost_ranked_clock_fail_closed() {
    for damage in [
        "UPDATE batches SET queue_seq=7 WHERE batch_id=?1 AND ?2 AND ?3",
        "INSERT INTO queue_occurrences(mailbox_id,filename,batch_id,sha256,recorded_at_ms) VALUES('wrong-box','a',?1,?2,?3)",
    ] {
        let mut j = Job::new(0);
        let id = legacy_loss(&mut j).batch_id;
        j.db().execute(damage, params![id, hash("A"), j.now]).unwrap();
        assert!(CourierLedger::open_existing(&j.state("")).is_err());
        let restored = format!("queue_occurrences WHERE mailbox_id='box' AND batch_id='{id}'");
        assert_eq!(j.count(&restored), 0);
    }
}
