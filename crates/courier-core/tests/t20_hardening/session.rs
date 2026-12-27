use super::*;

#[test]
fn t20_2a_wire_status_strings_parse() {
    for (text, kind) in [
        ("session_busy", SessionBusy),
        ("session_waiting_on_user", SessionWaitingOnUser),
        ("session_not_loaded", SessionNotLoaded),
        ("session_not_found", SessionNotFound),
        ("session_archived", SessionArchived),
    ] {
        let parsed: AdapterOutcomeKind = serde_json::from_value(json!(text)).unwrap();
        assert_eq!(parsed, kind);
    }
}

#[tokio::test]
async fn t20_2b_busy_defers_without_rate_or_failure_and_alerts_when_stuck() {
    let mut b = watched(&[SessionBusy]);
    b.letter("TASK-A.md", "work");
    let t0 = current_epoch_ms();
    steps(&mut b, t0, 0..20).await;
    let health = b.snap(t0 + 20 * STEP);
    assert_eq!(health.session_state, "busy");
    assert_eq!(health.consecutive_failures, 0, "busy is not a failure");
    assert_eq!(health.rate_used_in_window, 0, "busy costs no quota");
    assert_eq!(health.queued_batches, 1, "the letter is not lost");
    assert!(published(&b).is_empty(), "under busy_alert_after_secs");
    b.tick(t0 + 1_800_000 + STEP).await;
    assert!(count(&b, "COURIER-ALERT-box-session-busy-stuck-") > 0);
}

#[tokio::test]
async fn t20_2c_not_found_parks_target_keeps_letter_and_alerts_immediately() {
    let mut b = watched(&[SessionNotFound]);
    b.letter("TASK-A.md", "work");
    let t0 = current_epoch_ms();
    let report = b.tick(t0).await;
    let started = |(_, stage): &(String, DeliveryStage)| *stage == DeliveryStage::VerifiedStarted;
    assert!(!report.dispatched_batches.iter().any(started));
    assert!(count(&b, "COURIER-ALERT-box-session-not-found-") > 0);
    steps(&mut b, t0, 1..5).await;
    assert_eq!(b.calls().len(), 1, "a parked target stops trying");
    let health = b.snap(t0 + 400_000);
    assert_eq!(health.session_state, "not_found");
    assert!(health.halted);
    assert_eq!(health.queued_batches, 1, "the letter is kept");
    assert_eq!(health.rate_used_in_window, 0);
    b.engine.manual_unhalt("box", false, t0 + 500_000).unwrap();
    b.recipient.script().outcomes.push_back(VerifiedStarted);
    b.tick(t0 + 561_000).await;
    let health = b.snap(t0 + 561_000);
    assert_eq!(health.session_state, "ok");
    assert_eq!(health.queued_batches, 0);
}

#[tokio::test]
async fn t20_session_alerts_follow_state_and_failure_threshold() {
    for (kind, ticks, event) in [
        (SessionArchived, 1, "session-archived"),
        (SessionNotLoaded, 3, "delivery-failing"),
        (SessionWaitingOnUser, 1, "session-waiting-on-user"),
    ] {
        let mut b = watched(&[kind]);
        b.letter("TASK-A.md", "work");
        let t0 = current_epoch_ms();
        steps(&mut b, t0, 0..ticks).await;
        let notice = format!("COURIER-ALERT-box-{event}-");
        assert!(count(&b, &notice) > 0, "{event}");
        if ticks == 3 {
            let health = b.snap(t0 + 200_000);
            assert_eq!(health.session_state, "not_loaded");
            assert_eq!(health.consecutive_failures, 3);
            assert_eq!(health.queued_batches, 1);
        }
    }
}

#[tokio::test]
async fn t20_2g_reload_with_new_session_id_unparks_target() {
    let mut b = private(&[SessionNotFound], 0);
    b.letter("TASK-A.md", "work");
    let t0 = current_epoch_ms();
    b.tick(t0).await;
    assert!(b.halted());
    let session = "00000000-0000-4000-8000-0000000000bb";
    b.reload(t0 + 1_000, |config| config.targets[0].session_id = session.into());
    assert!(!b.halted());
    b.recipient.script().outcomes.push_back(VerifiedStarted);
    b.tick(t0 + 62_000).await;
    assert_eq!(b.calls().len(), 2);
}

#[tokio::test]
async fn t20_2i_session_state_does_not_stay_stale_after_other_outcomes() {
    for (first, state, event) in [
        (SessionBusy, "busy", "session-busy-stuck"),
        (SessionWaitingOnUser, "waiting_on_user", "session-waiting-on-user"),
    ] {
        let mut b = watched(&[first, ProvenNotSent]);
        b.letter("TASK-A.md", "work");
        let t0 = current_epoch_ms();
        steps(&mut b, t0, 0..40).await;
        assert_ne!(b.snap(t0 + 40 * STEP).session_state, state);
        let notice = format!("COURIER-ALERT-box-{event}-");
        assert!(count(&b, &notice) <= 1, "{event}");
    }
}

#[tokio::test]
async fn t20_3a_pointer_line_carries_role_and_controller() {
    let mut b = private(&[VerifiedStarted], 0);
    b.letter("TASK-A.md", "work");
    b.tick(current_epoch_ms()).await;
    let pointers = b.recipient.pointers();
    assert_eq!(pointers.len(), 1);
    assert!(!pointers[0].contains('\n'), "single line");
    for part in ["role=agent-a-w1", "controller=agent-a", "[agent-courier|box]"] {
        assert!(pointers[0].contains(part), "{}", pointers[0]);
    }
}

#[tokio::test]
async fn t20_3b_role_applies_to_batches_frozen_before_role_was_configured() {
    let mut b = Bench::new(&[ProvenNotSent, VerifiedStarted], |_| ());
    b.letter("TASK-A.md", "work");
    let t0 = current_epoch_ms();
    b.tick(t0).await;
    assert!(!b.recipient.pointers()[0].contains("role="));
    b.reload(t0 + 1_000, identify);
    b.tick(t0 + STEP).await;
    assert!(b.recipient.pointers()[1].contains("role=agent-a-w1"));
}

#[test]
fn t20_3c_role_and_controller_are_validated() {
    let b = private(&[], 0);
    let valid = |role: Option<&str>, controller: Option<&str>| {
        let mut config = b.engine.config().clone();
        config.targets[0].role = role.map(Into::into);
        config.targets[0].controller = controller.map(Into::into);
        config.validate().is_ok()
    };
    let long = "x".repeat(65);
    for bad in ["two\nlines", "-leading-dash", "has space", "brack]et", "", &long] {
        assert!(!valid(Some(bad), Some("agent-a")), "role {bad:?}");
        assert!(!valid(Some("agent-a-w1"), Some(bad)), "controller {bad:?}");
    }
    assert!(valid(Some("被控端1"), Some("agent-a")));
    assert!(!valid(Some("被控端1"), None), "a role needs its controller");
}

/// Progress markers never lift the park of an invalid session.
#[tokio::test]
async fn t20r2_2a_archived_park_survives_progress_markers() {
    let mut b = private(&[SessionArchived], 0);
    b.recipient.script().marker_seq = Some(0);
    b.letter("TASK-A.md", "work");
    let t0 = current_epoch_ms();
    steps(&mut b, t0, 0..6).await;
    assert_eq!(b.calls().len(), 1, "sent to an archived session");
    let health = b.snap(t0 + 400_000);
    assert!(health.halted, "park kept");
    assert_eq!(health.session_state, "archived");
    assert_eq!(b.load(t0 + 400_000), (0, 1, 0));
}

/// The old delivery predates the park. Its late result settles that row and leaves the park.
#[tokio::test]
async fn t20r2_2b_old_pending_result_does_not_rewrite_park() {
    for verified in [true, false] {
        let mut b = private(&[VerifiedStarted], 120);
        let t0 = 1_700_000_000_000;
        let old = b.accepted_before("TASK-OLD.md", Some("old-turn"), t0);
        b.letter("TASK-NEW.md", "work");
        let new = b.freeze("TASK-NEW.md");
        let ledger = b.engine.ledger_mut();
        assert!(ledger.enqueue_frozen_batch(&new, t0 + STEP).unwrap());
        ledger.park_session_invalid("box", &new.batch_id, "not_found", "legacy park", t0 + STEP).unwrap();
        b.restart();
        let pending = b.waiting();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].turn_id.as_deref(), Some("old-turn"));
        assert_eq!(pending[0].files[0].name, "TASK-OLD.md");
        let parked = b.snap(t0 + STEP);
        assert!(parked.halted);
        assert_eq!(parked.session_state, "not_found");
        assert_eq!(parked.halted_at_ms, Some(t0 + STEP));
        assert_eq!(b.load(t0 + STEP), (1, 1, 1));
        assert!(b.tick(t0 + 119_999).await.dispatched_batches.is_empty());
        assert_eq!(b.load(t0 + 119_999).0, 1);
        // A matching start at the deadline wins over the expiry.
        let expected = if verified {
            b.recipient.script().started = true;
            DeliveryStage::VerifiedStarted
        } else {
            DeliveryStage::DeliveryUncertain
        };
        let settled = b.tick(t0 + 120_000).await.dispatched_batches;
        assert_eq!(settled, [(old, expected)]);
        for i in 2..6 {
            assert!(b.tick(t0 + i * STEP).await.dispatched_batches.is_empty());
        }
        let health = b.snap(t0 + 400_000);
        assert_eq!(b.load(t0 + 400_000), (0, 1, 1));
        assert_eq!(health.session_state, "not_found", "verified={verified}");
        assert!(health.halted, "verified={verified}");
        assert_eq!(health.halted_at_ms, parked.halted_at_ms);
        assert_eq!(health.halt_reason, parked.halt_reason);
        assert!(health.halt_reason.unwrap().contains("not_found"));
        assert!(b.calls().is_empty());
    }
}
