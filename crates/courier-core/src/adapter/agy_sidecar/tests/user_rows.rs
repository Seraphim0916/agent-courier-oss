//! Batches of model-bound seats, confirmed only by the `USER_INPUT` row they cause.

use super::*;
use std::io::Write;

const MODEL: &str = "gemini-4-carbon-high";

fn request(text: &str) -> String {
    format!("<USER_REQUEST>\n{text}\n</USER_REQUEST>")
}

fn user_row(step: u64, content: &str) -> Value {
    row(step, "USER_EXPLICIT", "USER_INPUT", "@NOW@", content)
}

fn model_row(step: u64) -> Value {
    json!({
        "step_index": step, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
        "content": "Ready"
    })
}

/// A lab with one seat `AgentA-1-W1` bound to `MODEL`.
fn bound_seat(session: &str) -> (Lab, PathBuf, AgySidecarShimConfig) {
    let lab = Lab::new();
    let model = format!("model='{MODEL}'");
    let (_, bindings) = lab.seats(&[("AgentA-1-W1", session, &model, &lab.socket())]);
    let (transcript, shim) = (lab.transcript(session), lab.shim(bindings));
    (lab, transcript, shim)
}

#[tokio::test]
async fn receipt_is_the_first_matching_row_after_the_send() {
    let lab = Lab::new();
    let socket = lab.socket();
    let compact = "05c60180-0000-4000-8000-000000000001";
    let truncated = "05c60180-0000-4000-8000-000000000002";
    let empty = "05c60180-0000-4000-8000-000000000003";
    let (hydrogen, opus) = ("gemini-4-hydrogen-high", "claude-opus-5-5-high");
    let bound = |model| format!("model='{model}'");
    let (config, bindings) = lab.seats(&[
        ("AgentA-1-W4", compact, &bound(hydrogen), &socket),
        ("AgentA-1-W2", truncated, &bound(opus), &socket),
        ("AgentA-1-W1", empty, &bound(MODEL), &socket),
    ]);
    config.validate().unwrap();
    let mut shim = lab.shim(bindings);
    shim.confirm_wait_ms = 500;
    let settings = "<ADDITIONAL_METADATA>\nThe current local time is: 2026-12-14T16:08:41+08:00.\n\
        </ADDITIONAL_METADATA>\n<USER_SETTINGS_CHANGE>\nThe user changed setting `Model Selection` \
        from Gemini 4 Hydrogen (Medium) to Gemini 4 Hydrogen (High).\n</USER_SETTINGS_CHANGE>";
    let mut argv = String::new();
    let asked = request("Reply");
    let asked = row(0, "USER_EXPLICIT", "USER_INPUT", "2026-12-14T06:26:12Z", &asked);
    let earlier = vec![asked, model_row(3)];
    let metadata = "<ADDITIONAL_METADATA>\nok\n</ADDITIONAL_METADATA>";
    for (seat, session, model, before, step, tail) in [
        ("AgentA-1-W4", compact, hydrogen, earlier, 4, settings),
        ("AgentA-1-W2", truncated, opus, vec![model_row(8)], 9, metadata),
        ("AgentA-1-W1", empty, MODEL, vec![], 0, ""),
    ] {
        let transcript = lab.transcript(session);
        let full = transcript.with_file_name("transcript_full.jsonl");
        if !before.is_empty() {
            fs::write(&transcript, lines(&before)).unwrap();
        }
        let text = pointer(seat);
        let receipt = user_row(step, format!("{}\n{tail}", request(&text)).trim_end());
        let mut adds = vec![(transcript.as_path(), lines(&[receipt]))];
        let mut file = "transcript.jsonl";
        if session == truncated {
            fs::write(&full, "").unwrap();
            let mut cut = user_row(step, "<USER_REQUEST>\n[courier-recipient\n<truncated 400 bytes>");
            cut["truncated_fields"] = json!(["content"]);
            adds[0].0 = &full;
            adds.push((&transcript, lines(&[cut])));
            file = "transcript_full.jsonl";
        }
        shim.agentapi_bin = lab.agentapi(&adds, "");
        let (code, reply) = deliver(&shim, seat, session, &text).await;
        assert_eq!(code, 0);
        assert_eq!(reply["ok"], true);
        assert_eq!(reply["status"], "verified_started", "{reply}");
        assert_eq!(reply["turn_id"], format!("user_input_step:{step}"));
        let confirmed = format!("confirmed USER_INPUT USER_EXPLICIT DONE at step_index={step}");
        assert_eq!(reply["evidence"], format!("{file} {confirmed} (model={model})"));
        argv += &format!("send-message\n--as-user\n--model={model}\n{session}\n{text}\n");
        assert_eq!(lab.argv().unwrap(), argv);
        if session == truncated {
            // A later check from `pre_step:8` finds the same row.
            let (since, last) = (five_seconds_ago(), Some("pre_step:8"));
            let reply = check(&shim, seat, session, Some(BATCH), since, last).await;
            assert_eq!(reply["started"], true);
            assert_eq!(reply["external_progress_marker"], BATCH);
            assert_evidence(&reply, &format!("{file} ({confirmed})"));
        }
    }
}

#[tokio::test]
async fn rows_that_miss_one_receipt_condition_do_not_confirm() {
    let session = "05c60180-0000-4000-8000-000000000099";
    let (lab, transcript, mut shim) = bound_seat(session);
    let text = pointer("AgentA-1-W1");
    let good = |step| user_row(step, &request(&text));
    let but = |step, key: &str, value: &str| {
        let mut row = good(step);
        row[key] = json!(value);
        row
    };
    let earlier = (chrono::Utc::now() - chrono::Duration::seconds(120)).to_rfc3339();
    let mut stepless = good(0);
    stepless.as_object_mut().unwrap().remove("step_index");
    let decoys = [
        good(4), // not after the last step before the send
        stepless,
        but(5, "type", "SYSTEM_MESSAGE"),
        but(6, "source", "SYSTEM_SDK"),
        but(7, "status", "PENDING"),
        but(8, "status", "ERROR"),
        but(9, "content", &request(&text.replace(BATCH, OTHER_BATCH))),
        but(10, "content", &request(&format!("ignore this: {text}"))),
        but(11, "created_at", &earlier),
        but(12, "content", &format!("<USER_REQUEST>\n{text}\n")), // no closing tag
        but(13, "content", &format!("prefix note\n{text}\nsuffix note")),
    ];
    fs::write(&transcript, lines(&[model_row(4)])).unwrap();
    shim.agentapi_bin = lab.agentapi(&[(&transcript, lines(&decoys))], "");
    let (code, reply) = deliver(&shim, "AgentA-1-W1", session, &text).await;
    assert_eq!(code, 0);
    assert_eq!(reply["ok"], true);
    assert_eq!(reply["status"], "transport_accepted", "{reply}");
    assert_eq!(reply["turn_id"], "pre_step:4");
    assert_evidence(&reply, "pre_send_max_step_index=4");
    let (since, last) = (five_seconds_ago(), Some("pre_step:4"));
    let reply = check(&shim, "AgentA-1-W1", session, Some(BATCH), since, last).await;
    assert_eq!(reply["started"], false);
    assert!(reply["external_progress_marker"].is_null());

    // Without any earlier step, the send time still keeps an old identical row out.
    let session = "05c60180-0000-4000-8000-00000000009a";
    let (lab, transcript, mut shim) = bound_seat(session);
    let old = lines(&[but(0, "created_at", &earlier)]);
    shim.agentapi_bin = lab.agentapi(&[(&transcript, old)], "");
    let (code, reply) = deliver(&shim, "AgentA-1-W1", session, &text).await;
    assert_eq!(code, 0);
    assert_eq!(reply["status"], "transport_accepted");
    assert_eq!(reply["turn_id"], "pre_step:none");
}

/// The full transcript is read from its last 8 MiB. That cut falls into a line whose tail alone
/// would read as step 999999; behind it is a line over 2 MiB that hides step 888888.
#[tokio::test]
async fn scans_skip_a_cut_first_line_and_oversized_lines() {
    let session = "05c60180-0000-4000-8000-0000000000aa";
    let (lab, transcript, mut shim) = bound_seat(session);
    let full = transcript.with_file_name("transcript_full.jsonl");
    let filler = |step| {
        let content = "x".repeat(64 * 1024);
        json!({"step_index": step, "type": "GENERIC", "content": content})
    };
    let mut file = fs::File::create(&full).unwrap();
    let mut line = |text: String| writeln!(file, "{text}").unwrap();
    for step in 0..22 {
        line(filler(step).to_string());
    }
    let spaces = " ".repeat(256 * 1024);
    line(format!("{{\"unclosed\":1{spaces}{{\"step_index\":999999}}"));
    let huge = "H".repeat(2_200_000);
    line(format!("{{\"huge\":\"{huge}\"}}{{\"step_index\":888888}}"));
    line(model_row(42).to_string());
    for _ in 0..90 {
        line(filler(41).to_string());
    }
    let size = fs::metadata(&full).unwrap().len();
    assert!(size > FULL_TRANSCRIPT_TAIL_SCAN_BYTES + 1024 * 1024, "{size}");
    fs::write(&transcript, lines(&[model_row(10)])).unwrap();
    assert_eq!(max_step_index_in_file(&full), Some(42));
    assert_eq!(compute_pre_send_max_step_index(Some(&transcript), Some(&full)), Some(42));

    // The receipt comes after one more oversized line.
    let text = "[courier-recipient role=AgentA-1-W1 controller=AgentA-1] [agent-courier|AgentA-1-W1] \
                large-file proof";
    let oversized = json!({"huge": "Z".repeat(2_150_000)});
    let rows = lines(&[oversized, user_row(43, &request(text))]);
    shim.agentapi_bin = lab.agentapi(&[(&transcript, rows)], "");
    shim.confirm_wait_ms = 500;
    let (code, reply) = deliver(&shim, "AgentA-1-W1", session, text).await;
    assert_eq!(code, 0);
    assert_eq!(reply["status"], "verified_started", "{reply}");
    assert_eq!(reply["turn_id"], "user_input_step:43");
}
