use super::*;
use courier_core::adapter::agy_sidecar::execute_agy_sidecar_shim;
use courier_core::adapter::build_adapter;
use courier_core::adapter::claude_socket::execute_claude_socket_shim;
use courier_core::adapter::codex_cli::CodexCliAdapter;
use courier_core::adapter::local_bridge::LocalBridgeAdapter;
use courier_core::adapter::ndjson_exec::NdjsonWireRequest;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;

/// Delivers through an adapter of this type whose program is this script.
async fn deliver(kind: &str, script: &str, more: &str, session: &str) -> AdapterDeliverOutcome {
    let tmp = short_tempdir();
    let program = write(tmp.path().join("program"), format!("#!/bin/sh\n{script}\n"), 0o755);
    let settings =
        format!("type='{kind}'; binary={program:?}; workdir={:?}; timeout_ms=15000; {more}", tmp.path());
    let adapter = build_adapter(&adapter(&settings)).unwrap();
    adapter.deliver(&deliver_request(session)).await.unwrap()
}

/// `codex exec resume` knows no sandbox flag, so the adapter never passes one on.
#[tokio::test]
async fn adapter_3_codex_cli_forbids_dash_s_and_streams_json() {
    let flags = vec!["-s".into(), "read-only".into()];
    let sandbox = CodexSandboxMode::WorkspaceWrite;
    let refused = CodexCliAdapter::new("codex".into(), None, sandbox, None, flags, Vec::new(), 5_000);
    assert!(refused.is_err());
    let script = r#"for arg in "$@"; do
  if [ "$arg" = "-s" ] || [ "$arg" = "--sandbox" ]; then exit 2; fi
done
cat >/dev/null
printf '{"type":"turn.started","turn_id":"codex-cli-turn-7"}\n'"#;
    let outcome = deliver("codex_cli", script, "model='gpt-test'", SESSION).await;
    assert_eq!(outcome.kind, VerifiedStarted);
    assert_eq!(outcome.turn_id.as_deref(), Some("codex-cli-turn-7"));
}

#[tokio::test]
async fn adapter_4_and_6_claude_and_agy_cli_report_the_start() {
    let claude = r#"printf '{"type":"system","session_id":"claude-sess-9"}\n'
printf '{"type":"result","session_id":"claude-sess-9","result":"ok"}\n'"#;
    let agy = r#"printf '{"status":"SUCCESS","response":"acknowledged"}\n'"#;
    for (kind, script, session) in [("claude_cli", claude, "claude-sess-9"), ("agy_cli", agy, SESSION)] {
        let outcome = deliver(kind, script, "", session).await;
        assert_eq!(outcome.kind, VerifiedStarted, "{kind}");
    }
}

/// The variables that would make Grok take itself for a child of Claude are not passed on.
#[tokio::test]
async fn adapter_8_grok_cli_headless_and_acp_stdio_strip_interfering_env() {
    let tmp = short_tempdir();
    let dump = tmp.path().join("env.txt");
    let script = format!(
        r#"env > {dump:?}
if [ -n "${{CLAUDE_PLUGIN_ROOT:-}}" ] || [ -n "${{CLAUDECODE:-}}" ] || [ -n "${{XAI_API_KEY:-}}" ]; then exit 9; fi
for last; do true; done
if [ "$last" = "stdio" ]; then
  while IFS= read -r line; do
    case "$line" in
      *'"id":1'*) printf '{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":1}}}}\n' ;;
      *'"id":2'*) printf '{{"jsonrpc":"2.0","id":2,"result":{{"sessionId":"ok"}}}}\n' ;;
      *'"id":3'*) printf '{{"jsonrpc":"2.0","id":3,"result":{{"stopReason":"end_turn"}}}}\n'; exit 0 ;;
    esac
  done
  exit 0
fi
printf '{{"status":"ok","reply":"resumed"}}\n'"#
    );
    for mode in ["headless_resume", "acp_stdio"] {
        let more = format!("model='grok-4'; mode='{mode}'");
        let outcome = deliver("grok_cli", &script, &more, SESSION).await;
        assert_eq!(outcome.kind, VerifiedStarted, "{mode}");
        let seen = fs::read_to_string(&dump).unwrap();
        assert!(seen.contains("AGENT_COURIER_DISPATCH=1"));
        assert!(!seen.contains("CLAUDE_PLUGIN_ROOT="));
    }
}

/// Bytes may have arrived once they were written, even if no answer comes back.
#[tokio::test]
async fn adapter_local_bridge_empty_reply_after_write_is_uncertain() {
    let tmp = short_tempdir();
    let socket = tmp.path().join("bridge.sock");
    let bridge = LocalBridgeAdapter::new(socket.clone(), 15_000);
    let request = deliver_request("isolated-bridge");
    let absent = bridge.deliver(&request).await.unwrap();
    assert_eq!(absent.kind, ProvenNotSent);
    let (received, outcome) = tokio::join!(silent_peer(&socket), bridge.deliver(&request));
    assert!(!received.is_empty());
    assert_eq!(outcome.unwrap().kind, DeliveryUncertain);
}

/// Takes one connection to its end and closes it without an answer, like the real Claude
/// socket, whether it took the message or not.
async fn silent_peer(socket: &Path) -> String {
    let listener = UnixListener::bind(socket).unwrap();
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut text = String::new();
    stream.read_to_string(&mut text).await.unwrap();
    stream.shutdown().await.unwrap();
    text
}

#[tokio::test]
async fn adapter_5_claude_socket_is_started_only_by_its_transcript() {
    let tmp = short_tempdir();
    let socket = tmp.path().join("claude.sock");
    let transcript = write(tmp.path().join("projects/proj-a/claude-desk-1.jsonl"), "", 0o644);
    let shim = claude_shim(&socket, &tmp.path().join("projects"));
    let id = "0123456789abcdef".repeat(4);
    let request = DeliverRequest {
        batch_id: id.clone(),
        pointer_text: format!("[agent-courier|box] Inbox batch 0123456789abcdef (1 new, 0 revised): new: /tmp/TASK.md (sha256:0123456789abcdef) (manifest: /tmp/manifests/box/{id}.json)"),
        ..deliver_request("claude-desk-1")
    };
    let pointer = request.pointer_text.clone();
    let query = NdjsonWireRequest::Deliver { request };
    let (received, answer) = tokio::join!(silent_peer(&socket), execute_claude_socket_shim(&shim, &query));
    let (exit, body) = answer.unwrap();
    assert_eq!(exit, 0);
    let answer: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(answer["status"], "transport_accepted");
    assert!(received.contains("\"type\":\"auth\"") && received.contains(&pointer));
    let record = json!({"type":"queue-operation", "operation":"enqueue", "content":pointer});
    fs::write(transcript, format!("{record}\n")).unwrap();
    let check = CheckStartedRequest { batch_id: Some(id), ..check_request("claude-desk-1") };
    assert!(claude_check(&shim, &check).await.started);
}

/// The sidecar puts its own system message into the transcript, which proves the start.
#[tokio::test]
async fn adapter_7_agy_sidecar_finds_its_system_message() {
    let tmp = short_tempdir();
    let transcript = agy_transcript(tmp.path(), SESSION);
    let script = format!(
        r#"#!/bin/sh
printf '{{"step_index":4,"source":"SYSTEM","type":"SYSTEM_MESSAGE","content":"[Message] timestamp=2099-01-01T00:00:00Z sender=system priority=HIGH content=%s"}}\n' "$3" >> {transcript:?}
"#
    );
    let agentapi = write(tmp.path().join("agentapi"), &script, 0o755);
    let id = "0123456789abcdef".repeat(4);
    let request = DeliverRequest {
        batch_id: id.clone(),
        pointer_text: format!("[agent-courier|box] Inbox batch 0123456789abcdef (1 new, 0 revised): new: /tmp/TASK.md (sha256:0123456789abcdef) (manifest: /tmp/manifests/box/{id}.json)"),
        ..deliver_request(SESSION)
    };
    let shim = agy_shim(&agentapi, tmp.path(), 300);
    let query = NdjsonWireRequest::Deliver { request };
    let (exit, body) = execute_agy_sidecar_shim(&shim, &query).await.unwrap();
    assert_eq!(exit, 0);
    let answer: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(answer["status"], "verified_started");
}

fn program(dir: &Path, script: &str, timeout_ms: u64) -> std::sync::Arc<dyn CourierAdapter> {
    let path = write(dir.join("program"), format!("#!/bin/sh\n{script}\n"), 0o755);
    build_adapter(&adapter(&format!("type='ndjson_exec'; program={path:?}; timeout_ms={timeout_ms}"))).unwrap()
}

/// Exit code 75 asks for another try. A program that hangs may have sent the letter.
#[tokio::test]
async fn adapter_ndjson_exec_protocol_handles_tempfail_and_timeout() {
    for (script, timeout_ms, expected) in
        [("echo 'target busy' >&2\nexit 75", 15_000, ProvenNotSent), ("sleep 10", 150, DeliveryUncertain)]
    {
        let tmp = short_tempdir();
        let outcome = program(tmp.path(), script, timeout_ms).deliver(&deliver_request(SESSION)).await;
        assert_eq!(outcome.unwrap().kind, expected);
    }
}

/// A program that reports a failure, in its answer or by its end, has not delivered. What was
/// not sent stays that, whatever the program ended with.
#[tokio::test]
async fn ndjson_exec_failure_is_never_a_delivery() {
    for (ok, status, code, expected) in [
        (true, "verified_started", 0, VerifiedStarted),
        (true, "transport_accepted", 0, TransportAccepted),
        (false, "verified_started", 0, DeliveryUncertain),
        (false, "transport_accepted", 0, DeliveryUncertain),
        (false, "queued", 0, DeliveryUncertain),
        (true, "verified_started", 1, DeliveryUncertain),
        (true, "queued", 3, DeliveryUncertain),
        (false, "session_busy", 1, SessionBusy),
        (false, "proven_not_sent", 1, ProvenNotSent),
        (true, "session_busy", 0, SessionBusy),
    ] {
        let tmp = short_tempdir();
        let answer = json!({"ok":ok, "status":status, "started":true, "evidence":"made up"});
        let script = format!("read -r line\necho '{answer}'\nexit {code}");
        let adapter = program(tmp.path(), &script, 15_000);
        let outcome = adapter.deliver(&deliver_request(SESSION)).await.unwrap();
        assert_eq!(outcome.kind, expected, "ok={ok} {status} exit {code}");
        let check = adapter.check_started(&check_request(SESSION)).await.unwrap();
        assert_eq!(check.started, ok && code == 0, "ok={ok} exit {code}");
    }
}
