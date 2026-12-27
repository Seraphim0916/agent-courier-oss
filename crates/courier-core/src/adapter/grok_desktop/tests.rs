use super::*;
use serde_json::json;
use AdapterOutcomeKind::*;

#[test]
fn marker_roundtrip_keeps_colons_in_batch_id() {
    let marker =
        DeliverMarker { mode: SendMode::Queued, baseline_ms: 1_700_000_000_000, batch_id: "b:1:x".into() };
    assert_eq!(DeliverMarker::decode(&marker.encode()), Some(marker));
    for bad in ["gbd:x:1:b", "other:s:1:b", "gbd:s:1:"] {
        assert_eq!(DeliverMarker::decode(bad), None, "{bad}");
    }
}

#[test]
fn parse_threads_accepts_list_and_rejects_error_envelope() {
    let list = r#"[{"id":"a","title":"x","source":"local","status":"completed","lastUpdatedAt":5,"windowId":2,"instance":{}}]"#;
    assert_eq!(parse_threads(list).unwrap()[0].last_updated_at, 5);
    let refused = "{\n  \"status\": \"error\",\n  \"message\": \
                   \"no running Grok Build desktop instance found (is the app open?)\"\n}";
    let err = parse_threads(refused).unwrap_err().to_string();
    assert!(err.contains("no running"), "{err}");
    assert!(parse_threads("garbage").is_err());
}

#[test]
fn classify_send_maps_every_bridge_status() {
    let sent = |status| json!({"status": status, "threadId": "t", "windowId": 2, "threadTitle": "x"});
    let error = |text: &str| json!({"status": "error", "message": text});
    let bridge = |what| error(&format!("Cursor 3.33.23 desktop bridge {what}"));
    let not_running = "no running Grok Build desktop instance found (is the app open?)";
    let not_sendable = json!({"status": "not-sendable", "reason": "r"});
    for (code, out, kind) in [
        (0, sent("submitted"), TransportAccepted),
        (0, sent("queued"), Queued),
        (1, sent("submitted"), DeliveryUncertain),
        (1, json!({"status": "timeout"}), DeliveryUncertain),
        (1, json!({"status": "unknown-thread"}), SessionNotLoaded),
        (1, not_sendable, SessionNotLoaded),
        (1, error(not_running), ProvenNotSent),
        (1, error("thread ref \"abc\" was not found"), ProvenNotSent),
        (1, error("connect ECONNREFUSED /x.sock"), ProvenNotSent),
        (1, error("connect ENOENT /x.sock"), ProvenNotSent),
        (1, error("Desktop bridge is disabled."), ProvenNotSent),
        (1, bridge("request timed out"), DeliveryUncertain),
        (1, bridge("returned invalid JSON"), DeliveryUncertain),
        (1, bridge("returned HTTP 500"), DeliveryUncertain),
        (1, error("socket hang up"), DeliveryUncertain),
    ] {
        let result = classify_send(Some(code), &out.to_string(), "").0;
        assert_eq!(result, kind, "{code} {out}");
    }
    for (code, out) in [(None, ""), (Some(1), "not json")] {
        assert_eq!(classify_send(code, out, "").0, DeliveryUncertain);
    }
}

#[test]
fn evaluate_started_by_mode() {
    for (mode, status, updated, started) in [
        (SendMode::Submitted, "running", 100, true),
        (SendMode::Submitted, "completed", 101, true),
        (SendMode::Submitted, "completed", 100, false),
        (SendMode::Queued, "running", 150, false),
        (SendMode::Queued, "completed", 100, false),
        (SendMode::Queued, "completed", 150, true),
    ] {
        let marker = DeliverMarker { mode, baseline_ms: 100, batch_id: "b".into() };
        let thread = DesktopThread {
            id: "00000000-0000-4000-8000-000000000001".into(),
            title: "t".into(),
            status: status.into(),
            last_updated_at: updated,
        };
        let result = evaluate_started(&marker, &thread).0;
        assert_eq!(result, started, "{marker:?} {status} {updated}");
    }
}
