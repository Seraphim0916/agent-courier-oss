use super::*;

#[tokio::test]
async fn busy_mixed_edits_survive_restart_without_stale_pointer() {
    let mut j = Job::new(600);
    j.write("a.md", "a1");
    j.write("b.md", "b1");
    j.tick(0, SessionBusy).await;
    for text in ["a2", "a3", "a2"] {
        j.write("a.md", text);
        j.tick(1, SessionBusy).await;
    }
    assert_eq!(j.calls().len(), 1);
    j.restart();
    j.tick(5000, VerifiedStarted).await;
    let calls = j.calls();
    assert_eq!(calls.len(), 2);
    let batch = &calls[1];
    assert_eq!(batch.files.len(), 2);
    assert!(batch.pointer_text.contains(&hash("a2")[..16]));
    assert!(!batch.pointer_text.contains(&hash("a1")[..16]));
    let a = batch.files.iter().find(|file| file.name == "a.md");
    assert_eq!(a.unwrap().sha256, hash("a2"));
    assert!(j.pending().is_empty());
}

#[tokio::test]
async fn urgent_fifo_after_busy_without_polling_more() {
    let mut j = Job::new(0);
    j.write("normal.md", "a");
    j.tick(0, SessionBusy).await;
    for name in ["normal2.md", "RULING-b.md", "URGENT-a.md"] {
        j.write(name, "b");
        j.tick(1, SessionBusy).await;
    }
    assert_eq!(j.calls().len(), 1);
    j.restart();
    j.tick(5000, VerifiedStarted).await;
    let heads: Vec<_> = j.calls()[1..].iter().map(|r| r.files[0].name.clone()).collect();
    let order = ["RULING-b.md", "URGENT-a.md", "normal.md", "normal2.md"];
    assert_eq!(heads, order);
}

#[tokio::test]
async fn accepted_has_one_latest_successor_and_confirmed_return_occurs_once() {
    let mut j = Job::new(0);
    j.write("a.md", "first");
    j.tick(0, TransportAccepted).await;
    for text in ["second", "third", "second"] {
        j.write("a.md", text);
        j.tick(1, TransportAccepted).await;
    }
    assert_eq!(j.calls().len(), 1);
    j.restart();
    j.confirm(true);
    // An unchanged scan is silent. Returning to "first" once "second" has started is a new
    // revision, unlike an edit that is taken back before it was sent.
    for (body, sent) in [(None, 2), (None, 2), (Some("first"), 3), (None, 3)] {
        if let Some(body) = body {
            j.write("a.md", body);
        }
        j.tick(1, VerifiedStarted).await;
        assert_eq!(j.calls().len(), sent);
    }
    assert_eq!(j.first(1), hash("second"));
    assert_eq!(j.calls()[1].files[0].kind, Revised);
    assert_eq!(j.first(2), hash("first"));
    assert_ne!(j.calls()[2].batch_id, j.calls()[0].batch_id);
}

#[tokio::test]
async fn recheck_between_claims_and_keep_ack_exclusions() {
    let mut j = Job::new(0);
    j.write("z.md", "old");
    // An earlier admission makes this a race of two claims. Fresh arrivals share one request.
    legacy(&mut j, &[("z.md", "old")], New);
    j.write("URGENT-now.md", "urgent");
    j.write("RULING-ACK-done.md", "ignore");
    j.recipient.script().rewrite = Some((j.inbox.join("z.md"), "fresh".into()));
    j.tick(0, VerifiedStarted).await;
    j.tick(1, VerifiedStarted).await;
    assert_eq!(j.calls().len(), 2);
    assert_eq!(names(&j.calls()[..1]), ["URGENT-now.md"]);
    assert_eq!(j.first(1), hash("fresh"));
}

#[tokio::test]
async fn legacy_mixed_and_duplicate_rows_migrate_with_immutable_history() {
    let mut j = Job::new(600);
    let original = legacy(&mut j, &[("n", "old"), ("URGENT-u", "u"), ("peer", "p")], New);
    let original_bytes = fs::read(&original.manifest_path).unwrap();
    legacy(&mut j, &[("n", "mid"), ("sibling", "s")], Revised);
    for (name, body) in [("n", "latest"), ("URGENT-u", "u"), ("peer", "p"), ("sibling", "s")] {
        j.write(name, body);
    }
    reopen_as_pre_upgrade(&mut j);
    j.tick(1, VerifiedStarted).await;
    let calls = j.calls();
    assert_eq!(calls.len(), 3);
    assert_eq!(names(&calls[..1]), ["URGENT-u"]);
    assert_eq!(calls[1].files.len(), 2);
    assert_eq!(names(&calls[2..]), ["sibling"]);
    let n = calls.iter().flat_map(|r| &r.files).find(|f| f.name == "n");
    assert_eq!(n.unwrap().sha256, hash("latest"));
    for request in calls {
        let manifest = j.state(&format!("manifests/box/{}.json", request.batch_id));
        let frozen: FrozenBatchManifest = serde_json::from_slice(&fs::read(manifest).unwrap()).unwrap();
        assert_eq!(frozen.files, request.files);
        assert_eq!(frozen.batch_id, request.batch_id);
    }
    assert_eq!(fs::read(original.manifest_path).unwrap(), original_bytes);
    // Even a late result cannot overwrite retired content.
    let ledger = j.bench.engine.ledger_mut();
    let late = ledger.mark_verified_started(&original.batch_id, None, "late", j.now);
    assert!(late.is_err());
    let audit: Vec<(String, String)> = j
        .db()
        .prepare("SELECT prior_sha256,replacement_sha256 FROM queue_supersessions WHERE filename='n' ORDER BY id")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let retired = ["old", "mid"].map(|prior| (hash(prior), hash("latest")));
    assert_eq!(audit, retired);
    j.restart();
    j.tick(900_000, VerifiedStarted).await;
    assert_eq!(j.calls().len(), 3);
}

#[tokio::test]
async fn private_ack_and_disappeared_members_do_not_escape_a_busy_batch() {
    let mut j = Job::new(0);
    for name in ["a", "b", "c", "d"] {
        j.write(name, "content");
    }
    j.tick(0, SessionBusy).await;
    write(j.inbox.join("a"), "content", 0o600);
    j.write("b", "# pure-ack");
    fs::rename(j.inbox.join("c"), j.inbox.join(".hidden")).unwrap();
    j.tick(5000, VerifiedStarted).await;
    assert_eq!(names(&j.calls()[1..]), ["d"]);
    j.write("a", "content");
    j.tick(1, VerifiedStarted).await;
    assert_eq!(j.calls().len(), 3);
    assert_eq!(names(&j.calls()[1..]), ["d", "a"]);
}

#[tokio::test]
async fn accepted_edit_back_withdraws_pending_and_does_not_extend_hold() {
    let mut j = Job::new(10);
    j.write("REPORT-a", "sent");
    j.tick(0, VerifiedStarted).await;
    j.write("REPORT-a", "next");
    j.tick(1000, VerifiedStarted).await;
    assert_eq!(j.pending().len(), 1);
    j.write("REPORT-a", "sent");
    j.tick(1000, VerifiedStarted).await;
    assert!(j.pending().is_empty());
    j.restart();
    j.write("REPORT-a", "next");
    j.tick(7999, VerifiedStarted).await;
    assert_eq!(j.calls().len(), 1);
    j.tick(1, VerifiedStarted).await;
    assert_eq!(j.calls().len(), 2);
    assert_eq!(j.first(1), hash("next"));
}

#[tokio::test]
async fn terminal_hash_and_rate_reservation_survive_crash_on_either_side_of_transport() {
    for after in [false, true] {
        let mut j = Job::new(0);
        j.write("n", "old");
        j.bench.engine.debug_inject_dispatch_fault(after);
        assert!(j.bench.engine.tick_target("box", j.now).await.is_err());
        j.write("n", "edited");
        j.restart();
        assert!(j.tick(1, VerifiedStarted).await.circuit_halted);
        j.write("n", "newest");
        j.tick(1, VerifiedStarted).await;
        assert_eq!(j.sent(), (usize::from(after), 1));
        assert_eq!(j.count("batches WHERE stage='delivery_uncertain'"), 1);
        let old = format!("batches WHERE stage='delivery_uncertain' AND instr(files_json,'{}')>0", hash("old"));
        assert_eq!(j.count(&old), 1);
        assert_eq!(j.pending().len(), 1);
        assert_eq!(j.pending()[0].sha256, hash("newest"));
        j.write("n", "old");
        j.tick(1, VerifiedStarted).await;
        assert!(j.pending().is_empty());
        assert_eq!(j.calls().len(), usize::from(after));
    }
}

#[tokio::test]
async fn replacement_failure_rolls_back_the_entire_slot() {
    let mut j = Job::new(0);
    j.write("n", "first");
    j.tick(0, SessionBusy).await;
    let trigger = format!(
        "CREATE TRIGGER test_abort BEFORE INSERT ON batches
         WHEN instr(NEW.files_json,'{}')>0 BEGIN SELECT RAISE(ABORT,'injected replacement fault'); END",
        hash("second")
    );
    j.db().execute_batch(&trigger).unwrap();
    j.write("n", "second");
    let error = j.bench.engine.tick_target("box", j.now + 1).await.unwrap_err();
    assert!(error.to_string().contains("injected replacement fault"));
    assert_eq!(j.pending()[0].sha256, hash("first"));
    assert_eq!(j.count("queue_supersessions"), 0);
    j.restart();
    j.write("n", "third");
    j.tick(5000, VerifiedStarted).await;
    assert_eq!(j.calls().len(), 2);
    assert_eq!(j.first(1), hash("third"));
}

#[tokio::test]
async fn urgent_rate_window_and_exact_prefix_with_tied_slots() {
    let mut j = Job::new(0);
    j.bench.reload(j.now, |config| {
        config.rate_limit_max_sends = 1;
        config.rate_limit_window_secs = 1;
    });
    let arrivals = "n TASK-URGENT-x urgent-z RULING-top URGENT-next";
    for name in arrivals.split(' ') {
        j.write(name, "data");
        legacy(&mut j, &[(name, "data")], New);
    }
    for name in ["URGENT-RECEIPT-r", "RULING-PONG-r", "URGENT-NOTED-r"] {
        j.write(name, "data");
    }
    for i in 0..5 {
        j.tick(if i == 0 { 0 } else { 1001 }, VerifiedStarted).await;
        assert_eq!(j.calls().len(), i + 1);
    }
    let order = ["RULING-top", "URGENT-next", "n", "TASK-URGENT-x", "urgent-z"];
    assert_eq!(names(&j.calls()), order);
}
