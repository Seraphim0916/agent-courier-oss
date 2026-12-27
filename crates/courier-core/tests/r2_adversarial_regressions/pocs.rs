use super::AdapterOutcomeKind as Kind;
use super::*;
use courier_core::adapter::build_adapter;
use courier_core::adapter::claude_socket::SecretToken;
use courier_core::fs_sec::FileFingerprint;
use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;

#[test]
fn poc_1_file_fingerprint_preserves_integer_seconds_and_blocks_hardlinks() {
    let tmp = short_tempdir();
    let file = write(tmp.path().join("t1.txt"), "same-len", 0o644);
    let [first, second] = [1_700_000_100, 1_700_000_200].map(|seconds| {
        set_modified(&file, Duration::from_secs(seconds));
        FileFingerprint::from_metadata(&fs::symlink_metadata(&file).unwrap())
    });
    assert_ne!(first.mtime_ns, second.mtime_ns, "whole seconds count too");
    let inbox = tmp.path().join("inbox");
    fs::create_dir(&inbox).unwrap();
    fs::hard_link(&file, inbox.join("HARDLINKED.md")).unwrap();
    let scan = scan_inbox(&inbox, PermissionPolicy::RequirePublicOrGroupRead);
    let ScanOutcome::Available { files, .. } = scan else {
        panic!("the inbox cannot be read");
    };
    assert!(files.is_empty(), "a file with a second name is refused");
}

/// A session name never leaves the transcript directory.
#[tokio::test]
async fn poc_2_and_claude_e3_session_id_path_traversal_blocked() {
    let tmp = short_tempdir();
    let secret = json!({"type":"queue-operation", "operation":"enqueue", "content":"0123456789abcdef"});
    let outside = tmp.path().join("secret_outside.jsonl");
    write(outside, secret.to_string(), 0o644);
    let root = tmp.path().join("transcripts");
    fs::create_dir(&root).unwrap();
    let shim = claude_shim(&tmp.path().join("unused.sock"), &root);
    let answer = claude_check(&shim, &check("../secret_outside", BATCH)).await;
    assert!(!answer.started);
    assert_eq!(answer.external_progress_marker, None, "not even its size");
}

#[tokio::test]
async fn poc_5_and_p0_2_short_batch_id_no_panic_and_flag_injections_rejected() {
    let tmp = short_tempdir();
    let grok = write(tmp.path().join("grok"), "#!/bin/sh\nprintf '{\"ok\":true}\\n'\n", 0o755);
    let grok = build_adapter(&adapter(&format!(
        "type='grok_cli'; binary={grok:?}; workdir={:?}; timeout_ms=15000",
        tmp.path()
    )));
    let short = DeliverRequest { batch_id: "abcd".into(), ..deliver_request(SESSION) };
    let outcome = grok.unwrap().deliver(&short).await.unwrap();
    assert_eq!(outcome.kind, Kind::VerifiedStarted);
    let serve = "type='grok_cli'; mode='agent_serve_ws'; ws_url='ws://";
    let local = format!("{serve}127.0.0.1:2419'");
    let remote = format!("{serve}192.0.2.99:2419'");
    let unsafe_flag = "type='codex_cli'; extra_args=['-sdanger-full-access']";
    for (session, settings, valid) in [
        (SESSION, "type='claude_cli'", true),
        ("--dangerously-skip-permissions", "type='claude_cli'", false),
        (SESSION, "type='codex_cli'", true),
        (SESSION, unsafe_flag, false),
        (SESSION, &local, true),
        (SESSION, &remote, false),
    ] {
        let target = TargetConfig {
            session_id: session.into(),
            ..target("bad", &tmp.path().join("inbox"), adapter(settings))
        };
        let result = config(&tmp.path().join("state"), vec![target]).validate();
        assert_eq!(result.is_ok(), valid, "{session} {settings}: {result:?}");
    }
}

/// Neither bytes that are no text nor a client that never finishes its line stop the daemon.
#[tokio::test]
async fn poc_6_daemon_sock_survives_invalid_utf8_and_half_open_client() {
    let tmp = short_tempdir();
    let inbox = tmp.path().join("inbox");
    fs::create_dir(&inbox).unwrap();
    let alpha = target("alpha", &inbox, codex_ws("ws://127.0.0.1:19998"));
    let config = config(&tmp.path().join("state"), vec![alpha]);
    let path = tmp.path().join("config.toml");
    config.save_to_path(&path).unwrap();
    assert_eq!(capture_baseline(&path, "alpha").unwrap(), 0);
    let socket = config.effective_socket_path();
    let daemon = tokio::spawn(async move { run_daemon(&path, false).await });
    assert!(socket_answers(&socket, Duration::from_secs(10)).await);
    let _half_open = UnixStream::connect(&socket).await.unwrap();
    let mut client = UnixStream::connect(&socket).await.unwrap();
    client.write_all(&[0xff, 0x0a]).await.unwrap();
    let _ = client.shutdown().await;
    let ping = try_send_control_request(&socket, &ControlRequest::Ping);
    let pong = tokio::time::timeout(Duration::from_secs(2), ping).await;
    assert!(matches!(pong.unwrap().unwrap(), Some(ControlResponse::Pong { .. })));
    let _ = try_send_control_request(&socket, &ControlRequest::Shutdown).await;
    let ended = tokio::time::timeout(Duration::from_secs(3), daemon).await;
    assert!(ended.unwrap().unwrap().is_ok());
}

/// The record that proves the start may stand behind more than 1 MiB of other lines.
#[tokio::test]
async fn claude_review_e1_transcript_over_1mib_streams_to_end() {
    let tmp = short_tempdir();
    let filler = json!({"type":"assistant", "message":"x".repeat(1024)});
    let id = "fedcba9876543210".repeat(4);
    let record = json!({
        "type":"queue-operation", "operation":"enqueue",
        "content":format!("[agent-courier|box] Inbox batch {} (1 new, 0 revised): new: /tmp/TASK.md (sha256:0123456789abcdef) (manifest: /tmp/manifests/box/{id}.json)", &id[..16])
    });
    let text = format!("{}{record}\n", format!("{filler}\n").repeat(1_400));
    assert!(text.len() > 1_200_000);
    let large = tmp.path().join("projects/p/large-session.jsonl");
    write(large, &text, 0o644);
    let shim = claude_shim(&tmp.path().join("unused.sock"), &tmp.path().join("projects"));
    let request = check("large-session", &id);
    assert!(claude_check(&shim, &request).await.started);
}

#[test]
fn claude_review_e2_secret_token_redacts_debug_and_pops_env() {
    let mut shim = claude_shim(Path::new("/tmp/example.sock"), Path::new("/tmp"));
    shim.token = SecretToken::new("SUPER_SENSITIVE_TOKEN_VALUE");
    let shown = format!("{shim:?}");
    assert!(shown.contains("[REDACTED]") && !shown.contains("SUPER_SENSITIVE_TOKEN_VALUE"));
    let name = format!("TEST_COURIER_TOK_{}", std::process::id());
    unsafe { std::env::set_var(&name, "ephemeral_tok_123") };
    assert!(SecretToken::pop_from_env(&name).is_some());
    assert!(std::env::var(&name).is_err(), "still set");
}
