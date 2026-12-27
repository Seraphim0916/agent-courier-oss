use super::AdapterOutcomeKind as Kind;
use super::DeliveryStage::*;
use super::*;
use courier_core::adapter::build_adapter_with_context;
use courier_core::adapter::claude_socket::SecretToken;
use courier_core::adapter::local_bridge::LocalBridgeAdapter;
use courier_core::adapter::ndjson_exec::NdjsonWireRequest;

/// Three deliveries of an older version wait for their start inside the grace time without a
/// halt. Their starts release only the fourth letter, and the fifth waits for the interval.
#[tokio::test]
async fn p1_2_s46_r3_busy_confirm_grace_window_prevents_false_halt() {
    let mut b = Bench::new(&[Kind::TransportAccepted], |config| {
        config.confirm_grace_secs = 120;
        config.min_send_interval_ms = 3_000;
    });
    b.recipient.script().scoped = true;
    let now = 1_700_000_012_000;
    let accepted: Vec<_> = (0..3)
        .map(|i| {
            let at = now - 8_000 + i * 4_000;
            (b.accepted_before(&format!("BUSY-{}.md", i + 1), None, at), at)
        })
        .collect();
    b.restart();
    let pending = b.waiting();
    assert!(pending.iter().all(|row| row.stage == TransportAccepted));
    let rows: Vec<_> = pending.into_iter().map(|row| (row.batch_id, row.updated_at_ms)).collect();
    assert_eq!(rows, accepted);
    b.letter("BUSY-4.md", "work");
    for offset in [500, 3_000, 39_999] {
        let report = b.tick(now + offset).await;
        assert!(!report.circuit_halted && report.dispatched_batches.is_empty());
        let snap = b.snap(now + offset);
        assert!(!snap.halted);
        assert_eq!(snap.consecutive_uncertain, 0);
        assert_eq!(b.load(now + offset), (3, 1, 3));
        assert!(b.calls().is_empty());
    }
    assert!(!b.halted());
    b.recipient.script().started = true;
    let start = now + 40_000;
    let report = b.tick(start).await;
    assert!(!report.circuit_halted);
    let sent = report.dispatched_batches;
    assert_eq!(sent.len(), 4);
    assert!(sent.iter().all(|(_, stage)| *stage == VerifiedStarted));
    assert!(sent.iter().zip(&accepted).all(|(sent, before)| sent.0 == before.0));
    assert_eq!(b.load(start), (0, 0, 4));
    assert_eq!(b.snap(start).consecutive_uncertain, 0);
    b.letter("BUSY-5.md", "work");
    for offset in [500, 2_999] {
        let held = b.tick(start + offset).await;
        assert!(held.min_interval_held && held.dispatched_batches.is_empty());
        assert_eq!(b.calls().len(), 1);
    }
    let released = b.tick(start + 3_000).await.dispatched_batches;
    assert_eq!(released.len(), 1);
    assert_eq!(released[0].1, VerifiedStarted);
    let calls = b.calls();
    let names: Vec<_> = calls.iter().map(|call| &call.files[0].name).collect();
    assert_eq!(names, ["BUSY-4.md", "BUSY-5.md"]);
}

#[test]
fn p1_4_symlink_overlap_and_unsafe_library_mailbox_id_rejected() {
    let tmp = short_tempdir();
    let (inbox, link) = (tmp.path().join("inbox"), tmp.path().join("state-link"));
    fs::create_dir(&inbox).unwrap();
    std::os::unix::fs::symlink(inbox.join("nested-state"), &link).unwrap();
    let valid = |state: &Path| {
        let target = target("sym", &inbox, codex_ws("ws://127.0.0.1:18796"));
        config(state, vec![target]).validate().is_ok()
    };
    assert!(valid(&tmp.path().join("state")));
    assert!(!valid(&link), "a state directory inside an inbox");
    for (id, accepted) in [("safe", true), ("../escape", false), ("-leading-dash", false)] {
        let frozen = freeze_batch(tmp.path(), id, &inbox, Vec::new(), 10);
        assert_eq!(frozen.is_ok(), accepted, "{id}");
    }
}

#[tokio::test]
async fn claude_review_b4_preserve_env_allowlist_retains_specified_vars() {
    let tmp = short_tempdir();
    let dump = tmp.path().join("env.txt");
    let script = format!("#!/bin/sh\nenv > {dump:?}\nprintf '{{\"type\":\"result\",\"session_id\":\"s1\"}}\\n'\n");
    let claude = write(tmp.path().join("claude"), &script, 0o755);
    let environment = [
        ("ANTHROPIC_CUSTOM_TEST_BASE", "http://127.0.0.1:8787"),
        ("CLAUDE_UNLISTED_CONTAMINATION", "should_be_removed"),
    ];
    for (name, value) in environment {
        unsafe { std::env::set_var(name, value) };
    }
    let settings = format!("type='claude_cli'; binary={claude:?}; workdir={:?}; timeout_ms=15000", tmp.path());
    let keep = ["ANTHROPIC_CUSTOM_TEST_BASE".to_string()];
    let adapter = build_adapter_with_context("b4", tmp.path(), &keep, &adapter(&settings));
    let outcome = adapter.unwrap().deliver(&deliver_request(SESSION)).await.unwrap();
    for (name, _) in environment {
        unsafe { std::env::remove_var(name) };
    }
    assert_eq!(outcome.kind, Kind::VerifiedStarted);
    let seen = fs::read_to_string(&dump).unwrap();
    assert!(seen.contains("ANTHROPIC_CUSTOM_TEST_BASE=http://127.0.0.1:8787"));
    assert!(!seen.contains("CLAUDE_UNLISTED_CONTAMINATION="));
}

#[test]
fn r3_defaults_token_descriptors_and_archive_acks() {
    let bridge = adapter("type='local_bridge'");
    assert!(matches!(bridge, AdapterConfig::LocalBridge { timeout_ms: 25_000, .. }));
    let parsed: CourierConfig = toml::from_str("state_dir='/tmp/example'\ntargets=[]").unwrap();
    assert_eq!(parsed.confirm_grace_secs, 600);
    for descriptor in [-1, 0, 1, 2] {
        assert!(SecretToken::read_from_fd(descriptor).is_err());
    }
    let rules = PureAckRules::default();
    for (name, ack) in [("ACK.tar.gz", true), ("TASK-RECEIPT.utf-8", true), ("HANDBACK.tar.gz", false)] {
        assert_eq!(is_pure_ack(name, b"", &rules).unwrap(), ack, "{name}");
    }
}

#[tokio::test]
async fn r3_bridge_refuses_bad_sessions_and_relative_sockets() {
    let tmp = short_tempdir();
    let bridge = LocalBridgeAdapter::new(tmp.path().join("nonexistent.sock"), 5_000);
    let outcome = bridge.deliver(&deliver_request("--flag-injection")).await.unwrap();
    assert_eq!(outcome.kind, Kind::ProvenNotSent);
    assert!(outcome.evidence.contains("invalid target_session"));
    let answer = bridge.check_started(&check_request("../escape")).await.unwrap();
    assert!(!answer.started);
    assert!(answer.evidence.contains("invalid target_session"));
    let agentapi = write(tmp.path().join("agentapi"), "#!/bin/sh\nexit 0\n", 0o755);
    let backend = BridgeBackend::AgySidecar(agy_shim(&agentapi, tmp.path(), 50));
    let socket = Some(PathBuf::from("relative-bridge.sock"));
    let server = run_resident_bridge_server("agy-test", tmp.path(), socket, backend);
    assert!(server.await.is_err());
}

/// A request line of more than 100 KiB passes the bridge in one piece.
#[tokio::test]
async fn r3_large_batch_passes_the_resident_bridge() {
    let s = studio(None, |_| ()).await;
    let mut request = deliver_request(SESSION);
    request.files.extend((0..350).map(|i| {
        let name = format!("TASK-BATCH-ITEM-{i:04}-LONG-DESCRIPTIVE-REPORT.md");
        BatchFileEntry {
            path: Path::new("/tmp/example-inbox").join(&name),
            name,
            sha256: format!("{i:064x}"),
            sha256_prefix: format!("{i:016x}"),
            size: 4096,
            mtime_ns: 1_700_000_000_000_000_000,
            kind: FileChangeKind::New,
        }
    }));
    let line = serde_json::to_vec(&NdjsonWireRequest::Deliver { request: request.clone() });
    assert!(line.unwrap().len() > 100 * 1024);
    let bridge = LocalBridgeAdapter::new(s.bench.state("bridges/box.sock"), 5_000);
    let outcome = bridge.deliver(&request).await.unwrap();
    assert_eq!(outcome.kind, Kind::TransportAccepted, "{outcome:?}");
}
