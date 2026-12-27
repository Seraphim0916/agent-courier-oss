use super::DeliveryStage::*;
use super::*;

const SYSTEM_NOTE: &str = "The following is a <SYSTEM_MESSAGE> not actually sent by the user. It is provided by the system as important information to pay attention to.";

/// A delivery in the middle of a turn stays unconfirmed until its receipt appears, on a row of
/// its own or inside a tool result. Then the batch counts as started, and nothing halts.
#[tokio::test]
async fn p2_661_mid_turn_receipts_confirm_standalone_and_inline_without_halt() {
    for ledger in [Ledger::Legacy, Ledger::Fresh] {
        let mut s = studio(None, |config| {
            config.circuit_breaker_threshold = 1;
            config.confirm_grace_secs = 600;
        })
        .await;
        let t0 = 1_796_738_426_048; // 2026-12-08T14:00:26.048Z
        s.bench.letter("REPORT-STANDALONE.md", "report 1");
        let first = s.bench.tick(t0).await;
        let one = first.dispatched_batches[0].0.clone();
        assert_eq!(first.dispatched_batches[0].1, TransportAccepted);
        assert!(!first.circuit_halted);
        s.bench.letter("REPORT-INLINE.md", "report 2");
        let second = s.bench.tick(t0 + 4_000).await;
        assert!(second.dispatched_batches.is_empty() && !second.circuit_halted);
        let two = second.frozen_batch_id.unwrap();
        assert_ne!(one, two);
        assert_eq!(s.bench.load(t0 + 4_000), (1, 1, 1));
        if ledger == Ledger::Legacy {
            // An older version could have two accepted batches at a time.
            let db = s.bench.engine.ledger_mut();
            db.record_rate_send("box", &two, t0 + 4_000).unwrap();
            db.mark_transport_accepted(&two, None, "legacy mid-turn", t0 + 4_000).unwrap();
            s.bench.restart();
            assert_eq!(s.bench.load(t0 + 4_000), (2, 0, 2));
        }
        let standalone = format!("{SYSTEM_NOTE}\n\n{}", s.receipt(&one, "2026-12-08T14:00:31Z"));
        let inline = format!(
            "Created At: 2026-12-08T22:00:47+08:00\nCompleted At: 2026-12-08T22:00:49+08:00\nTool result ok\n{SYSTEM_NOTE}\n\n{}",
            s.receipt(&two, "2026-12-08T14:00:48Z")
        );
        let rows = [
            row(10080, "SYSTEM", "SYSTEM_MESSAGE", "2026-12-08T14:00:40Z", &standalone),
            row(10082, "MODEL", "GENERIC", "2026-12-08T14:00:47Z", &inline),
            row(10085, "MODEL", "PLANNER_RESPONSE", "2026-12-08T14:01:00Z", "Both received."),
        ];
        let mut expected = vec![(one.clone(), VerifiedStarted), (two.clone(), VerifiedStarted)];
        if ledger == Ledger::Fresh {
            s.rows(&rows[..1]);
            let released = s.bench.tick(t0 + 15_000).await;
            assert!(!released.circuit_halted);
            let sent = [(one, VerifiedStarted), (two, TransportAccepted)];
            assert_eq!(released.dispatched_batches, sent);
            assert_eq!(s.bench.load(t0 + 15_000), (1, 0, 2));
            expected.remove(0);
        }
        s.rows(&rows);
        let confirmed = s.bench.tick(t0 + 30_000).await;
        assert!(!confirmed.circuit_halted);
        assert_eq!(confirmed.dispatched_batches, expected);
        assert_eq!(s.bench.load(t0 + 30_000), (0, 0, 2));
        // Beyond the 600 s of confirm_grace_secs.
        assert!(!s.bench.tick(t0 + 650_000).await.circuit_halted);
        let snap = s.bench.snap(t0 + 650_000);
        assert!(!snap.halted);
        assert_eq!(snap.pending_confirm_batches, 0);
        assert_eq!(snap.consecutive_uncertain, 0);
    }
}

/// A question that stays open for an hour never halts the mailbox. The queue drains after the
/// answer, and a second question holds an accepted batch beyond its grace time.
#[tokio::test]
async fn p2_791_ask_question_1h_modal_wait_no_false_halt_and_flushes_after_answer() {
    let mut s = studio(Some("agy-s-modal.sock"), |config| {
        config.revision_hold_secs = 0;
        config.confirm_grace_secs = 600;
        config.min_send_interval_ms = 5_000;
    })
    .await;
    // The last tick, 4,420 s later, falls on the wall clock.
    let start = current_epoch_ms() / 1_000 - 4_420;
    let t0 = start * 1_000;
    s.rows(&[question(12721, "ask_question", &stamp(start))]);
    for (i, offset) in [0, 600_000, 1_800_000, 3_600_000].into_iter().enumerate() {
        s.bench.letter(&format!("TASK-MODAL-{i}.md"), "work");
        assert!(!s.bench.tick(t0 + offset).await.circuit_halted);
    }
    let snap = s.bench.snap(t0 + 3_600_000);
    assert!(!snap.halted);
    assert_eq!(snap.pending_confirm_batches, 0);
    assert_eq!(snap.consecutive_uncertain, 0);
    assert!(snap.queued_batches >= 1);
    let answered = stamp(start + 3_695);
    s.rows(&[
        row(12722, "MODEL", "GENERIC", &answered, "Completed At: answered\nDuration: 1h1m35s"),
        row(12727, "MODEL", "PLANNER_RESPONSE", &answered, "Modal answered."),
    ]);
    // The interval of 5 s lets one batch go.
    let after = s.bench.tick(t0 + 3_750_000).await;
    assert!(!after.circuit_halted);
    assert_eq!(after.dispatched_batches.len(), 1, "{after:?}");
    let batch = after.dispatched_batches[0].0.clone();
    s.rows(&[question(12728, "AskUserQuestion", &stamp(start + 3_600))]);
    assert!(!s.bench.tick(t0 + 4_400_000).await.circuit_halted);
    assert_eq!(s.bench.load(t0 + 4_400_000).0, 1);
    let at = stamp(start + 4_410);
    let receipt = s.receipt(&batch, &at);
    s.rows(&[row(12729, "SYSTEM", "SYSTEM_MESSAGE", &at, &receipt)]);
    let verified = s.bench.tick(t0 + 4_420_000).await;
    assert!(!verified.circuit_halted);
    assert!(verified.dispatched_batches.contains(&(batch, VerifiedStarted)));
}
