//! The live dialogues against loopback servers.

use courier_testkit::codex;
use courier_worker::codex::{drive_socket, CodexDialog, IntroJob, OpenJob, TitleContext};
use courier_worker::{courier::adopt_daemon, grok::curl_post};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixListener;
use std::thread;
use std::time::Duration;

const LIMIT: Duration = Duration::from_secs(5);

#[tokio::test(flavor = "multi_thread")]
async fn codex_open_introduce_and_archive_roundtrips() {
    let (url, calls) = codex::serve(|method, _: &Value| {
        Some(match method {
            "initialize" | "thread/name/set" | "turn/start" | "thread/archive" => json!({}),
            "thread/start" => json!({"thread": {"id": "socket-thread"}, "model": "gpt-test"}),
            other => panic!("unexpected {other}"),
        })
    })
    .await;
    let drive = |mut dialog: CodexDialog| {
        tokio::task::block_in_place(|| drive_socket(&url, &mut dialog, LIMIT)).unwrap();
        assert!(dialog.is_done());
        assert_eq!(dialog.session_id(), Some("socket-thread"));
    };
    drive(CodexDialog::open_and_name(OpenJob {
        cwd: "/tmp/proj".into(),
        title: String::new(),
        model: None,
        title_context: TitleContext {
            project_label: "alpha".into(),
            job: "check".into(),
            settings: Default::default(),
        },
        writable_root: "/tmp/mail".into(),
    }));
    drive(CodexDialog::introduce(IntroJob {
        thread_id: "socket-thread".into(),
        text: "hello".into(),
        effort: Some("low".into()),
        writable_root: "/tmp/mail".into(),
    }));
    drive(CodexDialog::archive("socket-thread"));
    let calls = calls.lock().unwrap();
    let methods: Vec<&str> = calls.iter().map(|(method, _)| method.as_str()).collect();
    assert_eq!(
        methods.join(" "),
        "initialize thread/start thread/name/set initialize turn/start initialize thread/archive"
    );
    assert_eq!(calls[2].1["name"], "alpha｜check｜gpt-test");
}

#[test]
fn socket_adopt_roundtrip() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("daemon.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(LIMIT)).unwrap();
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line).unwrap();
        assert_eq!(line, "{\"cmd\":\"adopt\",\"target\":\"alpha.w1\"}\n");
        let reply = json!({"type": "adopted", "target": "alpha.w1", "versions": 0});
        writeln!(stream, "{reply}").unwrap();
    });
    assert_eq!(adopt_daemon(&path, "alpha.w1"), Ok(true));
    server.join().unwrap();
}

/// The Grok call is one HTTP/2 prior-knowledge POST and is not retried.
#[test]
fn socket_grok_sends_http2_preface_once() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("daemon.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(LIMIT)).unwrap();
        let mut preface = [0; 24];
        stream.read_exact(&mut preface).unwrap();
        assert_eq!(&preface, b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n");
        drop(stream);
        // The listener stays open, so a second connection would be seen.
        listener.set_nonblocking(true).unwrap();
        thread::sleep(Duration::from_millis(200));
        assert!(listener.accept().is_err(), "curl must not retry");
    });
    let err = curl_post(&path, "ListModels", &json!({})).unwrap_err();
    assert!(err.contains("ListModels"), "{err}");
    assert!(!err.to_ascii_lowercase().contains("http/1.1"));
    server.join().unwrap();
}
