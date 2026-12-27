//! The adapter sends only into a thread that both `thread/read` and `thread/resume` prove idle.

use super::*;
use courier_core::adapter::build_adapter;
use std::sync::{Arc, Mutex};

const OTHER: &str = "00000000-0000-4000-8000-000000000023";

fn idle() -> Value {
    let read = codex::read(SESSION, json!({"type":"idle"}));
    set(read, "thread/sessionId", json!(OTHER))
}

fn resumed() -> Value {
    set(codex::resume(SESSION), "thread/sessionId", json!(OTHER))
}

fn set(mut reply: Value, path: &str, value: Value) -> Value {
    *path.split('/').fold(&mut reply, |at, key| &mut at[key]) = value;
    reply
}

const STATUS: &str = "thread/status";
const FLAGS: &str = "thread/status/activeFlags";

fn rpc_error(message: &str) -> Value {
    json!({"error":{"code":-32600, "message":message}})
}

/// The error that says the thread is only stored, and the one that says it is gone.
fn not_loaded() -> Value {
    rpc_error(&format!("thread not loaded: {SESSION}"))
}

fn gone() -> Value {
    rpc_error(&format!("no rollout found for thread id {SESSION}"))
}

/// The methods called after the handshake, each of them for this thread.
fn trace(calls: &codex::Calls) -> Vec<String> {
    let calls = std::mem::take(&mut *calls.lock().unwrap());
    let after = calls.into_iter().filter(|(method, _)| method != "initialize");
    after
        .map(|(method, params)| {
            assert_eq!(params["threadId"], SESSION);
            match method.as_str() {
                "thread/read" => assert_eq!(params["includeTurns"], false),
                "thread/resume" => assert_eq!(params["excludeTurns"], true),
                _ => (),
            }
            method
        })
        .collect()
}

const READ: &[&str] = &["thread/read"];
const RESUME: &[&str] = &["thread/read", "thread/resume"];
const START: &[&str] = &["thread/read", "thread/resume", "turn/start"];

async fn check(read: &Value, resume: &Value, expected: AdapterOutcomeKind, methods: &[&str]) {
    let (first, second) = (read.clone(), resume.clone());
    let (url, calls) = codex::serve(move |method, _| {
        Some(match method {
            "thread/read" => first.clone(),
            "thread/resume" => second.clone(),
            "turn/start" => json!({"turn":{"id":"turn-1", "status":"inProgress", "items":[]}}),
            _ => json!({}),
        })
    })
    .await;
    let adapter = build_adapter(&codex_ws(&url)).unwrap();
    let outcome = adapter.deliver(&deliver_request(SESSION)).await.unwrap();
    assert_eq!(outcome.kind, expected, "{read} {resume}");
    assert_eq!(trace(&calls), methods, "{read} {resume}");
}

#[tokio::test]
async fn a_read_that_proves_no_idle_thread_stops_there() {
    let error = format!("thread not loaded: {SESSION}");
    for read in [
        rpc_error("temporary read unavailable"),
        rpc_error(&format!("thread not loaded: {OTHER}")),
        rpc_error(&format!("{error} (unrelated)")),
        json!({"error":{"code":-32000, "message":error}}),
        json!({"error":{"code":-32600, "message":error}, "result":{}}),
        rpc_error(&format!("no rollout found for thread id {SESSION}000")),
        json!({"status":"idle"}),
        set(idle(), "status", json!("active")),
        set(idle(), STATUS, Value::Null),
        set(idle(), STATUS, json!({})),
        set(idle(), STATUS, json!({"type":"future"})),
        set(idle(), STATUS, json!({"type":"systemError"})),
        set(idle(), FLAGS, json!("invalid")),
        set(idle(), "thread/turns", Value::Null),
        set(idle(), "thread/turns", json!([{}])),
        set(idle(), "thread/turns", json!([{"status":"future"}])),
        set(idle(), "thread/turns", json!("invalid")),
    ] {
        check(&read, &resumed(), ProvenNotSent, READ).await;
    }
    check(&gone(), &resumed(), SessionNotFound, READ).await;
    let active = |flags| set(idle(), STATUS, json!({"type":"active", "activeFlags":flags}));
    check(&active(json!([])), &resumed(), SessionBusy, READ).await;
    let approval = active(json!(["waitingOnApproval"]));
    check(&approval, &resumed(), SessionWaitingOnUser, READ).await;
}

#[tokio::test]
async fn doubt_at_either_boundary_stops_the_send() {
    let running =
        json!([{"id":"a", "status":"inProgress", "items":[]}, {"id":"b", "status":"completed", "items":[]}]);
    for (path, value, expected) in [
        ("thread/id", json!(OTHER), ProvenNotSent),
        ("thread/id", Value::Null, ProvenNotSent),
        ("thread/id", json!(""), ProvenNotSent),
        ("thread/canAcceptDirectInput", json!(false), ProvenNotSent),
        (FLAGS, json!(["waitingOnUserInput"]), SessionWaitingOnUser),
        (FLAGS, json!(["waitingOnApproval"]), SessionWaitingOnUser),
        (FLAGS, json!(["futureFlag"]), SessionBusy),
        ("thread/turns", running.clone(), SessionBusy),
        ("threadId", json!(OTHER), ProvenNotSent),
        ("id", json!(OTHER), ProvenNotSent),
        ("turns", running, ProvenNotSent),
        ("activeFlags", json!(["waitingOnApproval"]), ProvenNotSent),
    ] {
        let read = set(idle(), path, value.clone());
        check(&read, &resumed(), expected.clone(), READ).await;
        check(&idle(), &set(resumed(), path, value), expected, RESUME).await;
    }
}

#[tokio::test]
async fn a_resume_that_proves_no_idle_thread_never_starts() {
    let status = |status| set(resumed(), STATUS, status);
    let active = || status(json!({"type":"active", "activeFlags":[]}));
    let approval = json!({"type":"active", "activeFlags":["waitingOnApproval"]});
    let writer = rpc_error("thread already has an active writer");
    let foreign = rpc_error(&format!("no rollout found for thread id {OTHER}"));
    for (read, resume, expected) in [
        (not_loaded(), gone(), SessionNotFound),
        (not_loaded(), json!({"ok":true}), ProvenNotSent),
        (not_loaded(), active(), SessionBusy),
        (idle(), active(), SessionBusy),
        (idle(), status(approval), SessionWaitingOnUser),
        (idle(), status(json!({"type":"notLoaded"})), ProvenNotSent),
        (idle(), status(Value::Null), ProvenNotSent),
        (idle(), writer, SessionBusy),
        (idle(), json!({"resumed":true}), ProvenNotSent),
        (idle(), gone(), SessionNotFound),
        (idle(), foreign, ProvenNotSent),
        (idle(), rpc_error("model not found: gpt-x"), ProvenNotSent),
    ] {
        check(&read, &resume, expected, RESUME).await;
    }
}

#[tokio::test]
async fn official_idle_and_unloaded_threads_start_on_a_confirmed_resume() {
    let ended =
        ["interrupted", "failed", "completed"].map(|status| json!({"id":status, "items":[], "status":status}));
    let mut without_turns = idle();
    without_turns["thread"].as_object_mut().unwrap().remove("turns");
    let stored = set(idle(), STATUS, json!({"type":"notLoaded"}));
    for read in [
        not_loaded(),
        set(idle(), "thread/turns", json!(ended)),
        without_turns,
        set(stored, "thread/canAcceptDirectInput", Value::Null),
    ] {
        check(&read, &resumed(), VerifiedStarted, START).await;
    }
}

#[tokio::test]
async fn repeated_read_failure_preserves_urgent_and_releases_reservations() {
    let read = Arc::new(Mutex::new(rpc_error("temporary read unavailable")));
    let answer = read.clone();
    let (url, calls) = codex::serve(move |method, _| {
        Some(match method {
            "thread/read" => answer.lock().unwrap().clone(),
            "thread/resume" => resumed(),
            "turn/start" => json!({"turn":{"id":"turn-1", "status":"inProgress", "items":[]}}),
            _ => json!({}),
        })
    })
    .await;
    let mut b = Bench::real(short_tempdir(), codex_ws(&url), |config| {
        config.revision_hold_secs = 0;
        config.rate_limit_max_sends = 1;
        config.circuit_breaker_threshold = 1;
        config.confirm_grace_secs = 60;
    });
    b.letter("URGENT-review.md", "synthetic");
    let now = current_epoch_ms();
    for offset in [0, 5_000, 20_000] {
        let report = b.tick(now + offset).await;
        assert!(!report.circuit_halted && !report.rate_throttled);
        assert_eq!(trace(&calls), READ);
        assert_eq!(b.load(now + offset), (0, 1, 0));
    }
    b.restart();
    assert!(b.tick(now + 79_999).await.dispatched_batches.is_empty());
    assert!(trace(&calls).is_empty());
    *read.lock().unwrap() = idle();
    let sent = b.tick(now + 80_000).await;
    assert!(!sent.circuit_halted);
    assert_eq!(sent.dispatched_batches[0].1, DeliveryStage::VerifiedStarted);
    assert_eq!(trace(&calls), START);
    assert_eq!(b.load(now + 80_000), (0, 0, 1));
}

/// Even a match inside the thread itself must not rescue a list that proves nothing.
#[tokio::test]
async fn bounded_confirmation_rejects_cross_thread_missing_and_unavailable_evidence() {
    let exact = json!({"id":"wanted", "status":"completed"});
    let turn = |id, status| json!({"id":id, "status":status});
    let own = Some(SESSION);
    for (identity, page, started) in [
        (Some(OTHER), json!({"data":[exact]}), false),
        (None, json!({"data":[exact]}), false),
        (own, rpc_error("method unavailable"), false),
        (own, json!({"data":null}), false),
        (own, json!({"threadId":OTHER, "data":[exact]}), false),
        (own, json!({"data":vec![exact.clone(); 21]}), false),
        (own, json!({"data":[turn("wanted", "failed")]}), false),
        (own, json!({"data":[turn("other", "inProgress")], "nextCursor":"more"}), false),
        (own, json!({"data":[turn("other", "completed"), exact]}), true),
    ] {
        let listed = identity == own;
        let case = format!("{identity:?} {page}");
        let turns = json!([exact]);
        let (url, calls) = codex::serve(move |method, _| {
            Some(match method {
                "thread/read" => {
                    json!({"thread":{"id":identity, "status":{"type":"idle"}, "turns":turns}})
                }
                "thread/turns/list" => page.clone(),
                _ => json!({}),
            })
        })
        .await;
        let answer = checked(&codex_ws(&url), "wanted").await;
        assert_eq!(answer.started, started, "{case}");
        let marker = answer.external_progress_marker;
        assert_eq!(marker.as_deref(), started.then_some("wanted"));
        assert_exact_check(&calls, listed);
    }
}

/// A turn that ended long before the letter proves nothing when no turn is known.
#[tokio::test]
async fn an_ancient_turn_is_no_start_without_the_exact_turn_id() {
    let (url, calls) = codex::serve(|method, _| {
        Some(match method {
            "thread/read" => idle(),
            "thread/turns/list" => {
                json!({"data":[{"id":"ancient", "status":"completed", "startedAt":1_700_000_000}]})
            }
            _ => json!({}),
        })
    })
    .await;
    let request = CheckStartedRequest {
        batch_id: Some("synthetic".into()),
        since_ms: 1_800_000_000_000,
        ..check_request(SESSION)
    };
    let adapter = build_adapter(&codex_ws(&url)).unwrap();
    let answer = adapter.check_started(&request).await.unwrap();
    assert!(!answer.started);
    assert!(answer.evidence.contains("exact turn ID"));
    assert!(!trace(&calls).contains(&"turn/start".into()));
}

async fn checked(config: &AdapterConfig, turn: &str) -> StartedEvidence {
    let request = CheckStartedRequest {
        batch_id: Some("synthetic".into()),
        last_known_marker: Some(turn.into()),
        ..check_request(SESSION)
    };
    let adapter = build_adapter(config).unwrap();
    adapter.check_started(&request).await.unwrap()
}

/// One read without turns, and at most one short page of the list.
fn assert_exact_check(calls: &codex::Calls, listed: bool) {
    let calls = calls.lock().unwrap();
    let mut expected = vec![("thread/read".to_string(), json!({"threadId":SESSION, "includeTurns":false}))];
    if listed {
        let page = json!({"threadId":SESSION, "limit":20, "sortDirection":"desc", "itemsView":"notLoaded"});
        expected.push(("thread/turns/list".into(), page));
    }
    assert_eq!(calls[0].0, "initialize");
    assert_eq!(calls[1..], expected);
}

/// Codex may send a whole thread as one frame. The library stops at 16 MiB by default, so this
/// one lies just above that.
#[tokio::test]
async fn codex_large_frame_delivers_only_when_idle_and_checks_the_exact_turn() {
    let thread = |status: &str, large: bool| {
        let read = codex::read(SESSION, json!({"type":status}));
        let text = "x".repeat(if large { 17_000_000 } else { 0 });
        let items = json!([{"type":"agentMessage", "text":text}]);
        let turns = json!([{"id":"previous-turn", "status":"completed", "items":items}]);
        if large {
            set(read, "thread/turns", turns)
        } else {
            read
        }
    };
    let serve = |read: Value| {
        codex::serve(move |method, _| {
            Some(match method {
                "thread/read" => read.clone(),
                "thread/turns/list" => {
                    json!({"data":[{"id":"previous-turn", "status":"completed"}], "nextCursor":"ignored"})
                }
                "thread/resume" => codex::resume(SESSION),
                "turn/start" => json!({"turn":{"id":"new-turn", "status":"inProgress"}}),
                _ => json!({"serverInfo":{"name":"fixture"}}),
            })
        })
    };
    let patient = |url: &str| adapter(&format!("type='codex_ws'; ws_url='{url}'; timeout_ms=120000"));
    for (status, large, expected, turn, methods) in [
        ("idle", false, VerifiedStarted, Some("new-turn"), START),
        ("idle", true, VerifiedStarted, Some("new-turn"), START),
        ("active", true, SessionBusy, None, READ),
    ] {
        let (url, calls) = serve(thread(status, large)).await;
        let adapter = build_adapter(&patient(&url)).unwrap();
        let outcome = adapter.deliver(&deliver_request(SESSION)).await.unwrap();
        assert_eq!(outcome.kind, expected, "{}", outcome.evidence);
        assert_eq!(outcome.turn_id.as_deref(), turn);
        assert_eq!(trace(&calls), methods);
    }
    for (turn, started) in [("previous-turn", true), ("other-turn", false)] {
        let (url, calls) = serve(thread("idle", true)).await;
        let answer = checked(&patient(&url), turn).await;
        assert_eq!(answer.started, started, "{}", answer.evidence);
        let marker = answer.external_progress_marker;
        assert_eq!(marker.as_deref(), started.then_some(turn));
        assert_exact_check(&calls, true);
    }
}
