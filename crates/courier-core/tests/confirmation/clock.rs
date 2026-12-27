use super::*;
use serde_json::json;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// Takes every letter, and looks for its receipt in a real Antigravity transcript.
struct Capture {
    root: PathBuf,
    recipient: Arc<Recipient>,
    /// The times from which a receipt was to count.
    probes: Mutex<Vec<i64>>,
}

#[async_trait::async_trait]
impl CourierAdapter for Capture {
    fn adapter_kind(&self) -> &'static str {
        "fixture"
    }

    async fn deliver(&self, request: &DeliverRequest) -> anyhow::Result<AdapterDeliverOutcome> {
        self.recipient.deliver(request).await
    }

    async fn check_started(&self, request: &CheckStartedRequest) -> anyhow::Result<StartedEvidence> {
        assert_eq!(request.batch_id.as_ref(), Some(&self.recipient.calls()[0].batch_id));
        self.probes.lock().unwrap().push(request.since_ms);
        let answer = agy_check(&agy_shim("".as_ref(), &self.root, 0), request).await;
        assert!(answer.ok);
        Ok(StartedEvidence {
            started: answer.started,
            external_progress_marker: answer.external_progress_marker,
            evidence: answer.evidence,
        })
    }
}

fn stamp(at: i64) -> String {
    chrono::DateTime::from_timestamp_millis(at).unwrap().to_rfc3339()
}

/// What is found once the question is answered.
#[derive(Clone, Copy, Debug)]
struct Case {
    /// Changes the recorded acceptance to what an older version, a pruned or a damaged ledger holds.
    history: Option<&'static str>,
    wrong_batch: bool,
    /// The time of the receipt after the acceptance.
    receipt: i64,
    started: bool,
}

/// A question is open at 61 s, which moves the end of the grace time, but not the acceptance.
async fn settle(case: Case, reopen: bool, grace: u64) {
    let mut b = Bench::new(&[AdapterOutcomeKind::TransportAccepted], |config| {
        config.targets[0].adapter = adapter("type='local_bridge'");
        config.revision_hold_secs = 0;
        config.confirm_grace_secs = grace;
    });
    b.recipient.script().scoped = true;
    let root = b.tmp.path().join("brain");
    let transcript = agy_transcript(&root, SESSION);
    let capture = Arc::new(Capture { root, recipient: b.recipient.clone(), probes: Mutex::default() });
    b.engine.set_adapter_override("box", capture.clone());
    let probes = || capture.probes.lock().unwrap().clone();
    let t0 = current_epoch_ms() / 1_000 * 1_000 - 180_000;
    let modal = json!({"type":"PLANNER_RESPONSE", "source":"MODEL", "status":"DONE",
        "created_at":stamp(t0 + 1_000), "tool_calls":[{"name":"ask_question"}]});
    if grace == 0 {
        fs::write(&transcript, format!("{modal}\n")).unwrap();
    }
    b.letter("TASK-delay.md", "queued");
    let first = b.tick(t0).await;
    let call = b.calls().remove(0);
    let settled = |stage| vec![(call.batch_id.clone(), stage)];
    assert_eq!(first.dispatched_batches, settled(TransportAccepted));
    fs::write(&transcript, format!("{modal}\n")).unwrap();
    let refreshed = t0 + 61_000;
    let wait = b.tick(refreshed).await;
    assert!(!wait.circuit_halted);
    assert_eq!(wait.dispatched_batches, first.dispatched_batches);
    let pending = b.waiting();
    assert_eq!(pending[0].updated_at_ms, refreshed);
    let accepted = "SELECT transitioned_at_ms FROM stage_transitions WHERE to_stage='transport_accepted'";
    assert_eq!(b.cell::<i64>(accepted), t0);
    if let Some(change) = case.history {
        assert_eq!(b.db().execute(change, []).unwrap(), 1);
    }
    if reopen {
        b.restart();
        b.engine.set_adapter_override("box", capture.clone());
    }
    let mut pointer = call.pointer_text.clone();
    if case.wrong_batch {
        pointer = pointer.replace(&call.batch_id[..16], "0000000000000000");
    }
    let at = stamp(t0 + case.receipt);
    let row = json!({"type":"SYSTEM_MESSAGE", "source":"SYSTEM", "status":"DONE", "step_index":14, "created_at":at,
        "content":format!("[Message] timestamp={at} sender=system priority=HIGH content={pointer}")});
    fs::write(&transcript, format!("{row}\n")).unwrap();
    let ready = b.tick(t0 + 62_000).await;
    let floor = if case.history.is_none() { t0 } else { refreshed };
    assert_eq!(probes(), [t0, t0, floor], "{case:?} {reopen}");
    if case.started {
        assert_eq!(ready.dispatched_batches, settled(VerifiedStarted));
        assert!(!ready.circuit_halted);
    } else if grace == 0 {
        assert!(ready.circuit_halted);
        assert_eq!(ready.dispatched_batches, settled(DeliveryUncertain));
    } else {
        assert!(!ready.circuit_halted && ready.dispatched_batches.is_empty());
        assert!(b.tick(refreshed + 59_999).await.dispatched_batches.is_empty());
        let expiry = b.tick(refreshed + 60_000).await;
        assert!(expiry.circuit_halted);
        assert_eq!(expiry.dispatched_batches, settled(DeliveryUncertain));
        assert_eq!(probes().len(), 5);
    }
    assert_eq!(b.snap(refreshed + 61_000).halted, !case.started);
    assert_eq!(b.load(refreshed + 61_000), (0, 0, 1));
    assert_eq!(b.calls().len(), 1);
}

const RECEIPT: Case = Case { history: None, wrong_batch: false, receipt: 1_000, started: true };

async fn settle_all(cases: &[Case]) {
    for case in cases {
        for (reopen, grace) in [(false, 0), (false, 60), (true, 0), (true, 60)] {
            settle(*case, reopen, grace).await;
        }
    }
}

/// Up to 15 s before the acceptance a receipt still counts, for the difference of the clocks.
#[tokio::test]
async fn delayed_receipt_uses_immutable_acceptance_before_and_after_restart() {
    let at_floor = Case { receipt: -15_000, ..RECEIPT };
    settle_all(&[RECEIPT, at_floor]).await;
}

#[tokio::test]
async fn wrong_batch_or_pre_acceptance_or_future_receipt_never_releases() {
    let wrong = Case { started: false, ..RECEIPT };
    settle_all(&[
        Case { wrong_batch: true, ..wrong },
        Case { receipt: -16_000, ..wrong },
        Case { receipt: 86_580_000, ..wrong },
    ])
    .await;
}

/// Without one plausible acceptance on record only a receipt after the last refresh counts.
#[tokio::test]
async fn unknown_or_conflicting_transition_retains_conservative_floor() {
    let missing = "UPDATE stage_transitions SET to_stage='legacy_unavailable' WHERE to_stage='transport_accepted'";
    let columns = "batch_id,mailbox_id,from_stage,to_stage,evidence,transitioned_at_ms";
    let duplicate = format!("INSERT INTO stage_transitions ({columns}) SELECT {columns} FROM stage_transitions WHERE to_stage='transport_accepted'");
    for (history, receipt) in [
        (missing, 1_000),
        (missing, 61_500),
        (duplicate.leak(), 1_000),
        ("UPDATE stage_transitions SET transitioned_at_ms=transitioned_at_ms+181000 WHERE to_stage='transport_accepted'", 1_000),
        ("UPDATE stage_transitions SET transitioned_at_ms=transitioned_at_ms-60000 WHERE to_stage='transport_accepted'", 1_000),
        ("UPDATE stage_transitions SET transitioned_at_ms=0 WHERE to_stage='transport_accepted'", 1_000),
        ("UPDATE stage_transitions SET from_stage='delivery_uncertain' WHERE to_stage='transport_accepted'", 1_000),
        ("UPDATE stage_transitions SET mailbox_id='another' WHERE to_stage='transport_accepted'", 1_000),
    ] {
        let case = Case { history: Some(history), wrong_batch: false, receipt, started: receipt == 61_500 };
        for reopen in [false, true] {
            settle(case, reopen, 60).await;
        }
    }
}

#[test]
fn prune_preserves_pending_acceptance_only_until_settlement() {
    let mut b = Bench::new(&[], |_| ());
    let t = current_epoch_ms();
    let batch = b.accepted_before("TASK-sample.md", None, t + 1);
    let filler = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<510)
        INSERT INTO stage_transitions(batch_id,mailbox_id,from_stage,to_stage,evidence,transitioned_at_ms)
        SELECT 'synthetic-' || i, 'box', 'queued', 'superseded', 'synthetic', ?1 + i FROM n";
    assert_eq!(b.db().execute(filler, [t + 2]).unwrap(), 510);
    let accepted = format!("SELECT COUNT(*) FROM stage_transitions WHERE batch_id='{batch}' AND mailbox_id='box' AND to_stage='transport_accepted' AND transitioned_at_ms={}", t + 1);
    assert_eq!(b.cell::<i64>(&accepted), 1);
    b.engine.ledger_mut().prune_expired_history(t + 10_000, 3600).unwrap();
    b.restart();
    assert_eq!(b.cell::<i64>(&accepted), 1);
    let ledger = b.engine.ledger_mut();
    assert_eq!(ledger.pending_confirm_batches("box").unwrap().len(), 1);
    ledger.mark_verified_started(&batch, Some(&batch), "scoped witness", t + 11_000).unwrap();
    ledger.prune_expired_history(t + 12_000, 3600).unwrap();
    assert_eq!(ledger.transitions_for_mailbox("box").unwrap().len(), 500);
    assert_eq!(b.cell::<i64>(&accepted), 0);
}
