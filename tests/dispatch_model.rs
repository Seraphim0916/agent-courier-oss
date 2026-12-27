//! The model and effort of a target reach its app, and no other one.

use courier_core::adapter::local_bridge::LocalBridgeAdapter;
use courier_core::DeliveryStage::{DeliveryUncertain, VerifiedStarted};
use courier_core::{AdapterOutcomeKind, CourierAdapter, CourierLedger, DeliverRequest, DeliveryStage};
use courier_testkit::agy::{agentapi, converse, transcript, wake};
use courier_testkit::{codex, wait_until, write, Daemon, Lab, LIMIT};
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::time::Duration;

const BIN: &str = env!("CARGO_BIN_EXE_agent-courier");
const SEATS: [(&str, &str); 4] = [
    ("AgentA-1", "abcdefab-0123-4def-8abc-000000000003"),
    ("AgentA-1-W1", "abcdefab-0123-4def-8abc-000000000002"),
    ("AgentA-1-W2", "abcdefab-0123-4def-8abc-000000000006"),
    ("AgentA-1-W3", "abcdefab-0123-4def-8abc-000000000007"),
];

/// A target behind the bridge socket `@/state/bridges/<socket>.sock`.
fn seat(id: &str, session: &str, settings: &str, socket: &str) -> String {
    format!(
        "[[targets]]\nid = \"{id}\"\nsession_id = \"{session}\"\ninbox_dir = \"@/{id}\"\n{settings}\n\
         [targets.adapter]\ntype = \"local_bridge\"\nsocket_path = \"@/state/bridges/{socket}.sock\"\n"
    )
}

/// Runs the bridge that serves `target` and every other target on its socket.
fn bridge(lab: &Lab, target: &str, options: &str) -> Daemon {
    let mut command =
        lab.command(&format!("bridge --target {target} agy-sidecar --transcript-root @/brain {options}"));
    let daemon = Daemon::spawn(&mut command, &lab.path("log"));
    let socket = lab.path(&format!("state/bridges/{target}.sock"));
    assert!(wait_until(LIMIT, || UnixStream::connect(&socket).is_ok()), "{}", lab.read("log"));
    daemon
}

fn calls(lab: &Lab) -> usize {
    lab.read("agentapi.log").lines().count()
}

fn evidence(lab: &Lab, mailbox: &str, stage: DeliveryStage) -> Vec<String> {
    let ledger = CourierLedger::open_existing(&lab.path("state")).unwrap();
    let steps = ledger.transitions_for_mailbox(mailbox).unwrap();
    let of_stage = steps.into_iter().filter(|step| step.to_stage == stage);
    of_stage.map(|step| step.evidence).collect()
}

fn status(lab: &Lab, mailbox: &str) -> Value {
    let targets = lab.json("status --json")["targets"].take();
    let mut targets = targets.as_array().unwrap().iter();
    targets.find(|target| target["mailbox_id"] == mailbox).unwrap().clone()
}

async fn refused(lab: &Lab, socket: &str, request: DeliverRequest, reason: &str) {
    let socket = lab.path(&format!("state/bridges/{socket}.sock"));
    let bridge = LocalBridgeAdapter::new(socket, 15_000);
    let outcome = bridge.deliver(&request).await.unwrap();
    assert_eq!(outcome.kind, AdapterOutcomeKind::ProvenNotSent, "{outcome:?}");
    assert!(outcome.evidence.contains(reason), "{outcome:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn model_and_effort_go_to_their_own_thread_only() {
    let (url, calls) = codex::serve(|method, params| {
        let thread = params["threadId"].as_str().unwrap_or_default();
        Some(match method {
            "initialize" => json!({}),
            "thread/read" => codex::read(thread, json!({"type":"idle"})),
            "thread/resume" => codex::resume(thread),
            "turn/start" => json!({"turn":{"id":"fixture", "status":"inProgress"}}),
            other => panic!("unexpected {other}"),
        })
    })
    .await;
    let lab = Lab::new(BIN);
    let target = |id: &str, settings: &str| {
        format!(
            "[[targets]]\nid = \"{id}\"\nsession_id = \"{id}\"\ninbox_dir = \"@/{id}\"\n{settings}\n\
             [targets.adapter]\ntype = \"codex_ws\"\nws_url = \"{url}\"\n"
        )
    };
    let own = target("a", "model = \"fixture-id\"\neffort = \"medium\"");
    lab.configure(&[own, target("b", "")].concat());
    for id in ["a", "b"] {
        lab.ok(&format!("baseline --target {id}"));
        lab.letter(&format!("{id}/URGENT-fixture.md"), "fixture");
    }
    lab.ok("daemon --once");
    let calls = calls.lock().unwrap();
    let mut starts = calls.iter().filter(|(method, _)| method == "turn/start");
    for (_, params) in starts.by_ref().take(2) {
        let own = params["threadId"] == "a";
        assert_eq!(params["model"], if own { json!("fixture-id") } else { Value::Null });
        assert_eq!(params["effort"], if own { json!("medium") } else { Value::Null });
    }
    assert!(starts.next().is_none());
    let started = |id| evidence(&lab, id, VerifiedStarted).concat();
    assert!(started("a").contains("model=fixture-id effort=medium"));
    let other = started("b");
    assert!(!other.is_empty() && !other.contains("model=") && !other.contains("effort="));
}

#[tokio::test]
async fn a_refusal_before_sending_backs_off_and_does_not_halt() {
    let lab = Lab::new(BIN);
    let (id, session) = SEATS[1];
    converse(&lab, session);
    // The bridge reads an effort that this app cannot take; the daemon has a valid configuration.
    lab.configure(&seat(id, session, "", "AgentA-1"));
    lab.ok(&format!("baseline --target {id}"));
    let good = lab.read("config.toml");
    lab.configure(&seat(id, session, "effort = \"high\"", "AgentA-1"));
    let _bridge = bridge(&lab, "AgentA-1", "--agentapi-bin /nonexistent/agentapi");
    fs::write(lab.path("config.toml"), good).unwrap();
    lab.letter(&format!("{id}/URGENT-blocked-model.md"), "blocked test");
    lab.ok("daemon --once");
    let seat = status(&lab, id);
    assert_eq!(seat["halted"], false);
    assert_eq!(seat["consecutive_uncertain"], 0);
    assert_eq!(seat["consecutive_failures"], 1);
    assert_eq!(seat["queued_batches"], 1);
    let ledger = CourierLedger::open_existing(&lab.path("state")).unwrap();
    let queued = ledger.next_ready_batches(id, i64::MAX).unwrap();
    assert_eq!((queued.len(), queued[0].attempts), (1, 1));
    assert!(queued[0].next_retry_at_ms > queued[0].updated_at_ms, "{queued:?}");
    let steps = ledger.transitions_for_mailbox(id).unwrap();
    assert!(steps.iter().any(|step| step.evidence.contains("refused pre-send for effort=high")));
}

#[tokio::test]
async fn a_pointer_that_looks_like_an_option_is_refused() {
    let lab = Lab::new(BIN);
    let (id, session) = ("AgentA-1-Canary", "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee");
    converse(&lab, session);
    agentapi(&lab);
    lab.configure(&seat(id, session, "model = \"gemini-4-hydrogen-high\"", id));
    let _bridge = bridge(&lab, id, "--agentapi-bin @/agentapi");
    for pointer in ["--model=evil", "-flag"] {
        let mut request = wake(id, session, 1);
        request.pointer_text = pointer.into();
        refused(&lab, id, request, "pointer_text must not start with '-'").await;
    }
    assert_eq!(calls(&lab), 0);
}

#[test]
fn overrides_and_conversations_that_are_not_allowed_are_refused() {
    let lab = Lab::new(BIN);
    let model = "model = \"gemini-4-carbon-high\"";
    let effort = format!("{model}\neffort = \"high\"");
    let forbidden = "abcdefab-0123-4def-8abc-000000000001";
    let claude = "role = \"ClaudeAgent-1\"\ncontroller = \"AgentA-1\"\nmodel = \"claude-opus-5-5-high\"";
    for target in [
        seat("AgentA-1-W1", forbidden, model, "AgentA-1"),
        seat("AgentA-1", &forbidden.to_uppercase(), "", "AgentA-1"),
        seat("AgentA-1-W1", SEATS[1].1, &effort, "AgentA-1"),
        seat("ClaudeAgent-1", SEATS[2].1, claude, "AgentA-1").replace("socket_path", "# "),
    ] {
        lab.configure(&target);
        lab.fails("check-config");
    }
    // The bridge of a Claude conversation refuses the last one as well.
    let mut bridge = lab.command("bridge --target ClaudeAgent-1 claude-socket");
    bridge.env("CLAUDE_CODE_MESSAGING_TOKEN", "test");
    bridge.env("CLAUDE_CODE_MESSAGING_SOCKET", lab.path("none.sock"));
    let run = courier_testkit::Run::of(&mut bridge);
    let reason = "claude-socket bridge does not support per-target model or effort overrides";
    assert!(run.code != 0 && run.err.contains(reason), "{run:?}");
}

/// Four seats on one socket: one without a model, one with a receipt at once, one whose receipt
/// comes late, one whose receipt never comes.
#[tokio::test]
async fn r5_agy_seat_rollout_e2e_shared_socket_receipt_and_missing_receipt_lifecycle() {
    let lab = Lab::new(BIN);
    agentapi(&lab);
    let [(chief, _), (prompt, _), (never, never_id), (late, late_id)] = SEATS;
    let models = ["", "gemini-4-carbon-high", "claude-opus-5-5-high", "claude-sonnet-5-5-high"];
    let mut config = String::from("revision_hold_secs = 0\nconfirm_grace_secs = 20\ndebounce_ms = 0\n");
    for ((id, session), model) in SEATS.iter().zip(models) {
        let model = match model {
            "" => String::new(),
            slug => format!("model = \"{slug}\""),
        };
        let roles = format!("role = \"{id}\"\ncontroller = \"{chief}\"\n{model}");
        config += &seat(id, session, &roles, chief);
        converse(&lab, session);
    }
    let elsewhere = "abcdefab-0123-4def-8abc-000000000008";
    config += &seat("AgentA-2", elsewhere, "model = \"gemini-4-neon-high\"", "AgentA-2");
    lab.configure(&config);
    lab.ok("check-config");
    for id in [chief, prompt, never, late, "AgentA-2"] {
        lab.ok(&format!("baseline --target {id}"));
    }
    for session in [never_id, late_id] {
        write(lab.path(&format!("silent-{session}")), "", 0o600);
    }
    let _bridge = bridge(&lab, chief, "--agentapi-bin @/agentapi --confirm-wait-ms 150");

    let forbidden = "abcdefab-0123-4def-8abc-000000000001";
    let upper = forbidden.to_uppercase();
    for (id, session, reason) in [
        (prompt, "99999999-9999-4999-8999-999999999999", "drifted from configured session"),
        ("AgentA-2", elsewhere, "another bridge socket"),
        (chief, forbidden, "strictly forbidden conversation target"),
        (chief, &upper, "strictly forbidden conversation target"),
    ] {
        refused(&lab, chief, wake(id, session, 1), reason).await;
    }
    assert_eq!(calls(&lab), 0);

    for (id, _) in SEATS {
        lab.letter(&format!("{id}/TASK-{id}.md"), "proof\n");
    }
    lab.ok("daemon --once");
    let sent = lab.read("agentapi.log");
    assert_eq!(calls(&lab), 4);
    assert!(sent.contains(&format!("send-message {} [", SEATS[0].1)));
    for ((_, session), model) in SEATS.iter().zip(models).skip(1) {
        assert!(sent.contains(&format!("send-message --as-user --model={model} {session} [")));
    }
    for (id, pending) in [(chief, 0), (prompt, 0), (never, 1), (late, 1)] {
        let seat = status(&lab, id);
        assert_eq!(seat["pending_confirm_batches"], pending, "{id}");
        assert_eq!(seat["halted"], false);
    }
    let receipt = "transcript.jsonl confirmed USER_INPUT USER_EXPLICIT DONE at step_index=2 \
                   (model=gemini-4-carbon-high)";
    assert!(evidence(&lab, prompt, VerifiedStarted).concat().contains(receipt));

    // The late receipt is cut short in the transcript and whole in the full one. The seat that has
    // none gets a second letter, which has to wait.
    lab.letter(&format!("{never}/URGENT-SECOND.md"), "second\n");
    let pointer = sent.lines().find_map(|line| line.split_once(&format!("{late_id} ")));
    let pointer = pointer.unwrap().1;
    let row = |content: String| {
        let now = chrono::Utc::now().to_rfc3339();
        json!({
            "step_index":6, "source":"USER_EXPLICIT", "type":"USER_INPUT", "status":"DONE",
            "created_at":now, "content":content
        })
    };
    let mut cut = row("<USER_REQUEST>\n[courier-recipient\n<truncated 300 bytes>".into());
    cut["truncated_fields"] = json!(["content"]);
    let whole = row(format!(
        "<USER_REQUEST>\n{pointer}\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nok\n</ADDITIONAL_METADATA>"
    ));
    let path = transcript(&lab, late_id);
    let mut file = fs::File::options().append(true).open(&path).unwrap();
    writeln!(file, "{cut}").unwrap();
    let full = path.with_file_name("transcript_full.jsonl");
    fs::write(full, format!("{whole}\n")).unwrap();
    lab.ok("daemon --once");
    assert_eq!(calls(&lab), 4, "nothing is sent again, and nothing past a letter without receipt");
    let seat = status(&lab, late);
    assert_eq!((&seat["pending_confirm_batches"], &seat["halted"]), (&json!(0), &json!(false)));
    let receipt = "transcript_full.jsonl (confirmed USER_INPUT USER_EXPLICIT DONE at step_index=6)";
    assert!(evidence(&lab, late, VerifiedStarted).concat().contains(receipt));
    let seat = status(&lab, never);
    assert_eq!((&seat["pending_confirm_batches"], &seat["queued_batches"]), (&json!(1), &json!(1)));

    std::thread::sleep(Duration::from_secs(21));
    lab.ok("daemon --once");
    assert_eq!(calls(&lab), 4);
    let seat = status(&lab, never);
    assert_eq!(seat["halted"], true);
    assert_eq!((&seat["pending_confirm_batches"], &seat["queued_batches"]), (&json!(0), &json!(1)));
    assert!(evidence(&lab, never, VerifiedStarted).is_empty());
    let reason = "transport accepted unconfirmed after 20s grace window";
    assert!(evidence(&lab, never, DeliveryUncertain).concat().contains(reason));
}
