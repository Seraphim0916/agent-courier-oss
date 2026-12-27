use super::fakes::{Trial, STATE_DIR};
use super::*;
use crate::agy;
use std::thread::{self, JoinHandle};
use std::time::Duration;

#[test]
fn grok_open_checks_sidebar_then_speaks_only_the_proven_methods() {
    let mut t = Trial::new("");
    t.sidebar("/somewhere/else");
    let err = t.open_grok(Some("high")).unwrap_err();
    assert_eq!(err.step, "sidebar", "{err}");
    assert!(err.message.contains("open the folder once in Grok Build"), "{err}");
    assert!(t.grok.calls.is_empty(), "refused before any session call");
    assert!(!t.table().exists());
    t.sidebar(&t.grok.folder);
    let session = t.open_grok(Some("high")).unwrap();
    let expected = "ListModels ListSessions CreateSession PushAgentHostSessionPermissions \
                    SetSessionTitle SendMessage ListSessions";
    assert_eq!(t.grok.methods().join(" "), expected);
    assert_eq!(session, t.grok.session_id);
    assert_eq!(t.courier.baselines, 1);
    let row = t.row();
    assert_eq!(row.vendor, "grok");
    assert_eq!(row.state, "open");
    assert_eq!(row.model, "grok-4.7");
    assert_eq!(row.title, "alpha｜check job｜grok-4.7");
    let again = t.open_grok(None).unwrap_err();
    assert_eq!(list_session_if_open(&again), Some(session.as_str()), "{again}");
    assert_eq!(t.grok.methods().join(" "), expected, "no second session");
}

#[test]
fn grok_open_without_model_or_default_reads_session_reported_model_and_never_guesses() {
    let mut t = Trial::new(
        "state_dir = \"/tmp/state\"\n\n[worker]\ntitle_suffix = \"（node）\"\n\n\
         [worker.models]\n\"grok-4.8-live\" = \"Grok 4.8\"\n",
    );
    t.grok.reports_only = Some("grok-4.8-live");
    t.open_grok(None).unwrap();
    let mut calls = t.grok.calls.iter();
    let (_, sent) = calls.find(|(method, _)| method == "SendMessage").unwrap();
    assert!(sent.get("requestedModel").is_none(), "must not guess requestedModel when --model is omitted");
    let row = t.row();
    assert_eq!(row.model, "grok-4.8-live");
    assert_eq!(row.title, "alpha｜check job｜Grok 4.8（node）");
    assert_eq!(t.grok.title, row.title);
}

#[test]
fn grok_close_refuses_running_and_archives_without_delete() {
    let mut t = Trial::new(STATE_DIR);
    t.open_grok(Some("high")).unwrap();
    t.grok.calls.clear();
    t.grok.status = "AGENT_HOST_SESSION_STATUS_RUNNING";
    let err = t.close(false).unwrap_err();
    assert_eq!(err.step, "turn", "{err}");
    assert!(!err.message.contains("SECRET"), "{err}");
    assert!(!t.grok.archived);
    assert!(!t.progress().closing);
    t.grok.status = "IDLE";
    t.close(false).unwrap();
    assert!(t.grok.archived);
    assert!(!t.grok.methods().iter().any(|method| method.contains("Delete")));
}

fn requests(dir: &Path) -> Vec<PathBuf> {
    let entries = fs::read_dir(dir).into_iter().flatten().flatten();
    let is_request = |path: &PathBuf| {
        let name = path.file_name().unwrap().to_string_lossy();
        !name.starts_with('.') && name.ends_with(".json") && !name.ends_with(".answer.json")
    };
    entries.map(|entry| entry.path()).filter(is_request).collect()
}

/// Plays the opener: answers the first request without an answer, and returns that request.
fn answer_next(t: &Trial, answer: &'static str) -> JoinHandle<Value> {
    let dir = t.env.agy_requests.clone();
    thread::spawn(move || {
        for _ in 0..50 {
            thread::sleep(Duration::from_millis(60));
            for request in requests(&dir) {
                let stem = request.file_stem().unwrap().to_str().unwrap();
                let file = agy::answer_path(&dir, stem);
                if !file.exists() {
                    fs::write(file, answer).unwrap();
                    return serde_json::from_slice(&fs::read(&request).unwrap()).unwrap();
                }
            }
        }
        panic!("no request was written");
    })
}

#[test]
fn antigravity_open_adds_only_on_ok_and_does_not_send_twice() {
    let mut t = Trial::new("");
    let opener = answer_next(&t, r#"{"ok":false,"error":"title mismatch"}"#);
    let err = t.open_agy(None).unwrap_err();
    opener.join().unwrap();
    assert_eq!(err.step, "answer", "{err}");
    assert!(err.message.contains("title mismatch"), "{err}");
    assert_eq!(t.courier.registers, 0);
    assert!(!t.table().exists());

    // After a refusal the next open writes a new request; this one stays without an answer.
    let err = t.open_agy(Some("gemini")).unwrap_err();
    assert_eq!(err.step, "answer", "{err}");
    let sent = requests(&t.env.agy_requests).len();
    assert_eq!(sent, 2, "must write a new request after ok:false");

    let opener = answer_next(
        &t,
        r#"{"ok":true,"conversation_id":"conv-9","model":"gemini","title":"alpha｜check job｜gemini"}"#,
    );
    assert_eq!(t.open_agy(Some("gemini")).unwrap(), "conv-9");
    let request = opener.join().unwrap();
    let sent = requests(&t.env.agy_requests).len();
    assert_eq!(sent, 2, "unanswered request must not be sent twice");
    assert_eq!(t.courier.registers, 1);
    assert_eq!(request["project"], "alpha");
    assert_eq!(request["name"], "w1");
    assert_eq!(request["folder"], t.grok.folder);
    assert_eq!(request["model"], "gemini");
    assert!(request["prompt"].as_str().unwrap().contains("Antigravity"));
    let row = t.row();
    assert_eq!(row.vendor, "antigravity");
    assert_eq!(row.session_id, "conv-9");
    assert_eq!(row.state, "open");
}

#[test]
fn antigravity_close_needs_archived_true() {
    let mut t = Trial::new(STATE_DIR);
    let opener = answer_next(
        &t,
        r#"{"ok":true,"project":"alpha","name":"w1","model":"gemini-3.5-pro","conversation_id":"conv-9"}"#,
    );
    t.open_agy(Some("gemini-3.5-pro")).unwrap();
    opener.join().unwrap();
    let opener = answer_next(&t, r#"{"ok":true,"action":"archive","conversation_id":"conv-9"}"#);
    assert_eq!(t.close(true).unwrap_err().step, "archive");
    opener.join().unwrap();
    let opener = answer_next(&t, r#"{"ok":true,"action":"archive","archived":true,"conversation_id":"conv-9"}"#);
    t.close(true).unwrap();
    let request = opener.join().unwrap();
    assert!(t.progress().archived);
    assert!(t.progress().closed);
    assert_eq!(request["action"], "archive");
    assert_eq!(request["conversation_id"], "conv-9");
}

#[test]
fn claude_add_prints_transcript_dir_and_refuses_a_desktop_session_id() {
    let mut t = Trial::new("");
    let err = t.add_claude("local_abcdefab-0123-4def-8abc-000000000005").unwrap_err();
    assert_eq!(err.step, "session");
    assert!(err.message.contains("$CLAUDE_CODE_SESSION_ID"), "{err}");
    assert_eq!(t.courier.registers, 0);
    assert!(!t.table().exists());
    let added = t.add_claude("00000000-0000-4000-8000-000000000111").unwrap();
    let transcripts = shell_quote(&t.env.home.join(".claude/projects").display().to_string());
    let line = added.bridge.expect("claude bridge line");
    let expected = format!("bridge --target alpha.w1 claude-socket --transcript-dir {transcripts}");
    assert!(line.ends_with(&expected), "unexpected bridge line: {line}");
}
