use super::*;
use courier_testkit::{set_modified, target, Recipient};
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

/// A notice outside the state directory carries categories and counts, never diagnostics.
#[tokio::test]
async fn t20r2_4a_external_alerts_never_carry_private_diagnostics() {
    let mut b = watched(&[ProvenNotSent]);
    b.recipient.script().evidence = Some("stderr: PRIVATE-DIAG-7f3a token=abc".into());
    b.letter("TASK-A.md", "work");
    let t0 = current_epoch_ms();
    steps(&mut b, t0, 0..3).await;
    let remind = t0 + 2 * STEP + 3_600_001;
    b.tick(remind).await;
    b.recipient.script().outcomes.push_back(VerifiedStarted);
    b.tick(remind + STEP).await;
    assert!(count(&b, "COURIER-RESOLVED-") > 0);
    let notices = published(&b);
    // The first one, a reminder and the end.
    assert!(notices.len() >= 3, "{notices:?}");
    for (name, body) in &notices {
        let private = body.contains("PRIVATE-DIAG") || body.contains("token=");
        assert!(!private, "{name}: {body}");
    }
    assert!(notices[0].0.starts_with("COURIER-ALERT-"));
    assert!(notices[0].1.contains("proven_not_sent"));
}

/// The process ends between writing a notice and recording it. If the controller has moved the
/// notice away by then, a second copy is byte-identical, so the receiving side drops it.
#[tokio::test]
async fn t20r2_5a_crash_between_alert_write_and_record_does_not_duplicate() {
    for consumed in [false, true] {
        let mut b = watched(&[SessionWaitingOnUser]);
        b.letter("TASK-A.md", "work");
        b.engine.debug_inject_fault_after_alert_write();
        let t0 = current_epoch_ms();
        b.tick(t0).await;
        let first = published(&b);
        assert_eq!(first.len(), 1, "{first:?}");
        if consumed {
            let notice = chief(b.engine.config()).join(&first[0].0);
            fs::rename(notice, b.tmp.path().join("consumed")).unwrap();
        }
        b.restart();
        steps(&mut b, t0, 1..3).await;
        let mut alerts = published(&b);
        alerts.retain(|(name, _)| name.starts_with("COURIER-ALERT-"));
        if !consumed || !alerts.is_empty() {
            assert_eq!(alerts, first, "consumed={consumed}");
        }
    }
}

/// Settling a batch and counting the failure happen together or not at all.
#[tokio::test]
async fn t20r2_6a_crash_between_settle_and_failure_count_stays_consistent() {
    let mut b = private(&[DeliveryUncertain], 0);
    b.letter("TASK-A.md", "work");
    let t0 = current_epoch_ms();
    b.engine.ledger_mut().debug_inject_fault_before_failure_accounting();
    let _ = b.engine.tick_target("box", t0).await;
    b.restart();
    let health = b.snap(t0 + 1_000);
    assert_eq!(health.consecutive_failures, 0);
    assert_eq!(health.rate_used_in_window, 1);
    let history = b.history();
    assert_eq!(history.last().unwrap().to_stage, DeliveryStage::Dispatching);
    // The settlement was undone. The restart records the doubt once and sends nothing.
    b.tick(t0 + STEP).await;
    let health = b.snap(t0 + STEP);
    assert_eq!(health.consecutive_failures, 1);
    assert_eq!(health.rate_used_in_window, 1);
    assert_eq!(health.queued_batches, 0);
    assert!(health.halted);
    assert_eq!(b.calls().len(), 1);
}

#[tokio::test]
async fn t20r2_m1_tick_all_isolates_a_failing_target() {
    let mut b = Bench::new(&[DeliveryUncertain], |config| {
        let first = &config.targets[0];
        let inbox = first.inbox_dir.with_file_name("second");
        config.targets.push(target("second", &inbox, first.adapter.clone()));
    });
    let second = Recipient::new(&[]);
    b.engine.set_adapter_override("second", second.clone());
    b.letter("TASK-A.md", "a");
    b.letter("../second/TASK-B.md", "b");
    b.engine.ledger_mut().debug_inject_fault_before_failure_accounting();
    let _ = b.engine.tick_all(current_epoch_ms()).await;
    assert_eq!(second.calls().len(), 1, "the second target is still served");
}

/// The directory of the notices is itself an inbox of the courier. A notice written again after
/// a crash has the same name and bytes, so it does not wake the controller twice.
#[tokio::test]
async fn t20r2_5b_receiving_courier_dedups_rewritten_notice() {
    let mut b = Bench::new(&[SessionWaitingOnUser], |config| {
        publish(config);
        let adapter = config.targets[0].adapter.clone();
        config.targets.push(target("chief", &chief(config), adapter));
    });
    let controller = Recipient::new(&[]);
    b.engine.set_adapter_override("chief", controller.clone());
    b.letter("TASK-A.md", "work");
    b.engine.debug_inject_fault_after_alert_write();
    let t0 = current_epoch_ms();
    b.engine.tick_all(t0).await.unwrap();
    assert_eq!(controller.calls().len(), 1, "woken once by the notice");
    for (name, _) in published(&b) {
        let notice = chief(b.engine.config()).join(&name);
        fs::rename(notice, b.tmp.path().join(name)).unwrap();
    }
    b.restart();
    b.engine.set_adapter_override("chief", controller.clone());
    for i in 1..3 {
        b.engine.tick_all(t0 + i * STEP).await.unwrap();
    }
    assert_eq!(published(&b).len(), 1, "the notice is written once more");
    assert_eq!(controller.calls().len(), 1, "but not delivered again");
}

/// A private notice staged before a crash is written anew for an inbox outside.
#[tokio::test]
async fn t20r3_4b_staged_private_notice_is_rerendered_for_external_destination() {
    let mut b = private(&[ProvenNotSent], 0);
    b.recipient.script().evidence = Some("stderr: PRIVATE-DIAG-9c1e token=abc".into());
    b.letter("TASK-A.md", "work");
    let t0 = current_epoch_ms();
    steps(&mut b, t0, 0..2).await;
    b.engine.debug_inject_fault_after_alert_write();
    steps(&mut b, t0, 2..3).await;
    b.reopen(publish);
    steps(&mut b, t0, 3..4).await;
    let notices = published(&b);
    assert!(!notices.is_empty(), "the staged notice is lost");
    for (name, body) in &notices {
        let private = body.contains("PRIVATE-DIAG") || body.contains("token=");
        assert!(!private, "{name}: {body}");
        let file = fs::metadata(chief(b.engine.config()).join(name)).unwrap();
        assert_eq!(file.permissions().mode() & 0o777, 0o644);
    }
}

/// The interrupted dispatch runs in a child that exits without closing its ledger.
#[tokio::test]
async fn cutover_restart_never_replays_an_interrupted_dispatch() {
    const CONFIG: &str = "COURIER_CUTOVER_TEST_CONFIG";
    const AFTER: &str = "COURIER_CUTOVER_TEST_AFTER_TRANSPORT";
    if let Some(path) = std::env::var_os(CONFIG).map(PathBuf::from) {
        let config = CourierConfig::load_from_path(&path).unwrap();
        let recipient = Recipient::new(&[]);
        let mut engine = CourierEngine::new(config).unwrap();
        engine.set_adapter_override("box", recipient.clone());
        engine.debug_inject_dispatch_fault(std::env::var(AFTER).unwrap() == "true");
        let error = engine.tick_target("box", current_epoch_ms()).await.unwrap_err();
        assert!(error.to_string().contains("injected crash"));
        let calls = recipient.calls().len().to_string();
        fs::write(path.with_extension("calls"), calls).unwrap();
        std::process::exit(91);
    }
    for after in [false, true] {
        let mut b = private(&[], 60);
        let path = b.tmp.path().join("config.toml");
        b.engine.config().save_to_path(&path).unwrap();
        b.letter("TASK-INTERRUPTED.md", "work");
        let name = "cutover::cutover_restart_never_replays_an_interrupted_dispatch";
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name])
            .env(CONFIG, &path)
            .env(AFTER, after.to_string())
            .output()
            .unwrap();
        assert_eq!(child.status.code(), Some(91), "{child:?}");
        let calls = fs::read_to_string(path.with_extension("calls")).unwrap();
        assert_eq!(calls, usize::from(after).to_string());
        b.recipient.script().marker_seq = Some(0);
        b.restart();
        let now = current_epoch_ms();
        let history = b.history();
        let reserved = history.last().unwrap();
        assert_eq!(reserved.to_stage, DeliveryStage::Dispatching);
        assert_eq!(b.load(now).2, 1);
        b.letter("TASK-WAITING.md", "work");
        for time in [now + 1, now + 60_001] {
            assert!(b.tick(time).await.circuit_halted);
            assert!(b.calls().is_empty());
            assert_eq!(b.load(time).2, 1);
        }
        b.engine.manual_unhalt("box", false, now + 61_000).unwrap();
        let sent = b.tick(now + 62_000).await.dispatched_batches;
        assert_eq!(sent.len(), 1);
        assert_ne!(sent[0].0, reserved.batch_id);
        assert_eq!(b.calls().len(), 1);
    }
}

#[tokio::test]
async fn cutover_only_proven_no_send_releases_its_reservation() {
    let mut b = private(&[ProvenNotSent, DeliveryUncertain], 0);
    let now = current_epoch_ms();
    b.letter("TASK-RETRY.md", "work");
    let first = b.tick(now).await.dispatched_batches;
    assert_eq!(first[0].1, DeliveryStage::Queued);
    assert_eq!(b.load(now).2, 0);
    let retry = b.tick(now + STEP).await;
    let expected = (first[0].0.clone(), DeliveryStage::DeliveryUncertain);
    assert_eq!(retry.dispatched_batches[0], expected);
    assert_eq!(b.load(now + STEP).2, 1);
    assert!(retry.circuit_halted);
}

/// Two old deliveries wait for their start. A marker of another turn releases neither, and new
/// letters, urgent ones too, stay behind until the last of them has its own.
#[tokio::test]
async fn cutover_late_start_confirms_only_the_matching_batch() {
    let mut b = private(&[], 60);
    let now = 1_700_000_000_000;
    let ids = [
        b.accepted_before("TASK-FIRST.md", Some("legacy-first"), now),
        b.accepted_before("TASK-SECOND.md", Some("legacy-second"), now + 1),
    ];
    assert_ne!(ids[0], ids[1]);
    b.restart();
    let pending = b.waiting();
    let waiting: Vec<_> = pending.iter().map(|p| &p.batch_id).collect();
    assert_eq!(waiting, ids.each_ref());
    assert!(pending.iter().all(|p| p.stage == DeliveryStage::TransportAccepted));
    let recipient = b.recipient.clone();
    let report = |marker: &str| {
        let mut script = recipient.script();
        script.started = true;
        script.marker = Some(marker.into());
    };
    report("unrelated-turn");
    b.letter("TASK-NEXT.md", "work");
    let blocked = b.tick(now + 2).await;
    assert!(blocked.dispatched_batches.is_empty());
    let normal = blocked.frozen_batch_id.unwrap();
    assert_eq!(b.load(now + 2).0, 2);
    b.letter("URGENT-NEXT.md", "work");
    report("legacy-first");
    let late = b.tick(now + 3).await;
    let urgent = late.frozen_batch_id.unwrap();
    let started = |id: &String| (id.clone(), DeliveryStage::VerifiedStarted);
    assert_eq!(late.dispatched_batches, [started(&ids[0])]);
    let remaining = b.waiting();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].batch_id, ids[1]);
    assert_eq!(remaining[0].turn_id.as_deref(), Some("legacy-second"));
    assert!(b.tick(now + 4).await.dispatched_batches.is_empty());
    assert_eq!(b.load(now + 4), (1, 2, 2));
    assert!(b.calls().is_empty());
    report("legacy-second");
    let released = [&ids[1], &urgent, &normal].map(started);
    assert_eq!(b.tick(now + 5).await.dispatched_batches, released);
    let pointers = b.recipient.pointers();
    assert_eq!(pointers.len(), 2);
    assert!(pointers[0].contains("URGENT-NEXT.md"));
    assert!(pointers[1].contains("TASK-NEXT.md"));
    assert!(b.tick(now + 6).await.dispatched_batches.is_empty());
    assert_eq!(b.calls().len(), 2);
    assert_eq!(b.load(now + 6), (0, 0, 4));
}

#[tokio::test]
async fn cutover_running_engine_detects_a_truncated_ledger_before_dispatch() {
    let mut b = private(&[], 60);
    let now = current_epoch_ms();
    b.engine.tick_all(now).await.unwrap();
    let ledger = fs::File::options().write(true).open(b.state("ledger.db")).unwrap();
    ledger.set_len(2048).unwrap();
    b.letter("TASK-UNSENT.md", "work");
    let error = b.engine.tick_all(now + 1).await.unwrap_err().to_string();
    assert!(error.contains("restore a verified SQLite backup"));
    assert!(b.calls().is_empty());
}

/// Without a limit an old letter is delivered; with one it is not, while a fresh one is.
#[tokio::test]
async fn max_notify_age_suppresses_only_stale_letters_and_only_when_set() {
    for (limit, expected) in [(Some(3_600), "TASK-FRESH.md"), (None, "TASK-STALE.md")] {
        let mut b = private(&[], 60);
        b.reopen(|config| {
            config.debounce_ms = 0;
            config.max_notify_age_secs = limit;
        });
        let now = 1_700_000_000;
        let stale = b.letter("TASK-STALE.md", "old");
        set_modified(&stale, Duration::from_secs(now - 7_200));
        if limit.is_some() {
            let fresh = b.letter("TASK-FRESH.md", "new");
            set_modified(&fresh, Duration::from_secs(now - 10));
        }
        let now = now as i64 * 1_000;
        assert_eq!(b.tick(now).await.dispatched_batches.len(), 1);
        assert_eq!(b.calls().len(), 1);
        assert_eq!(b.calls()[0].files.len(), 1);
        assert_eq!(b.calls()[0].files[0].name, expected);
        assert!(b.tick(now + 5_000).await.dispatched_batches.is_empty());
        assert_eq!(b.calls().len(), 1);
    }
}
