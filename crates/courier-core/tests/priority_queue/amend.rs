use super::*;
use courier_core::AdapterOutcomeKind::{ProvenNotSent, SessionWaitingOnUser};

fn boundary_job(spacing: u64) -> Job {
    let mut j = Job::new(600);
    j.reopen(|config| config.min_send_interval_ms = spacing);
    j
}

#[tokio::test]
async fn upgrade_preserves_both_confirmed_occurrences_and_return_history() {
    let mut j = Job::new(0);
    for body in ["A", "B"] {
        j.write("a", body);
        j.tick(1, VerifiedStarted).await;
    }
    reopen_as_pre_upgrade(&mut j);
    j.tick(1, VerifiedStarted).await;
    assert_eq!(j.calls().len(), 2);
    j.write("a", "A");
    j.tick(1, VerifiedStarted).await;
    j.restart();
    j.tick(1, VerifiedStarted).await;
    let ids: Vec<_> = j.calls().into_iter().map(|call| call.batch_id).collect();
    assert_eq!(ids.len(), 3);
    assert_ne!(ids[0], ids[2]);
    let recorded: Vec<String> = j
        .db()
        .prepare("SELECT batch_id FROM queue_occurrences ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(recorded, ids);
}

/// The latest request names what is on disk at this moment.
fn assert_current(j: &Job) {
    let call = j.calls().pop().unwrap();
    for file in &call.files {
        let body = fs::read_to_string(&file.path).unwrap();
        assert_eq!(hash(&body), file.sha256);
        assert!(call.pointer_text.contains(&file.sha256[..16]));
    }
}

/// An amended letter waits for the start of its predecessor and for the send interval, then
/// goes alone and with its last content. A start marker of another turn releases nothing.
#[tokio::test]
async fn amendment_waits_for_the_matching_start_and_the_interval() {
    for (name, spacing) in [("URGENT-edit.md", 3000), ("RULING-edit.md", 3000), ("URGENT-other.md", 30_000)] {
        let mut j = boundary_job(spacing as u64);
        j.write(name, "A");
        j.tick(0, TransportAccepted).await;
        assert_current(&j);
        for (file, body) in [("TASK-normal.md", "ordinary"), (name, "B"), (name, "C")] {
            j.write(file, body);
            j.tick(500, VerifiedStarted).await;
        }
        j.confirm(true);
        j.recipient.script().marker = Some("wrong".into());
        j.tick(500, VerifiedStarted).await;
        assert_eq!(j.sent(), (1, 1));
        j.recipient.script().marker = Some("turn-1".into());
        let held = j.tick(spacing - 2001, VerifiedStarted).await;
        assert!(held.min_interval_held);
        assert_eq!(j.sent(), (1, 1));
        j.tick(1, VerifiedStarted).await;
        assert_eq!(j.sent(), (2, 2));
        assert_current(&j);
        assert_eq!(names(&j.calls()[1..]), [name]);
        assert_eq!(j.calls()[1].files[0].kind, Revised);
        assert_eq!(j.first(1), hash("C"));
        j.tick(spacing, VerifiedStarted).await;
        assert_eq!(j.calls()[2].files[0].name, "TASK-normal.md");
        assert_current(&j);
        j.tick(600_000, VerifiedStarted).await;
        assert_eq!(j.sent(), (3, 3));
    }
}

#[tokio::test]
async fn amendment_exact_prefix_and_ordinary_deadline() {
    let mut j = boundary_job(3000);
    let routine = ["REPORT-x", "urgent-x", "TASK-URGENT-x", "RULINGx"];
    for name in routine {
        j.write(name, "A");
    }
    j.tick(0, VerifiedStarted).await;
    for name in routine {
        j.write(name, "B");
    }
    for name in ["URGENT-ACK-x", "RULING-RECEIPT-x", "URGENT-PONG-x", "RULING-NOTED-x"] {
        j.write(name, "ignore");
    }
    j.write("URGENT-header-only", "# pure-ack");
    j.tick(3000, VerifiedStarted).await;
    j.restart();
    j.tick(596_999, VerifiedStarted).await;
    assert_eq!(j.sent(), (1, 1));
    j.tick(1, VerifiedStarted).await;
    assert_eq!(j.sent(), (2, 2));
    let files = &j.calls()[1].files;
    assert_eq!(files.len(), 4);
    for name in routine {
        assert!(files.iter().any(|f| f.name == name && f.sha256 == hash("B")));
    }
}

#[tokio::test]
async fn amendment_busy_wait_and_retry_survive_replacement() {
    for kind in [SessionBusy, SessionWaitingOnUser, ProvenNotSent] {
        let mut j = boundary_job(3000);
        j.write("RULING-x", "A");
        j.tick(0, VerifiedStarted).await;
        j.write("RULING-x", "B");
        j.tick(3000, kind.clone()).await;
        assert_eq!(j.sent(), (2, 1));
        j.write("RULING-x", "C");
        j.tick(4999, VerifiedStarted).await;
        assert_eq!(j.calls().len(), 2);
        j.restart();
        j.tick(1, kind).await;
        assert_eq!(j.sent(), (3, 1));
        j.write("RULING-x", "D");
        j.tick(14_999, VerifiedStarted).await;
        assert_eq!(j.calls().len(), 3);
        j.tick(1, VerifiedStarted).await;
        assert_eq!(j.sent(), (4, 2));
        assert_eq!(j.first(3), hash("D"));
    }
}

#[tokio::test]
async fn amendment_rate_window() {
    let mut j = boundary_job(3000);
    j.reopen(|config| {
        config.rate_limit_max_sends = 1;
        config.rate_limit_window_secs = 60;
    });
    j.write("URGENT-x", "A");
    j.tick(0, VerifiedStarted).await;
    for (body, wait) in [("B", 3000), ("C", 56_999)] {
        j.write("URGENT-x", body);
        assert!(j.tick(wait, VerifiedStarted).await.rate_throttled);
    }
    assert_eq!(j.sent(), (1, 1));
    j.tick(1, VerifiedStarted).await;
    assert_eq!(j.sent(), (2, 2));
    assert_eq!(j.first(1), hash("C"));
}

#[tokio::test]
async fn amendment_held_upgrade_only_with_matching_provenance() {
    for mode in ["exact", "retry", "unranked", "mismatch", "unprotected", "mixed"] {
        let mut j = boundary_job(3000);
        let base = j.now;
        j.write("URGENT-x", "A");
        j.tick(0, VerifiedStarted).await;
        j.write("URGENT-x", "B");
        if mode == "mixed" {
            j.write("TASK-sibling", "keep");
        }
        assert!(j.tick(500, VerifiedStarted).await.min_interval_held);
        let due = base + 600_000 + i64::from(mode == "mismatch");
        let changed = j.db().execute(
            "UPDATE batches SET next_retry_at_ms=?1, attempts=?2,
             queue_seq=CASE WHEN ?3 THEN NULL ELSE queue_seq END WHERE stage='queued'",
            params![due, i64::from(mode == "retry"), mode == "unranked"],
        );
        assert_eq!(changed.unwrap(), 1);
        if mode == "unprotected" {
            let earlier = "UPDATE queue_occurrences SET recorded_at_ms=recorded_at_ms-1 WHERE recorded_at_ms=?1";
            j.db().execute(earlier, [base]).unwrap();
        }
        j.restart();
        j.tick(2500, VerifiedStarted).await;
        let released = mode == "exact";
        assert_eq!(j.calls().len(), 1 + usize::from(released), "{mode}");
        if !released {
            let held = format!("batches WHERE stage='queued' AND next_retry_at_ms={due}");
            assert_eq!(j.count(&held), 1, "{mode}");
        }
        j.tick(due - j.now, VerifiedStarted).await;
        assert_eq!(j.sent(), (2, 2), "{mode}");
    }
}

#[tokio::test]
async fn amendment_crash_is_never_a_retry_signal() {
    for after in [false, true] {
        let mut j = boundary_job(3000);
        j.write("URGENT-x", "A");
        j.tick(0, VerifiedStarted).await;
        j.write("URGENT-x", "B");
        j.now += 3000;
        j.bench.engine.debug_inject_dispatch_fault(after);
        assert!(j.bench.engine.tick_target("box", j.now).await.is_err());
        j.write("URGENT-x", "C");
        j.restart();
        assert!(j.tick(3000, VerifiedStarted).await.circuit_halted);
        j.tick(600_000, VerifiedStarted).await;
        assert_eq!(j.sent(), (1 + usize::from(after), 2));
        assert_eq!(j.count("target_health WHERE mailbox_id='box' AND manual_dispatch_hold=1"), 1);
    }
}

/// The core does not know HTTP statuses: a 429 without proof that nothing was sent is
/// uncertain, not a reason to try again.
#[tokio::test]
async fn amendment_429_requires_proof_before_retry() {
    for proven in [false, true] {
        let mut j = boundary_job(3000);
        j.write("URGENT-x", "A");
        j.tick(0, VerifiedStarted).await;
        j.recipient.script().fail = (!proven).then(|| "synthetic HTTP 429".into());
        j.write("URGENT-x", "B");
        assert_eq!(j.tick(3000, ProvenNotSent).await.circuit_halted, !proven);
        j.write("URGENT-x", "C");
        j.restart();
        j.tick(4999, ProvenNotSent).await;
        assert_eq!(j.sent(), (2, if proven { 1 } else { 2 }));
        j.tick(1, VerifiedStarted).await;
        assert_eq!(j.sent(), (if proven { 3 } else { 2 }, 2));
        if proven {
            assert_eq!(j.first(2), hash("C"));
        }
        assert_eq!(j.halted(), !proven);
    }
}

#[tokio::test]
async fn amendment_inner_fifo_and_batch_budget() {
    let mut j = boundary_job(3000);
    j.write("URGENT-z", "A");
    j.write("RULING-a", "B");
    j.tick(0, VerifiedStarted).await;
    for (name, body, age) in [("URGENT-z", "C", 500), ("RULING-a", "D", 100), ("TASK-peer", "normal", 900)] {
        j.write(name, body);
        set_modified(&j.inbox.join(name), Duration::from_millis(j.now as u64 - age));
    }
    j.tick(1000, VerifiedStarted).await;
    j.write("URGENT-z", "E");
    j.tick(1999, VerifiedStarted).await;
    assert_eq!(j.calls().len(), 1);
    j.tick(1, VerifiedStarted).await;
    j.tick(600_000, VerifiedStarted).await;
    assert_eq!(j.sent(), (2, 2));
    assert_eq!(names(&j.calls()[1..]), ["URGENT-z", "RULING-a", "TASK-peer"]);
    assert_eq!(j.first(1), hash("E"));
}
