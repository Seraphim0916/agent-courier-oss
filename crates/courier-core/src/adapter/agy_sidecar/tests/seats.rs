//! Which seat of a shared socket may be sent to, and in which way.

use super::*;

const W1: &str = "11111111-1111-1111-1111-111111111111";
const W2: &str = "22222222-2222-2222-2222-222222222222";
const W3: &str = "44444444-4444-4444-4444-444444444444";
const M1: &str = "33333333-3333-3333-3333-333333333333";
const CONTROLLER: &str = "55555555-5555-5555-5555-555555555555";
const DRIFTED: &str = "66666666-6666-6666-6666-666666666666";

/// A model seat (its socket named through a symlink), siblings with a relative and with no socket
/// path, an effort-only seat, a forbidden conversation, and a seat of another socket.
fn shared_socket(lab: &Lab) -> (CourierConfig, SidecarModelBindings) {
    let socket = lab.socket();
    let alias = lab.path("alias/bridges/AgentA-1.sock").display().to_string();
    let foreign = lab.path("state/bridges/AgentA-2.sock").display().to_string();
    let neon = "model='gemini-4-neon-xhigh'";
    lab.seats(&[
        ("AgentA-1-W1", W1, "model='gemini-4-hydrogen-high'", &alias),
        ("AgentA-1-W2", W2, "", "bridges/AgentA-1.sock"),
        ("AgentA-1-W3", W3, "effort='high'", &socket),
        ("AgentA-1-Operator", FORBIDDEN, neon, &socket),
        ("AgentA-1", CONTROLLER, "", ""),
        ("AgentA-2-W1", M1, "model='gemini-4-carbon-high'", &foreign),
    ])
}

async fn assert_refused(shim: &AgySidecarShimConfig, mailbox: &str, session: &str, text: &str, why: &str) {
    let (code, reply) = deliver(shim, mailbox, session, text).await;
    let case = format!("{mailbox}/{session} {text}: {reply}");
    assert_eq!(code, EXIT_CODE_PROVEN_NOT_SENT, "{case}");
    assert_eq!(reply["ok"], false, "{case}");
    assert_eq!(reply["status"], "proven_not_sent", "{case}");
    assert_evidence(&reply, why);
}

#[test]
fn shared_socket_binds_each_seat_by_itself() {
    let (config, seats) = shared_socket(&Lab::new());
    assert!(SidecarModelBindings::any_local_bridge_override(&config));
    assert!(!seats.is_empty());
    for (mailbox, session) in [("AgentA-1-W1", W1), ("AgentA-1-W1", DRIFTED), ("AgentA-1-W3", W3)] {
        assert!(seats.is_model_bound(mailbox, session), "{mailbox}/{session}");
    }
    let model = seats.active_model_for("AgentA-1-W1", W1);
    assert_eq!(model, Some("gemini-4-hydrogen-high"));
    assert_eq!(seats.active_model_for("AgentA-1-Operator", FORBIDDEN), None);
    for (mailbox, session) in [("AgentA-1-W1", W1), ("AgentA-1-W2", W2), ("AgentA-1", CONTROLLER)] {
        assert_eq!(seats.refusal_reason(mailbox, session), None, "{mailbox}");
    }
}

#[tokio::test]
async fn seats_that_may_not_be_sent_to_never_start_agentapi() {
    let lab = Lab::new();
    let shim = lab.shim(shared_socket(&lab).1);
    lab.transcript(W1);
    let forbidden = "strictly forbidden conversation target";
    let upper = FORBIDDEN.to_ascii_uppercase();
    let text = format!("Inbox batch {BATCH}");
    let refused = "refused pre-send for model=gemini-4-hydrogen-high";
    let bad_case = "11111111-1111-1111-1111-11111111111A";
    for (mailbox, session, why) in [
        ("AgentA-1-W1", DRIFTED, refused),
        ("AgentA-1-W2", W1, refused),
        ("AgentA-1-W3", W3, "refused pre-send for effort=high"),
        ("AgentA-1-Operator", FORBIDDEN, forbidden),
        ("AgentA-1-Operator", &upper, forbidden),
        ("AgentA-1", FORBIDDEN, forbidden),
        ("AgentA-1", "abcdefab-0123-4def-8abc-000000000001", forbidden),
        ("AgentA-2-W1", M1, "another bridge socket"),
        ("AgentA-1-W1", bad_case, "drifted from configured session"),
    ] {
        assert_refused(&shim, mailbox, session, &text, why).await;
    }
    let mut rootless = shim.clone();
    rootless.transcript_root = None;
    let why = "requires a valid --transcript-root directory";
    assert_refused(&rootless, "AgentA-1-W1", W1, &text, why).await;
    let unbound = lab.shim(SidecarModelBindings::default());
    for session in [FORBIDDEN, &upper] {
        assert_refused(&unbound, "AgentA-1", session, &text, forbidden).await;
    }
    // Text that `agentapi` could read as an option.
    for text in ["--as-user", "--model=gemini-4-neon-xhigh", "--title=spoof", "-x", "-"] {
        let why = "pointer_text must not start with '-'";
        assert_refused(&shim, "AgentA-1-W1", W1, text, why).await;
        assert_refused(&unbound, "AgentA-1", W1, text, why).await;
    }
    assert_eq!(lab.argv(), None);
}

#[tokio::test]
async fn model_seat_is_sent_as_user_and_its_sibling_the_old_way() {
    let lab = Lab::new();
    let mut shim = lab.shim(shared_socket(&lab).1);
    shim.confirm_wait_ms = 500;
    let mut argv = String::new();
    let as_user = "--as-user\n--model=gemini-4-hydrogen-high\n";
    for (seat, session, options, receipt) in
        [("AgentA-1-W1", W1, as_user, "user"), ("AgentA-1-W2", W2, "", "system")]
    {
        let transcript = lab.transcript(session);
        fs::write(&transcript, "").unwrap();
        let text = pointer(seat);
        let arrival = match receipt {
            "user" => {
                let content = format!("<USER_REQUEST>\n{text}\n</USER_REQUEST>");
                row(1, "USER_EXPLICIT", "USER_INPUT", "@NOW@", &content)
            }
            _ => {
                let content = system_block("system", &text);
                row(1, "SYSTEM", "SYSTEM_MESSAGE", "@NOW@", &content)
            }
        };
        shim.agentapi_bin = lab.agentapi(&[(&transcript, lines(&[arrival]))], "");
        let (code, reply) = deliver(&shim, seat, session, &text).await;
        assert_eq!(code, 0);
        assert_eq!(reply["ok"], true);
        assert_eq!(reply["status"], "verified_started", "{seat}: {reply}");
        argv += &format!("send-message\n{options}{session}\n{text}\n");
        assert_eq!(lab.argv().unwrap(), argv);
    }

    // A batch from before the seat had a model is still found by its system message, one sent as
    // user (`pre_step:`) is not.
    let content = system_block("system", &pointer("AgentA-1-W1"));
    let rows = [
        row(20, "SYSTEM", "SYSTEM_MESSAGE", "2026-12-08T14:00:40Z", &content),
        row(21, "MODEL", "PLANNER_RESPONSE", "2026-12-08T14:00:50Z", "Ack"),
    ];
    fs::write(lab.transcript(W1), lines(&rows)).unwrap();
    let old = check(&shim, "AgentA-1-W1", W1, Some(BATCH), SINCE_MS, None).await;
    assert_eq!(old["started"], true);
    assert_eq!(old["external_progress_marker"], BATCH);
    let last = Some("pre_step:19");
    let sent = check(&shim, "AgentA-1-W1", W1, Some(BATCH), SINCE_MS, last).await;
    assert_eq!(sent["started"], false);
    assert_evidence(&sent, "no matching USER_INPUT USER_EXPLICIT DONE transcript witness");
    let probe = check(&shim, "AgentA-1-W1", W1, None, SINCE_MS, None).await;
    assert_eq!(probe["started"], false);
    assert_eq!(probe["external_progress_marker"], "model_step:21");
}

/// The sidecar reads its config unvalidated: a wrong seat is blocked, its neighbours are not.
#[test]
fn misconfigured_seats_are_blocked_one_by_one() {
    let lab = Lab::new();
    let socket = lab.socket();
    let good = "11111111-aaaa-4bbb-8ccc-222222222222";
    let bad_slug = "22222222-bbbb-4ccc-8ddd-333333333333";
    let relative = "33333333-cccc-4ddd-8eee-444444444444";
    let model = "model='gemini-4-neon-high'";
    let (config, seats) = lab.seats(&[
        ("AgentA-1-Good", good, model, &socket),
        ("AgentA-1-BadSlug", bad_slug, "model='bad/slug'", &socket),
        ("AgentA-1-NonUuid", "plain-session", model, &socket),
        ("AgentA-1-RelSock", relative, model, "bridges/AgentA-1.sock"),
    ]);
    assert!(config.validate().is_err());
    let upper = good.to_ascii_uppercase();
    let active = seats.active_model_for("AgentA-1-Good", good);
    assert_eq!(active, Some("gemini-4-neon-high"));
    let wrong_case = "case does not match configured session";
    assert_eq!(seats.active_model_for("AgentA-1-Good", &upper), None);
    for (mailbox, session, why) in [
        ("AgentA-1-Good", &*upper, wrong_case),
        ("AgentA-1-BadSlug", bad_slug, "invalid Antigravity model identifier"),
        ("AgentA-1-NonUuid", "plain-session", "canonical 36-character UUID"),
        ("AgentA-1-RelSock", relative, "must be an absolute path"),
    ] {
        let reason = seats.refusal_reason(mailbox, session).unwrap();
        assert!(reason.contains(why), "{mailbox}: {reason}");
    }
}
