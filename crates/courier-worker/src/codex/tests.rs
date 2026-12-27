use super::*;

fn parse(frame: &str) -> Value {
    serde_json::from_str(frame).unwrap()
}

fn answer(dialog: &mut CodexDialog, id: i64, result: Value) -> Vec<Value> {
    let frame = json!({"id": id, "result": result}).to_string();
    let frames = dialog.on_message(&frame).unwrap();
    frames.iter().map(|frame| parse(frame)).collect()
}

/// Goes through the handshake and returns the request that follows it.
fn first_request(dialog: &mut CodexDialog) -> Value {
    let start = dialog.start();
    assert_eq!(start.len(), 1);
    assert_eq!(parse(&start[0])["method"], "initialize");
    let next = answer(dialog, 1, json!({"ok": true}));
    assert_eq!(next[0], json!({"method": "initialized"}));
    next[1].clone()
}

fn open_job(title: &str, model: Option<&str>) -> OpenJob {
    OpenJob {
        cwd: "/proj".into(),
        title: title.into(),
        model: model.map(String::from),
        title_context: TitleContext {
            project_label: "alpha".into(),
            job: "review".into(),
            settings: Default::default(),
        },
        writable_root: "/mail/project-alpha".into(),
    }
}

#[test]
fn protocol_open_and_name_is_messages_only() {
    let mut dialog = CodexDialog::open_and_name(open_job("given title", Some("gpt-test")));
    assert_eq!(
        first_request(&mut dialog),
        json!({"id": 2, "method": "thread/start", "params": {
            "cwd": "/proj", "sandbox": "workspace-write", "approvalPolicy": "never",
            "model": "gpt-test",
            "config": {"sandbox_workspace_write": {"writable_roots": ["/mail/project-alpha"]}}
        }})
    );
    let noise = json!({"method": "thread/started", "params": {}}).to_string();
    assert!(dialog.on_message(&noise).unwrap().is_empty());
    let started = json!({"thread": {"id": "th-9"}, "model": "gpt-test"});
    let named = answer(&mut dialog, 2, started);
    assert_eq!(dialog.session_id(), Some("th-9"));
    assert_eq!(dialog.reported_model(), Some("gpt-test"));
    assert_eq!(named[0]["method"], "thread/name/set");
    assert_eq!(named[0]["params"]["name"], "given title");
    assert!(answer(&mut dialog, 3, json!({"ok": true})).is_empty());
    assert!(dialog.is_done());
}

#[test]
fn protocol_introduce_carries_effort_and_mail_root() {
    let mut dialog = CodexDialog::introduce(IntroJob {
        thread_id: "th-9".into(),
        text: "hello".into(),
        effort: Some("low".into()),
        writable_root: "/mail".into(),
    });
    assert_eq!(
        first_request(&mut dialog),
        json!({"id": 2, "method": "turn/start", "params": {
            "effort": "low", "threadId": "th-9", "input": [{"type": "text", "text": "hello"}],
            "sandboxPolicy": {
                "type": "workspaceWrite", "networkAccess": false, "writableRoots": ["/mail"]
            }
        }})
    );
    assert!(answer(&mut dialog, 2, json!({"turn": {"id": "t"}})).is_empty());
    assert!(dialog.is_done());
}

#[test]
fn protocol_error_names_the_step_and_archive_gone_is_success() {
    let mut dialog = CodexDialog::open_and_name(open_job("t", None));
    dialog.start();
    let refused = json!({"id": 1, "error": {"code": -1, "message": "no"}});
    let err = dialog.on_message(&refused.to_string()).unwrap_err();
    assert!(err.contains("step thread failed"), "{err}");
    let mut archive = CodexDialog::archive("th-1");
    assert_eq!(first_request(&mut archive)["method"], "thread/archive");
    let gone = json!({"id": 2, "error": {"message": "thread not found"}});
    archive.on_message(&gone.to_string()).unwrap();
    assert!(archive.is_done());
}

#[test]
fn protocol_thread_read_says_when_a_turn_is_running() {
    for (status, running) in [("active", true), ("idle", false)] {
        let mut dialog = CodexDialog::read_thread("th-9");
        let read = first_request(&mut dialog);
        assert_eq!(read["method"], "thread/read");
        assert_eq!(read["params"], json!({"threadId": "th-9", "includeTurns": false}));
        let thread = json!({"thread": {"id": "th-9", "status": {"type": status}}});
        assert!(answer(&mut dialog, 2, thread).is_empty());
        assert_eq!(dialog.is_running(), Some(running));
    }
}
