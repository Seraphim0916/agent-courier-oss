use super::*;
use crate::{BatchFileEntry, CourierAdapter, FileChangeKind};
use anyhow::anyhow;
use tokio::task::JoinHandle;
use AdapterOutcomeKind::*;

const ID: &str = "00000000-0000-4000-8000-0000000000aa";

type Trace = Vec<(String, Value)>;

fn letter(name: &str) -> DeliverRequest {
    DeliverRequest {
        protocol_version: 1,
        mailbox_id: "AgentD-1".into(),
        batch_id: "batch-steer-1".into(),
        pointer_text: format!("pointer for {name}"),
        target_session: ID.into(),
        files: vec![BatchFileEntry {
            name: name.into(),
            path: format!("/tmp/{name}").into(),
            sha256: "a".repeat(64),
            sha256_prefix: "a".repeat(16),
            size: 12,
            mtime_ns: 1,
            kind: FileChangeKind::New,
        }],
    }
}

fn check(batch: Option<&str>, marker: Option<&str>) -> CheckStartedRequest {
    CheckStartedRequest {
        protocol_version: 1,
        mailbox_id: "worker".into(),
        batch_id: batch.map(String::from),
        target_session: ID.into(),
        since_ms: 0,
        last_known_marker: marker.map(String::from),
    }
}

fn idle() -> Value {
    json!({"id": ID, "status": {"type": "idle"}, "turns": []})
}

/// An app server for one connection. `thread` lists its turns oldest first; `start` answers the
/// first `turn/start` only, `steer` each `turn/steer`.
async fn serve(thread: Value, start: Option<Value>, steer: Value) -> (CodexWsAdapter, JoinHandle<Trace>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let mut seen = Vec::new();
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        while let Some(Ok(msg)) = ws.next().await {
            let Message::Text(text) = msg else { continue };
            let call: Value = serde_json::from_str(&text).unwrap();
            let method = call["method"].as_str().unwrap_or("").to_string();
            seen.push((method.clone(), call["params"].clone()));
            let Some(id) = call["id"].as_u64() else {
                continue;
            };
            let started = json!({"result": {"turn": {"id": "turn-new", "status": "inProgress"}}});
            let mut reply = match method.as_str() {
                "thread/read" => {
                    let mut thread = thread.clone();
                    thread["turns"] = json!([]);
                    json!({"result": {"thread": thread}})
                }
                "thread/turns/list" => {
                    let turns = thread["turns"].as_array();
                    let newest: Option<Vec<_>> = turns.map(|t| t.iter().rev().take(20).collect());
                    let more = turns.filter(|turns| turns.len() > 20).map(|_| "older-page");
                    json!({"result": {"data": newest, "nextCursor": more}})
                }
                "thread/resume" => json!({"result": {"thread": thread}}),
                "turn/start" if id == 4 => start.clone().unwrap_or(started),
                "turn/start" => started,
                "turn/steer" => steer.clone(),
                _ => json!({"result": {}}),
            };
            reply["id"] = json!(id);
            let _ = ws.send(Message::Text(reply.to_string().into())).await;
        }
        seen
    });
    let adapter = CodexWsAdapter::new(format!("ws://127.0.0.1:{port}"), 3000).unwrap();
    (adapter, server)
}

fn methods(trace: &Trace) -> String {
    let names: Vec<_> = trace.iter().map(|(name, _)| name.as_str()).collect();
    names.join(" ")
}

#[tokio::test]
async fn dispatch_model_fallback_is_targeted_and_never_replays_ambiguity() {
    let reject = |code: i32, text: &str| json!({"error": {"code": code, "message": text}});
    let unknown = "model not found: bad";
    let mut both = reject(-32600, unknown);
    both["result"] = Value::Null;
    let echo = json!({"result": {"turn": {
        "id": "turn-echo", "status": "inProgress",
        "model": "gpt-6.3-astra", "reasoningEffort": "medium"
    }}});
    let refuse = |text| reject(-32602, text);
    let no_effort = refuse("unsupported reasoning effort level");
    let neither = refuse("model bad does not support reasoning effort high");
    let empty = refuse("invalid params: input empty");
    let luna = "gpt-6-luna";
    let (no_model, other_code) = (reject(-32600, unknown), reject(-32000, unknown));
    let tags = [
        "(effort=medium fallback=model_omitted)",
        "(model=gpt-6-luna fallback=effort_omitted)",
        "(fallback=session_defaults)",
        "turn/start rejected before start",
        "(model=gpt-6.3-astra [requested=gpt-6-luna] effort=medium [requested=low])",
    ];
    // `dropped`: the keys left out of the one retry, empty when there is none.
    for (reply, model, effort, dropped, kind, tag) in [
        (no_model, "bad", "medium", "model", VerifiedStarted, tags[0]),
        (no_effort, luna, "high", "effort", VerifiedStarted, tags[1]),
        (neither, "bad", "high", "model effort", VerifiedStarted, tags[2]),
        (empty, luna, "low", "", ProvenNotSent, tags[3]),
        (both, "bad", "medium", "", DeliveryUncertain, ""),
        (other_code, "bad", "medium", "", DeliveryUncertain, ""),
        (echo, luna, "low", "", VerifiedStarted, tags[4]),
    ] {
        let (adapter, server) = serve(idle(), Some(reply), Value::Null).await;
        let adapter = adapter.with_overrides(Some(model.into()), Some(effort.into()));
        let out = adapter.deliver(&letter("TASK-new.md")).await.unwrap();
        let seen = server.await.unwrap();
        assert_eq!(seen.len(), 5 + usize::from(!dropped.is_empty()));
        assert_eq!(seen[4].1["model"], model);
        assert_eq!(seen[4].1["effort"], effort);
        assert_eq!(out.kind, kind, "{}", out.evidence);
        assert!(out.evidence.contains(tag), "{}", out.evidence);
        if !dropped.is_empty() {
            let mut params = seen[4].1.clone();
            for key in dropped.split(' ') {
                params.as_object_mut().unwrap().remove(key);
            }
            assert_eq!(seen[5], ("turn/start".into(), params));
            assert_eq!(out.turn_id.as_deref(), Some("turn-new"));
            assert!(!out.evidence.contains("model=bad"));
        }
    }
}

#[tokio::test]
async fn dispatch_model_exact_start_wire() {
    for (model, effort, suffix) in [
        (None, None, ""),
        (Some("test-m"), None, " (model=test-m)"),
        (None, Some("medium"), " (effort=medium)"),
        (Some("test-m"), Some("high"), " (model=test-m effort=high)"),
    ] {
        let (adapter, server) = serve(idle(), None, Value::Null).await;
        let adapter = adapter.with_overrides(model.map(String::from), effort.map(String::from));
        let out = adapter.deliver(&letter("TASK-new.md")).await.unwrap();
        let text = "pointer for TASK-new.md";
        let input = json!([{"type": "text", "text": text, "text_elements": []}]);
        let mut expected = json!({"threadId": ID, "input": input});
        for (key, value) in [("model", model), ("effort", effort)] {
            if let Some(value) = value {
                expected[key] = json!(value);
            }
        }
        assert_eq!(out.kind, VerifiedStarted);
        let evidence = "codex_ws turn/start returned status=inProgress";
        assert_eq!(out.evidence, format!("{evidence}{suffix}"));
        let seen = server.await.unwrap();
        assert_eq!(seen.len(), 5);
        assert_eq!(seen[4], ("turn/start".into(), expected));
    }
}

#[test]
fn dispatch_model_recovery_classifies_by_rpc_code_and_shape() {
    let start = "turn/start";
    let unknown = "model not found: bad";
    let both = "model gpt-x rejects reasoning effort xhigh";
    let (region, value) = ("model unavailable in region", "unsupported effort value");
    let invalid = "unexpected invalid params";
    let (low, xhigh) = (Some("low"), Some("xhigh"));
    for (method, code, text, model, effort, want) in [
        (start, -32600, unknown, "bad", low, "DropModel"),
        (start, -32602, region, "bad", low, "DropModel"),
        (start, -32602, value, "gpt-6-luna", xhigh, "DropEffort"),
        (start, -32602, both, "gpt-x", xhigh, "DropBoth"),
        (start, -32600, invalid, "bad", None, "NonOverride"),
        ("thread/read", -32600, unknown, "bad", None, ""),
        (start, -32000, unknown, "bad", None, ""),
    ] {
        let error = json!({"code": code, "message": text});
        let err = anyhow!("codex app-server RPC {method} error: {error}");
        let got = CodexWsAdapter::classify_turn_start_rpc_error(&err, Some(model), effort);
        let want = match want {
            "" => "None".into(),
            want => format!("Some({want} {{ message: {text:?} }})"),
        };
        assert_eq!(format!("{got:?}"), want, "{method} {code}");
    }
    let timeout = anyhow!("timeout");
    let got = CodexWsAdapter::classify_turn_start_rpc_error(&timeout, Some("bad"), None);
    assert_eq!(got, None);
}

#[test]
fn scoped_start_ignores_other_turns_and_accepts_the_exact_older_turn() {
    let other = json!({"id": "other", "status": "inProgress"});
    let turns = [other, json!({"id": "turn-expected", "status": "completed"})];
    let batch = Some("batch-1");
    let marker = Some("turn-expected");
    for (turns, batch, marker, started, progress) in [
        (&turns[..1], batch, marker, false, None),
        (&turns, batch, marker, true, marker),
        (&turns, batch, None, false, None),
        (&turns, None, None, false, Some("other:inProgress")),
    ] {
        let evidence = CodexWsAdapter::turn_evidence(turns, &check(batch, marker));
        assert_eq!(evidence.started, started);
        if progress.is_some() {
            assert_eq!(evidence.external_progress_marker.as_deref(), progress);
        }
    }
}

#[test]
fn classifies_only_confirmed_phrasings_naming_this_thread() {
    let missing = format!("no rollout found for thread id {ID}");
    let other = "no rollout found for thread id 11111111-1111-4111-8111-111111111111";
    for (text, kind) in [
        (missing.as_str(), Some(SessionNotFound)),
        (other, None),
        ("thread already has an active writer", Some(SessionBusy)),
        ("model not found: gpt-x", None),
        (&format!("thread not loaded: {ID}"), None),
    ] {
        let error = json!({"code": -32600, "message": text});
        let err = anyhow!("codex app-server RPC thread/resume error: {error}");
        assert_eq!(classify_codex_rpc_error(&err, ID), kind, "{text}");
    }
}

#[tokio::test]
async fn scoped_confirmation_checks_the_latest_twenty_without_following_a_cursor() {
    // `turn-1` is the newest.
    let turn = |n| json!({"id": format!("turn-{n}"), "status": "completed"});
    let turns: Vec<_> = (1..=25).rev().map(turn).collect();
    for position in [11, 15, 20, 21, 25] {
        let thread = json!({"id": ID, "turns": turns});
        let (adapter, server) = serve(thread, None, Value::Null).await;
        let marker = format!("turn-{position}");
        let request = check(Some("batch"), Some(&marker));
        let evidence = adapter.check_started(&request).await.unwrap();
        assert_eq!(evidence.started, position <= 20, "position {position}");
        let found = (position <= 20).then_some(marker);
        assert_eq!(evidence.external_progress_marker, found);
        let seen = server.await.unwrap();
        let calls = "initialize initialized thread/read thread/turns/list";
        assert_eq!(methods(&seen), calls);
        assert_eq!(seen[2].1, json!({"threadId": ID, "includeTurns": false}));
        let page = json!({"threadId": ID, "limit": 20, "sortDirection": "desc", "itemsView": "notLoaded"});
        assert_eq!(seen[3].1, page);
    }
}

#[tokio::test]
async fn urgent_routing_obeys_thread_state_and_latest_turn() {
    let steered = "thread/turns/list turn/steer";
    let started = "thread/resume turn/start";
    let approval = "waitingOnApproval";
    let list = "thread/turns/list";
    for (file, state, turns, kind, calls) in [
        ("RULING-1", "active", "done live", VerifiedStarted, steered),
        ("RULING-2", "active", "old done live", VerifiedStarted, steered),
        ("REPORT-3", "active", "live", SessionBusy, ""),
        ("URGENT-4", approval, "live", SessionWaitingOnUser, ""),
        ("URGENT-5", "active", "live", ProvenNotSent, steered),
        ("URGENT-6", "idle", "done", VerifiedStarted, started),
        // The server gives no list of turns.
        ("URGENT-7", "active", "", SessionBusy, list),
    ] {
        let turn = |id| {
            let status = if id == "done" { "completed" } else { "inProgress" };
            json!({"id": id, "status": status})
        };
        let turns = match turns {
            "" => Value::Null,
            turns => turns.split(' ').map(turn).collect(),
        };
        let status = match state {
            "waitingOnApproval" => json!({"type": "active", "activeFlags": [state]}),
            state => json!({"type": state, "activeFlags": []}),
        };
        let thread = json!({"id": ID, "canAcceptDirectInput": true, "turns": turns, "status": status});
        let steer = match kind {
            ProvenNotSent => json!({"error": {
                "code": -32600, "message": "expectedTurnId does not match active turn"
            }}),
            _ => json!({"result": {"turnId": "live"}}),
        };
        let (adapter, server) = serve(thread, None, steer).await;
        let out = adapter.deliver(&letter(&format!("{file}.md"))).await.unwrap();
        assert_eq!(out.kind, kind, "{file}");
        let seen = server.await.unwrap();
        let expected = format!("initialize initialized thread/read {calls}");
        assert_eq!(methods(&seen), expected.trim_end(), "{file}");
        if calls == steered {
            assert_eq!(seen[4].1["expectedTurnId"], "live");
            assert_eq!(seen[4].1["threadId"], ID);
        }
        if kind == VerifiedStarted {
            let turn = if state == "idle" { "turn-new" } else { "live" };
            assert_eq!(out.turn_id.as_deref(), Some(turn));
        }
        if kind == ProvenNotSent {
            assert!(out.evidence.contains("turn/steer rejected"));
        }
    }
}
