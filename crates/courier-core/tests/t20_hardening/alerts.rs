use super::*;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicUsize, Ordering};

#[tokio::test]
async fn codex_metadata_deferrals_reach_configured_threshold_and_resolve() {
    let attempts = AtomicUsize::new(0);
    let (ws_url, calls) = codex::serve(move |method, _| {
        let attempt = attempts.fetch_add(usize::from(method == "initialize"), Ordering::SeqCst);
        Some(match method {
            "initialize" => json!({}),
            "thread/read" if attempt < 4 => {
                json!({"error":{"code":-32000, "message":"private diagnostic"}})
            }
            "thread/read" => codex::read(SESSION, json!({"type":"idle"})),
            "thread/resume" => codex::resume(SESSION),
            _ => json!({"turn":{"id":"ok", "status":"inProgress"}}),
        })
    })
    .await;
    let adapter = AdapterConfig::CodexWs { ws_url, timeout_ms: 15_000, writable_roots: Vec::new() };
    let mut b = Bench::real(courier_testkit::short_tempdir(), adapter, |config| {
        publish(config);
        config.alerts.failure_threshold = 2;
    });
    b.letter("TASK-METADATA.md", "work");
    let now = current_epoch_ms();
    for (i, expected) in [0, 1, 1, 2].into_iter().enumerate() {
        b.tick(now + i as i64 * STEP).await;
        assert_eq!(published(&b).len(), expected);
    }
    let calls = calls.lock().unwrap();
    let methods: Vec<_> = calls.iter().map(|(method, _)| method.as_str()).collect();
    let refused = ["initialize", "thread/read"];
    let last = ["initialize", "thread/read", "thread/resume", "turn/start"];
    assert_eq!(methods, [&refused[..], &refused, &refused, &last].concat());
    for (_, params) in calls.iter().filter(|(method, _)| method == "thread/read") {
        assert_eq!(*params, json!({"threadId":SESSION, "includeTurns":false}));
    }
    let notices = published(&b);
    assert!(notices[0].0.starts_with("COURIER-ALERT-box-delivery-failing-"));
    assert!(notices[1].0.starts_with("COURIER-RESOLVED-box-delivery-failing-"));
    let body = &notices[0].1;
    assert!(body.contains("proven_not_sent") && body.contains("consecutive failures: 2"));
    assert!(!body.contains("private diagnostic"));
}

#[tokio::test]
async fn t20_1a_proven_not_sent_streak_alerts_once_then_reminds_then_resolves() {
    let mut b = watched(&[ProvenNotSent]);
    b.letter("TASK-A.md", "task body");
    let t0 = current_epoch_ms();
    steps(&mut b, t0, 0..2).await;
    assert!(published(&b).is_empty(), "the threshold is 3");
    steps(&mut b, t0, 2..3).await;
    let first = published(&b);
    assert_eq!(first.len(), 1, "{first:?}");
    let (name, body) = &first[0];
    assert!(name.starts_with("COURIER-ALERT-box-delivery-failing-"));
    let file = fs::metadata(chief(b.engine.config()).join(name)).unwrap();
    // The scanner skips files of mode 0600.
    assert_eq!(file.permissions().mode() & 0o777, 0o644);
    assert!(body.contains("agent-a-w1") && body.contains("agent-a"));
    assert!(!body.contains("task body"), "copy of a letter");
    steps(&mut b, t0, 3..40).await;
    assert_eq!(published(&b).len(), 1, "within the remind window");
    let remind = t0 + 2 * STEP + 3_600_000;
    b.tick(remind + 1).await;
    assert_eq!(published(&b).len(), 2);
    b.recipient.script().outcomes.push_back(VerifiedStarted);
    b.tick(remind + STEP).await;
    assert!(count(&b, "COURIER-RESOLVED-box-delivery-failing-") > 0);
    assert_eq!(b.snap(t0 + 4_000_000).consecutive_failures, 0);
}

/// The second step has two batches ready. A failure of the target stops the round.
#[tokio::test]
async fn t20_1b_proven_not_sent_does_not_hammer_other_queued_batches_in_same_tick() {
    let mut b = private(&[ProvenNotSent], 0);
    let t0 = current_epoch_ms();
    for i in 0..2 {
        b.letter(&format!("TASK-{i}.md"), "work");
        b.tick(t0 + i * STEP).await;
    }
    assert_eq!(b.calls().len(), 2, "one attempt per tick");
}

#[tokio::test]
async fn t20_1c_failed_alert_write_is_retried_not_marked_emitted() {
    let mut b = private(&[ProvenNotSent], 0);
    let missing = chief(b.engine.config());
    b.reopen(|config| config.alerts.dir = Some(missing.clone()));
    b.letter("TASK-A.md", "work");
    let t0 = current_epoch_ms();
    steps(&mut b, t0, 0..3).await;
    assert!(!missing.exists(), "the courier never creates it");
    fs::create_dir(&missing).unwrap();
    steps(&mut b, t0, 3..4).await;
    assert_eq!(published(&b).len(), 1, "retried on the next tick");
}

#[tokio::test]
async fn t20_1d_halted_target_still_reminds_despite_early_return() {
    let mut b = watched(&[DeliveryUncertain]);
    let t0 = current_epoch_ms();
    for i in 0..3 {
        b.letter(&format!("TASK-{i}.md"), "work");
        b.tick(t0 + i * 10_000).await;
    }
    assert!(b.halted());
    let first = published(&b);
    let halted = first.iter().find(|(name, _)| name.starts_with("COURIER-ALERT-box-circuit-halted-"));
    let body = &halted.unwrap().1;
    for part in ["unconfirmed letters", "TASK-0.md"] {
        assert!(body.contains(part), "{body}");
    }
    b.tick(t0 + 20_000 + 3_600_001).await;
    assert!(published(&b).len() > first.len(), "no reminder");
}

/// Progress markers reset the counters on every check, but not the age of the batch.
#[tokio::test]
async fn t20_1e_stale_unconfirmed_batch_alerts_even_when_progress_markers_reset_counters() {
    let mut b = watched(&[TransportAccepted]);
    b.reopen(|config| {
        config.alerts.stale_batch_alert_secs = 600;
        config.confirm_grace_secs = 86_400;
    });
    b.recipient.script().marker_seq = Some(0);
    b.letter("TASK-A.md", "work");
    let t0 = current_epoch_ms();
    for i in 0..12 {
        b.tick(t0 + i * 60_000).await;
    }
    assert!(count(&b, "COURIER-ALERT-box-stale-undelivered-") > 0);
}

/// The inbox comes and goes ten times inside one remind window.
#[tokio::test]
async fn t20_1g_flapping_condition_stays_bounded_by_remind_window() {
    let mut b = watched(&[]);
    let gone = b.inbox.with_extension("gone");
    let t0 = current_epoch_ms();
    b.tick(t0).await;
    for i in 0..10 {
        let base = t0 + i * 300_000;
        fs::rename(&b.inbox, &gone).unwrap();
        b.tick(base + 1_000).await;
        fs::rename(&gone, &b.inbox).unwrap();
        b.tick(base + 2_000).await;
    }
    let notices = published(&b);
    assert!(notices.iter().any(|(name, _)| name.contains("scan-unavailable")));
    assert!(notices.len() <= 2, "{notices:?}");
}

#[test]
fn t20_1f_alert_config_validation() {
    let b = private(&[], 0);
    let good = b.engine.config();
    let valid = |change: &dyn Fn(&mut AlertConfig)| {
        let mut config = good.clone();
        change(&mut config.alerts);
        config.validate().is_ok()
    };
    // The inbox of the chief is the very point of the setting; the private state is not.
    assert!(valid(&|alerts| alerts.dir = Some(b.inbox.clone())));
    assert!(!valid(&|alerts| alerts.dir = Some("relative/dir".into())));
    assert!(!valid(&|alerts| alerts.dir = Some(b.state("alerts-out"))));
    assert!(!valid(&|alerts| alerts.failure_threshold = 0));
    assert!(!valid(&|alerts| alerts.remind_after_secs = 0));
}
