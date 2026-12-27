use super::AdapterOutcomeKind as Kind;
use super::DeliveryStage::*;
use super::*;

/// An accepted batch without a start holds the later ones back, and costs one halt, not three.
#[tokio::test]
async fn p2_791_aged_transport_accepted_backpressure_prevents_3x_cascade_halt() {
    let mut b = Bench::new(&[Kind::TransportAccepted], |config| {
        config.targets[0].adapter = adapter("type='local_bridge'");
        config.revision_hold_secs = 0;
        config.confirm_grace_secs = 600;
    });
    b.recipient.script().scoped = true;
    let t0 = 1_796_815_500_000;
    b.letter("B1.md", "b1");
    let first = b.tick(t0).await.dispatched_batches;
    assert_eq!(first[0].1, TransportAccepted);
    b.letter("B2.md", "b2");
    let held = b.tick(t0 + 120_000).await;
    assert!(held.min_interval_held && !held.circuit_halted, "{held:?}");
    assert!(held.dispatched_batches.is_empty());
    assert_eq!(b.load(t0 + 120_000).0, 1);
    assert!(!b.tick(t0 + 599_999).await.circuit_halted);
    let expired = b.tick(t0 + 600_000).await;
    assert!(expired.circuit_halted, "{expired:?}");
    let uncertain = (first[0].0.clone(), DeliveryUncertain);
    assert_eq!(expired.dispatched_batches, [uncertain]);
    let snap = b.snap(t0 + 600_000);
    assert!(snap.halted && b.manual_hold());
    assert_eq!(snap.consecutive_uncertain, 1);
    assert_eq!(b.load(t0 + 600_000), (0, 1, 1));
    let later = b.tick(t0 + 620_000).await;
    assert!(later.circuit_halted && later.dispatched_batches.is_empty());
    assert_eq!(b.load(t0 + 620_000), (0, 1, 1));
}

/// Three doubts of an older version are lifted by a model step after the halt, but not by one
/// before it or by a stale question. The first expired delivery of this version asks for the
/// operator, whatever the model does.
#[tokio::test]
async fn p2_791_only_legacy_halts_recover_on_model_progress_after_the_halt() {
    for ledger in [Ledger::Legacy, Ledger::Fresh] {
        let legacy = ledger == Ledger::Legacy;
        let mut s = studio(Some("agy-dead-rec.sock"), |config| {
            config.revision_hold_secs = 0;
            config.confirm_grace_secs = 10;
        })
        .await;
        let now = current_epoch_ms() / 1_000;
        let t0 = now * 1_000;
        s.rows(&[question(12700, "ask_question", &stamp(now - 18_000))]);
        let mut accepted = Vec::new();
        for i in 0..3 {
            s.bench.letter(&format!("DEAD-{i}.md"), &format!("dead {i}"));
            let at = t0 + i * 20_000;
            let report = s.bench.tick(at).await;
            if legacy || i == 0 {
                assert!(!report.circuit_halted);
                assert_eq!(report.dispatched_batches.len(), 1);
                let (batch, stage) = report.dispatched_batches[0].clone();
                assert_eq!(stage, TransportAccepted);
                assert!(!accepted.contains(&batch));
                if legacy {
                    let db = s.bench.engine.ledger_mut();
                    let halted = db.mark_delivery_uncertain(&batch, "legacy", 3, at + 10_000);
                    assert_eq!(halted.unwrap(), i == 2);
                    assert!(!s.bench.manual_hold());
                }
                accepted.push(batch);
            } else {
                assert!(report.circuit_halted && s.bench.manual_hold());
                let settled = (i == 1).then(|| (accepted[0].clone(), DeliveryUncertain));
                assert_eq!(report.dispatched_batches, Vec::from_iter(settled));
            }
        }
        let halted = s.bench.tick(t0 + 60_000).await;
        assert!(halted.circuit_halted && halted.dispatched_batches.is_empty());
        let snap = s.bench.snap(t0 + 60_000);
        assert!(snap.halted);
        assert_eq!(snap.consecutive_uncertain, if legacy { 3 } else { 1 });
        let load = if legacy { (0, 0, 3) } else { (0, 2, 1) };
        assert_eq!(s.bench.load(t0 + 60_000), load);
        s.bench.letter("RESUME-1.md", "resume 1");
        let still = s.bench.tick(t0 + 65_000).await;
        assert!(still.circuit_halted && !still.auto_recovered_from_progress);
        let resumed = row(12727, "MODEL", "PLANNER_RESPONSE", &stamp(now + 120), "Resumed");
        s.rows(&[resumed]);
        let report = s.bench.tick(t0 + 130_000).await;
        let snap = s.bench.snap(t0 + 130_000);
        assert_eq!(report.auto_recovered_from_progress, legacy);
        assert_eq!((report.circuit_halted, snap.halted), (!legacy, !legacy));
        assert_eq!(snap.consecutive_uncertain, u32::from(!legacy));
        if !legacy {
            assert!(report.dispatched_batches.is_empty());
            assert!(s.bench.manual_hold());
            assert_eq!(s.bench.load(t0 + 130_000), (0, 3, 1));
        }
    }
}

#[tokio::test]
async fn p2_791_manual_dispatch_hold_blocks_invariant6_auto_recovery() {
    let mut b = Bench::new(&[Kind::TransportAccepted], |config| {
        config.targets[0].adapter = adapter("type='local_bridge'");
        config.revision_hold_secs = 0;
    });
    b.recipient.script().scoped = true;
    let t0 = 1_796_817_000_000;
    b.letter("HOLD-1.md", "hold 1");
    assert!(b.tick(t0).await.circuit_halted);
    b.recipient.script().marker = Some("model_step:99999".into());
    let later = b.tick(t0 + 10_000).await;
    assert!(later.circuit_halted, "{later:?}");
    assert!(!later.auto_recovered_from_progress);
    assert!(b.snap(t0 + 10_000).halted);
}
