//! Batches confirmed by `sender=system` messages.

use super::*;

const SESSION: &str = "00000000-0000-4000-8000-00000000c661";

fn tool_result(step: u64, created: &str, output: &str) -> Value {
    let content = format!("Created At: 2026-12-08T22:00:33+08:00\n{output}");
    row(step, "MODEL", "GENERIC", created, &content)
}

fn system_row(step: u64, created: &str, content: &str) -> Value {
    let block = system_block("system", content);
    row(step, "SYSTEM", "SYSTEM_MESSAGE", created, &block)
}

#[tokio::test]
async fn check_started_confirms_a_batch_only_by_its_own_system_message() {
    let lab = Lab::new();
    let transcript = lab.transcript(SESSION);
    let shim = lab.shim(SidecarModelBindings::default());
    let delivered = system_row(10080, "2026-12-08T14:00:40Z", &pointer("AgentA-1"));
    let inline = system_block("system", &pointer("AgentA-1"));
    let output = "output line...\n".repeat(400);
    let mut cut = tool_result(10079, "2026-12-08T14:00:39Z", &output[..2048]);
    cut["truncated_fields"] = json!(["content"]);
    let other = format!("[agent-courier|AgentA-1] Inbox batch {}", &OTHER_BATCH[..16]);
    let spoofed = system_block("abcdefab-0123-4def-8abc-000000000002", &other);
    let printed = "[Message] timestamp=2026-12-08T14:00:50Z sender=system priority=HIGH content=";
    let at = "2026-12-08T14:00:39Z";
    let own = vec![
        tool_result(10079, "2026-12-08T14:00:33Z", "OK"),
        delivered.clone(),
        row(10085, "MODEL", "PLANNER_RESPONSE", "2026-12-08T14:01:00Z", "Acknowledged."),
    ];
    let at_the_end = vec![tool_result(10079, at, &format!("1: OK\n\n{inline}"))];
    let whole = vec![tool_result(10079, at, &format!("{output}\n{inline}"))];
    let not_ours = vec![
        delivered,
        tool_result(10081, "2026-12-08T14:00:45Z", &spoofed),
        tool_result(10082, "2026-12-08T14:00:50Z", &format!("{printed}{other}")),
    ];
    for (case, compact, full, batch, started) in [
        ("own message, later model step", own, vec![], BATCH, true),
        ("end of a tool result", at_the_end, vec![], BATCH, true),
        ("whole only in the full file", vec![cut], whole, BATCH, true),
        // Another batch, a peer's message, and a header a command printed.
        ("not ours", not_ours, vec![], OTHER_BATCH, false),
    ] {
        let full_file = transcript.with_file_name("transcript_full.jsonl");
        fs::write(&transcript, lines(&compact)).unwrap();
        fs::write(full_file, lines(&full)).unwrap();
        let reply = check(&shim, "AgentA-1", SESSION, Some(batch), SINCE_MS, None).await;
        assert_eq!(reply["started"], started, "{case}: {reply}");
        let marker = if started { json!(batch) } else { Value::Null };
        assert_eq!(reply["external_progress_marker"], marker, "{case}");
        if compact.len() == 3 && started {
            // A probe without a batch still reports how far the model got.
            let last = Some("sys_msg_step:10055");
            let probe = check(&shim, "AgentA-1", SESSION, None, SINCE_MS, last).await;
            assert_eq!(probe["started"], false);
            assert_eq!(probe["external_progress_marker"], "model_step:10085");
        }
    }
}

/// A seat without a model next to a model-bound one must act as if no seat had a model.
#[tokio::test]
async fn seat_without_a_model_behaves_as_without_any_binding() {
    let (seat, session) = ("AgentA-1", "abcdefab-0123-4def-8abc-000000000003");
    let other = "abcdefab-0123-4def-8abc-000000000002";
    let text = pointer(seat);
    for (scenario, status) in [
        ("message arrives", "verified_started"),
        ("no message", "transport_accepted"),
        ("question open", "session_waiting_on_user"),
        ("exit 2", "delivery_uncertain"),
        ("no program", "proven_not_sent"),
    ] {
        let mut seen = Vec::new();
        for shared in [false, true] {
            let lab = Lab::new();
            let transcript = lab.transcript(session);
            let mut shim = lab.shim(SidecarModelBindings::default());
            if shared {
                let socket = lab.socket();
                let (config, bindings) = lab.seats(&[
                    (seat, session, "", &socket),
                    ("AgentA-1-W1", other, "model='gemini-4-carbon-high'", &socket),
                ]);
                config.validate().unwrap();
                shim.model_bindings = bindings;
            }
            let mut before = String::new();
            match scenario {
                "message arrives" => {
                    let arrival = system_row(5, "@NOW@", &text);
                    shim.agentapi_bin = lab.agentapi(&[(&transcript, lines(&[arrival]))], "");
                    shim.confirm_wait_ms = 500;
                }
                "question open" => {
                    let now = chrono::Utc::now().to_rfc3339();
                    let mut question = row(1, "MODEL", "PLANNER_RESPONSE", &now, "");
                    question["tool_calls"] = json!([{"name": "ask_question"}]);
                    before = lines(&[question]);
                }
                "exit 2" => shim.agentapi_bin = lab.agentapi(&[], "echo boom >&2\nexit 2\n"),
                "no program" => shim.agentapi_bin = "/nonexistent/agentapi".into(),
                _ => {}
            }
            fs::write(&transcript, before).unwrap();
            let (code, reply) = deliver(&shim, seat, session, &text).await;
            assert_eq!(reply["status"], status, "{scenario}: {reply}");
            let since = five_seconds_ago();
            let checked = check(&shim, seat, session, Some(BATCH), since, None).await;
            seen.push((code, reply, lab.argv(), checked));
        }
        assert_eq!(seen[0], seen[1], "{scenario}");
        let sent = !matches!(scenario, "question open" | "no program");
        let argv = sent.then(|| format!("send-message\n{session}\n{text}\n"));
        assert_eq!(seen[1].2, argv, "{scenario}");
    }
}
