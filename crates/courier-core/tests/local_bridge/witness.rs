use super::*;
use courier_core::adapter::local_bridge::LocalBridgeAdapter;
use courier_core::adapter::ndjson_exec::NdjsonCheckWireResponse;
use tempfile::TempDir;

/// A frozen batch of `count` letters, its check and its pointer. Only one letter is listed.
fn frozen(dir: &Path, count: usize) -> (CheckStartedRequest, String) {
    let file = |n| BatchFileEntry {
        name: format!("file {n}.md"),
        path: dir.join(format!("file {n}.md")),
        sha256: "a".repeat(64),
        sha256_prefix: "a".repeat(16),
        size: 1,
        mtime_ns: n as i64,
        kind: FileChangeKind::New,
    };
    let files = (0..count).map(file).collect();
    let batch = freeze_batch(&dir.join("state dir"), "box", dir, files, 1).unwrap();
    let request = CheckStartedRequest {
        batch_id: Some(batch.batch_id),
        since_ms: 1_796_738_426_048,
        ..check_request(SESSION)
    };
    let pointer = engine::decorate_pointer_text(&batch.pointer_text, Some("box"), Some("chief"));
    (request, pointer)
}

struct Transcripts(TempDir);

impl Transcripts {
    fn text(rows: &[Value]) -> String {
        rows.iter().map(|row| format!("{row}\n")).collect()
    }

    async fn agy(&self, request: &CheckStartedRequest, rows: &[Value]) -> NdjsonCheckWireResponse {
        let root = self.0.path();
        fs::write(agy_transcript(root, SESSION), Self::text(rows)).unwrap();
        agy_check(&agy_shim(&root.join("unused"), root, 10), request).await
    }

    async fn claude(&self, request: &CheckStartedRequest, rows: &[Value]) -> NdjsonCheckWireResponse {
        let root = self.0.path();
        fs::write(root.join(format!("{SESSION}.jsonl")), Self::text(rows)).unwrap();
        claude_check(&claude_shim(&root.join("unused"), root), request).await
    }
}

fn enqueue(text: &str) -> Value {
    json!({"type":"queue-operation", "operation":"enqueue", "content":text})
}

const SENDER: &str = "[Message] timestamp=2026-12-08T14:00:40Z sender=system priority=HIGH content=";

fn system(text: &str) -> Value {
    json!({"type":"SYSTEM_MESSAGE", "source":"SYSTEM", "step_index":8, "status":"DONE",
        "created_at":"2026-12-08T14:00:40Z", "content":format!("{SENDER}{text}")})
}

fn unproven(answer: &NdjsonCheckWireResponse) -> bool {
    !answer.started && answer.external_progress_marker.is_none()
}

fn agy_attempt() -> (Transcripts, CheckStartedRequest, String) {
    let t = Transcripts(TempDir::new().unwrap());
    let (request, text) = frozen(t.0.path(), 1);
    (t, request, text)
}

#[tokio::test]
async fn stale_row_from_previous_attempt_does_not_confirm() {
    let (t, mut request, text) = agy_attempt();
    let rows = [system(&text)];
    let first = t.agy(&request, &rows).await;
    assert!(first.ok && first.started);
    assert_eq!(first.external_progress_marker, request.batch_id);

    request.since_ms += 3_600_000;
    assert!(unproven(&t.agy(&request, &rows).await));
}

#[tokio::test]
async fn row_without_created_at_confirms_regardless_of_age() {
    let (t, mut request, text) = agy_attempt();
    request.since_ms += 3_600_000;
    // A legacy row skips the age floor but still needs the full manifest pointer.
    let mut row = system(&text);
    row.as_object_mut().unwrap().remove("created_at");
    let answer = t.agy(&request, &[row]).await;
    assert!(answer.ok && answer.started);
    assert_eq!(answer.external_progress_marker, request.batch_id);
}

#[tokio::test]
async fn model_row_quoting_prefix_does_not_confirm() {
    let (t, request, text) = agy_attempt();
    let prefix = &request.batch_id.as_deref().unwrap()[..16];
    let model = |content: &str| {
        json!({"step_index":5, "source":"MODEL", "type":"PLANNER_RESPONSE", "status":"DONE",
            "created_at":"2026-12-08T14:01:00Z", "content":content})
    };
    let rows = [model(&format!("I saw Inbox batch {prefix}")), model(&text)];
    assert!(unproven(&t.agy(&request, &rows).await));
}

#[tokio::test]
async fn probe_without_batch_id_keeps_step_marker_semantics() {
    let (t, mut request, text) = agy_attempt();
    request.batch_id = None;
    let model = json!({"step_index":7, "source":"MODEL", "type":"PLANNER_RESPONSE",
        "created_at":"2026-12-08T14:01:00Z", "content":"working"});
    let mut rows = [system(&text), model];
    assert!(unproven(&t.agy(&request, &rows).await));
    rows[1]["status"] = json!("DONE");
    let probe = t.agy(&request, &rows).await;
    assert!(probe.ok && !probe.started);
    assert_eq!(
        probe.external_progress_marker.as_deref(),
        Some("model_step:7")
    );
}

#[tokio::test]
async fn empty_batch_id_never_confirms() {
    let (t, mut request, text) = agy_attempt();
    request.batch_id = Some(String::new());
    let rows = [system("Inbox batch  (1 new)"), system(&text)];
    assert!(unproven(&t.agy(&request, &rows).await));
}

#[tokio::test]
async fn claude_exact_enqueue_and_self_sent_are_separate_from_health() {
    let t = Transcripts(short_tempdir());
    let (mut request, text) = frozen(t.0.path(), 2);
    assert!(text.contains("more in manifest "));
    let rows = [
        enqueue(&text),
        json!({"type":"user", "selfSent":true, "message":{"role":"user", "content":text}}),
        json!({"type":"user", "selfSent":true, "message":{"role":"user", "content":[{"type":"text", "text":text}]}}),
        json!({"type":"attachment", "selfSent":true, "attachment":{"type":"queued_command", "prompt":text}}),
    ];
    for row in &rows {
        let answer = t.claude(&request, std::slice::from_ref(row)).await;
        assert!(answer.ok && answer.started, "{row}");
        assert_eq!(answer.external_progress_marker, request.batch_id);
    }
    request.batch_id = None;
    let health = t.claude(&request, &rows).await;
    assert!(!health.started);
    assert!(health.external_progress_marker.unwrap().starts_with("transcript_bytes:"));
}

#[tokio::test]
async fn tagged_records_do_not_match_copied_metadata_or_tool_output() {
    let t = Transcripts(short_tempdir());
    let (request, text) = frozen(t.0.path(), 1);
    let rows = [
        json!({"type":"queue-operation", "operation":"dequeue", "content":text}),
        json!({"type":"queue-operation", "operation":"enqueue", "content":"unrelated", "metadata":text}),
        json!({"type":"user", "selfSent":true, "toolUseResult":{}, "message":{"content":text}}),
        json!({"type":"user", "selfSent":false, "message":{"content":text}}),
        json!({"type":"user", "selfSent":true, "message":{"content":[{"type":"tool_result", "text":text}]}}),
        json!({"type":"attachment", "selfSent":true, "attachment":{"type":"file", "prompt":text}}),
    ];
    assert!(unproven(&t.claude(&request, &rows).await));
}

#[tokio::test]
async fn only_one_complete_pointer_in_the_right_mailbox_can_identify_a_batch() {
    let t = Transcripts(short_tempdir());
    let (request, text) = frozen(t.0.path(), 1);
    let id = request.batch_id.as_deref().unwrap();
    let collision = format!("{}{}", &id[..16], "0".repeat(48));
    assert_ne!(id, collision);
    let head = text.split_once(" (manifest: ").unwrap().0;
    let manifest = |id: &str| format!("(manifest: /tmp/manifests/box/{id}.json)");
    let bad = [
        text.replace(id, &collision),
        head.into(),
        text.replace("manifests/box/", "manifests/other/"),
        text.replace("[agent-courier|box]", "[agent-courier|other]"),
        text.replacen(&id[..16], "bbbbbbbbbbbbbbbb", 1),
        text.replace(".json)", ".json.old)"),
        format!("{} {}", text.replace(id, &collision), manifest(id)),
        format!("{head} {}\n{}", manifest(&collision), manifest(id)),
        format!("{head} {} {text}", manifest(&collision)),
    ];
    for (n, input) in bad.iter().enumerate() {
        let agy = t.agy(&request, &[system(input)]).await;
        assert!(unproven(&agy), "agy {n}");
        let claude = t.claude(&request, &[enqueue(input)]).await;
        assert!(unproven(&claude), "claude {n}");
    }
    for malformed in [id[..16].to_string(), format!(" {id}"), String::new()] {
        let wrong = CheckStartedRequest { batch_id: Some(malformed), ..request.clone() };
        assert!(unproven(&t.agy(&wrong, &[system(&text)]).await));
        assert!(unproven(&t.claude(&wrong, &[enqueue(&text)]).await));
    }
}

#[tokio::test]
async fn agy_returns_observed_id_not_caller_marker_preserving_wait_and_model_health() {
    let t = Transcripts(short_tempdir());
    let (mut request, text) = frozen(t.0.path(), 1);
    request.last_known_marker = Some("model_step:42".into());
    let model = json!({"source":"MODEL", "type":"GENERIC", "step_index":42, "status":"DONE"});
    let mut rows = vec![system(&text), model];
    let answer = t.agy(&request, &rows).await;
    assert!(answer.ok && answer.started);
    assert_eq!(answer.external_progress_marker, request.batch_id);
    rows[0]["created_at"] = json!("2020-01-01T00:00:00Z");
    rows.push(json!({"source":"MODEL", "type":"PLANNER_RESPONSE", "step_index":43,
        "created_at":chrono::Utc::now().to_rfc3339(), "tool_calls":[{"name":"ask_question"}]}));
    let wait = t.agy(&request, &rows).await;
    assert!(unproven(&wait));
    assert!(wait.evidence.starts_with("waiting_on_user:"));
    request.batch_id = None;
    let health = t.agy(&request, &rows).await;
    assert!(!health.started);
    let marker = health.external_progress_marker;
    assert_eq!(marker.as_deref(), Some("model_step:42"));
}

#[tokio::test]
async fn bridge_rejects_unscoped_or_failed_positives_without_losing_wait() {
    let tmp = short_tempdir();
    let (mut request, _) = frozen(tmp.path(), 1);
    let id = request.batch_id.clone().unwrap();
    let reply = Arc::new(Mutex::new(Value::Null));
    let next = reply.clone();
    let socket = tmp.path().join("b");
    bridge_peer(&socket, move |request| {
        assert_eq!(request["action"], "check_started");
        next.lock().unwrap().clone()
    });
    let bridge = LocalBridgeAdapter::new(socket, 3_000);
    for (ok, scoped, marker, valid) in [
        (true, true, id.as_str(), true),
        (true, true, "transcript_bytes:64", false),
        (true, true, "sys_msg_step:8", false),
        (false, true, id.as_str(), false),
        (false, true, "sys_msg_step:8", false),
        (true, true, "sys_msg_step:9", false),
        (true, true, "model_step:9", false),
        (false, false, "model_step:9", false),
        (true, false, "model_step:9", false),
    ] {
        request.batch_id = scoped.then(|| id.clone());
        request.last_known_marker = Some(marker.into());
        let wait = marker == "sys_msg_step:8";
        let note = if wait { "waiting_on_user: synthetic" } else { "synthetic" };
        *reply.lock().unwrap() =
            json!({"ok":ok, "started":!wait, "external_progress_marker":marker, "evidence":note});
        let answer = bridge.check_started(&request).await.unwrap();
        assert_eq!(answer.started, valid);
        let kept = (valid || (ok && !scoped)).then_some(marker);
        assert_eq!(answer.external_progress_marker.as_deref(), kept);
        assert_eq!(answer.evidence.starts_with("waiting_on_user:"), ok && wait);
    }
}

#[tokio::test]
async fn agy_only_attributes_a_complete_pointer_inside_the_system_delivery_segment() {
    let t = Transcripts(short_tempdir());
    let (request, text) = frozen(t.0.path(), 2);
    let message =
        |source: &str, content: &str| json!({"type":"SYSTEM_MESSAGE", "source":source, "content":content});
    let mut sdk = system(&text);
    sdk["source"] = json!("SYSTEM_SDK");
    let wrapped = format!("<SYSTEM_MESSAGE>\n{text}\n</SYSTEM_MESSAGE>");
    for row in [message("SYSTEM", &text), message("SYSTEM", &wrapped), sdk] {
        let answer = t.agy(&request, &[row]).await;
        assert!(answer.started);
        assert_eq!(answer.external_progress_marker, request.batch_id);
    }
    let peer = SENDER.replace("sender=system", "sender=peer");
    let preamble = "The following is a <SYSTEM_MESSAGE> not actually sent by the user. It is provided by the system as important information to pay attention to.";
    let generic = |content: String| json!({"type":"GENERIC", "source":"MODEL", "content":content});
    let rows = [
        message("SYSTEM_SDK", &text),
        message("SYSTEM", &format!("{peer}{text}")),
        message("SYSTEM", &format!("{SENDER}other\n{peer}{text}")),
        generic(format!("tool stdout\n{SENDER}{text}")),
        generic(format!("{preamble}\n<SYSTEM_MESSAGE>\n{peer}{text}\n</SYSTEM_MESSAGE>")),
    ];
    assert!(unproven(&t.agy(&request, &rows).await));
}
