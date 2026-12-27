use super::*;

fn sent(status: &str) -> Value {
    json!({"status":status, "threadId":SESSION, "windowId":2, "threadTitle":"x"})
}

#[tokio::test]
async fn submitted_send_uses_stdin_without_force_and_is_witnessed() {
    let d = Desk::new(true);
    d.answers("ls", 0, thread(SESSION, "completed", 100));
    d.answers("send", 0, sent("submitted"));
    let adapter = d.adapter("cli");
    let outcome = adapter.deliver(&letter("batch-1")).await.unwrap();
    assert_eq!(outcome.kind, TransportAccepted);
    let marker = outcome.turn_id.unwrap();
    assert_eq!(marker, "gbd:s:100:batch-1");
    let args = d.log("send.args");
    assert!(args.contains("--stdin") && args.contains("--json") && !args.contains("--force"));
    assert!(!args.contains("pointer"), "the text must not show in the process list");
    assert_eq!(d.log("send.stdin"), letter("").pointer_text);
    assert!(!check(&adapter, "batch-1", &marker).await.started);
    d.answers("ls", 0, thread(SESSION, "running", 100));
    let answer = check(&adapter, "batch-1", &marker).await;
    assert!(answer.started);
    assert_eq!(answer.external_progress_marker, Some(marker));
}

/// Without a live bridge the CLI is not even called: it would open the app.
#[tokio::test]
async fn bridge_unavailable_is_proven_not_sent_and_never_calls_send() {
    let error =
        json!({"status":"error", "message":"no running Grok Build desktop instance found (is the app open?)"});
    let listed = thread(SESSION, "completed", 100);
    for (live, cli, code, body, called) in [
        (true, "cli", 1, error, "ls\n"),
        (false, "cli", 0, listed.clone(), ""),
        (true, "no-such-cli", 0, listed, ""),
    ] {
        let d = Desk::new(live);
        d.answers("ls", code, body);
        let outcome = d.adapter(cli).deliver(&letter("batch-2")).await.unwrap();
        assert_eq!(outcome.kind, ProvenNotSent);
        assert_eq!(outcome.evidence.contains("CLI not spawned"), !live, "{}", outcome.evidence);
        assert_eq!(d.log("cli.log"), called);
    }
}

#[tokio::test]
async fn busy_or_missing_thread_does_not_send() {
    let d = Desk::new(true);
    for (threads, expected) in [(thread(SESSION, "running", 100), SessionBusy), (json!([]), SessionNotLoaded)] {
        d.answers("ls", 0, threads);
        let outcome = d.adapter("cli").deliver(&letter("b")).await.unwrap();
        assert_eq!(outcome.kind, expected);
    }
    assert_eq!(d.log("cli.log"), "ls\nls\n");
}

#[tokio::test]
async fn send_timeout_status_is_uncertain_and_queued_is_witnessed_after_turn_end() {
    let d = Desk::new(true);
    let adapter = d.adapter("cli");
    d.answers("ls", 0, thread(SESSION, "idle", 100));
    d.answers("send", 1, json!({"status":"timeout"}));
    let outcome = adapter.deliver(&letter("b3")).await.unwrap();
    assert_eq!((outcome.kind, outcome.turn_id), (DeliveryUncertain, None));
    d.answers("send", 0, sent("queued"));
    let outcome = adapter.deliver(&letter("b4")).await.unwrap();
    assert_eq!(outcome.kind, Queued);
    let marker = outcome.turn_id.unwrap();
    for (status, updated, started) in [("running", 150, false), ("completed", 200, true)] {
        d.answers("ls", 0, thread(SESSION, status, updated));
        assert_eq!(check(&adapter, "b4", &marker).await.started, started);
    }
}
