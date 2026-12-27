use super::*;
use sha2::{Digest, Sha256};

const WAIT: &str = "waiting_on_user: inspected Antigravity transcript.jsonl (modal/ask_question open)";

#[derive(Clone, Copy, PartialEq)]
enum Check {
    Signal(&'static str),
    /// Waits, but names something else than the batch, as started or not.
    WrongMarker(bool),
    Unavailable,
    Confirmed,
}
use Check::*;

fn answer(b: &Bench, check: Check) {
    let mut script = b.recipient.script();
    script.started = matches!(check, WrongMarker(true) | Confirmed);
    script.marker = matches!(check, WrongMarker(_)).then(|| "unrelated".into());
    script.check_fails = check == Unavailable;
    let note = match check {
        Signal(text) => text,
        WrongMarker(_) => WAIT,
        Unavailable | Confirmed => "scoped receipt",
    };
    script.note = Some(note.into());
}

/// Without any grace time, only a real wait may keep the first batch open, for 60 s here. The
/// next check then settles it with `after_wait`; without that, already the first check halts.
async fn exercise(settings: &str, first: Check, after_wait: Option<Check>) {
    let mut b =
        Bench::new(&[AdapterOutcomeKind::TransportAccepted, AdapterOutcomeKind::VerifiedStarted], |config| {
            config.targets[0].adapter = adapter(settings);
            config.revision_hold_secs = 0;
        });
    b.recipient.script().scoped = true;
    answer(&b, first);
    let t = current_epoch_ms();
    b.letter("TASK.md", "initial");
    let mut report = b.tick(t).await;
    let batch = b.calls()[0].batch_id.clone();
    if let Some(check) = after_wait {
        let accepted = (batch.clone(), TransportAccepted);
        assert_eq!(report.dispatched_batches, [accepted]);
        assert!(!report.circuit_halted);
        for offset in [0, 1, 29_999, 30_000, 60_000] {
            if offset == 29_999 {
                b.restart();
            }
            b.letter("URGENT-next.md", if offset == 0 { "old" } else { "latest" });
            assert!(!b.tick(t + offset).await.circuit_halted);
            assert!(!b.manual_hold());
            assert_eq!(b.snap(t + offset).session_state, "waiting_on_user");
            assert_eq!(b.load(t + offset), (1, 1, 1));
            assert_eq!(b.calls().len(), 1);
            let pending = b.waiting();
            assert_eq!((&pending[0].batch_id, pending[0].updated_at_ms), (&batch, t + offset));
        }
        answer(&b, check);
        report = b.tick(t + 60_001).await;
    }
    if after_wait == Some(Confirmed) {
        assert!(!report.circuit_halted && !b.manual_hold());
        let calls = b.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1].files[0].sha256, hex::encode(Sha256::digest(b"latest")));
        let started = [batch, calls[1].batch_id.clone()].map(|id| (id, VerifiedStarted));
        assert_eq!(report.dispatched_batches, started);
        b.restart();
        assert!(b.tick(t + 60_002).await.dispatched_batches.is_empty());
        assert_eq!(b.load(t + 60_002), (0, 0, 2));
        assert_eq!(b.calls().len(), 2);
        return;
    }
    assert!(report.circuit_halted && b.manual_hold());
    assert_eq!(report.dispatched_batches, [(batch, DeliveryUncertain)]);
    b.restart();
    answer(&b, Confirmed);
    let later = b.tick(t + 60_002).await;
    assert!(later.circuit_halted && later.dispatched_batches.is_empty());
    assert!(b.manual_hold());
    assert_eq!(b.snap(t + 60_002).consecutive_uncertain, 1);
    assert_eq!(b.load(t + 60_002), (0, usize::from(after_wait.is_some()), 1));
    assert_eq!(b.calls().len(), 1);
}

const BRIDGE: &str = "type='local_bridge'";

#[tokio::test]
async fn zero_modal_refreshes_until_the_exact_batch_receipt_then_releases_latest() {
    exercise(BRIDGE, Signal(WAIT), Some(Confirmed)).await;
}

#[tokio::test]
async fn zero_modal_disappears_without_receipt_so_first_nonwait_check_halts() {
    exercise(BRIDGE, Signal(WAIT), Some(Signal("no receipt"))).await;
}

#[tokio::test]
async fn zero_nonbridge_cannot_extend_grace_with_a_status_string() {
    let codex = "type='codex_ws'; ws_url='ws://127.0.0.1:19997'";
    exercise(codex, Signal(WAIT), None).await;
}

#[tokio::test]
async fn zero_invalid_wait_signal_at_initial_and_repeated_checks_halts() {
    for signal in [
        Signal("not waiting_on_user: fake"),
        Signal("waiting_on_user:   "),
        Signal("waiting_on_user:\nforged"),
        WrongMarker(false),
        WrongMarker(true),
        Unavailable,
    ] {
        exercise(BRIDGE, signal, None).await;
        exercise(BRIDGE, Signal(WAIT), Some(signal)).await;
    }
}
