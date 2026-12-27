use super::*;
use courier_core::adapter::grok_agents_window::{AgentsWindowPath, SendOptions};

/// `cua-driver` on the file `phase`: writing a text, writing nothing and a click move it to
/// `written`, `cleared` and `clicked`. The window then shows `state.<phase>.json`, or the
/// `initial` one. The list of windows changes once `open` was called. Every call is logged.
const CUA: &str = r#"#!/bin/sh
D=$(dirname "$0")
IN=$(cat)
CALL=$2
case "$2" in
  list_windows)
    if [ -f "$D/opened" ] && [ -f "$D/windows.opened.json" ]; then cat "$D/windows.opened.json"
    elif [ -f "$D/windows.json" ]; then cat "$D/windows.json"
    else echo '{"windows":[]}'; fi ;;
  get_window_state)
    P=$(cat "$D/phase" 2>/dev/null || echo initial)
    if [ -f "$D/state.$P.json" ]; then cat "$D/state.$P.json"; else cat "$D/state.initial.json"; fi ;;
  set_value)
    case "$IN" in
      *'"value":""'*) CALL=set_value=empty; echo cleared > "$D/phase" ;;
      *) echo written > "$D/phase" ;;
    esac
    echo '{}' ;;
  click) echo clicked > "$D/phase"; echo '{}' ;;
  list_apps) echo '{"apps":[]}' ;;
  bring_to_front|end_session) echo '{}' ;;
  *) exit 1 ;;
esac
echo "$CALL" >> "$D/cua.log"
"#;
const OPEN: &str = "#!/bin/sh\nD=$(dirname \"$0\")\necho \"$*\" >> \"$D/open.log\"\n: > \"$D/opened\"\n";
const PGREP: &str = "#!/bin/sh\nexit \"$(cat \"$(dirname \"$0\")/pgrep.code\" 2>/dev/null || echo 1)\"\n";
/// One hour without a key or a mouse, so nobody counts as typing.
const IOREG: &str = "#!/bin/sh\necho '    | | |   \"HIDIdleTime\" = 3600000000000'\n";

const TITLE: &str = "Node B GrokBuild Ultra 被控端1";
const TEXT: &str =
    "[courier-recipient role=WorkerB-2-W1] Inbox batch 0123456789abcdef | /srv/example/inbox/TASK-1.md";

impl Desk {
    fn window(&self) -> AgentsWindowPath {
        let cua = self.script("cua", CUA);
        let mut path = AgentsWindowPath::new(TITLE.into(), Some(cua), Vec::new())
            .unwrap()
            .with_ioreg_bin(self.script("ioreg", IOREG));
        path.open_bin = self.script("open", OPEN);
        path.pgrep_bin = self.script("pgrep", PGREP);
        path.lock_path = self.path("locks/w.lock");
        path.timing.lock_wait_ms = 200;
        path.timing.heading_wait_ms = 300;
        path.timing.window_wait_ms = 300;
        path.timing.witness_wait_ms = 300;
        path.timing.hid_idle_wait_ms = 200;
        path.timing.poll_ms = 10;
        path
    }

    fn with_window(&self) -> GrokDesktopAdapter {
        self.adapter("cli").with_agents_window(Some(self.window()))
    }

    /// The window in this phase: a chat with a text in the composer and, if `copy`, our message.
    fn shows(&self, phase: &str, title: &str, (composer, copy): (&str, bool)) {
        let mut rows = vec![json!({"element_index":44, "role":"AXHeading", "label":format!("Chat: {title}")})];
        if copy {
            rows.push(json!({"element_index":90, "role":"AXStaticText", "label":TEXT}));
        }
        rows.push(json!({"element_index":131, "role":"AXTextArea", "label":"Prompt",
            "value":composer, "placeholder":"Send follow-up"}));
        rows.push(json!({"element_index":140, "role":"AXButton", "label":"Send message", "enabled":true}));
        let state = json!({"snapshot_id":format!("s-{phase}"), "truncated":false, "elements":rows});
        self.set(&format!("state.{phase}.json"), &state);
    }

    /// How often the composer was written and emptied, and the button clicked.
    fn touched(&self) -> [usize; 3] {
        let log = self.log("cua.log");
        ["set_value", "set_value=empty", "click"].map(|call| log.lines().filter(|line| *line == call).count())
    }
}

fn windows(second: &str) -> Value {
    let window = |id, title| json!({"app_name":"Grok Build", "title":title, "pid":7, "window_id":id});
    json!({"windows":[window(1, "Grok Build Agents"), window(2, second)]})
}

const BETA: &str = "Grok Build 3.33.34";

fn options(dry_run: bool, allow_duplicate: bool) -> SendOptions {
    SendOptions { dry_run, allow_duplicate }
}

#[tokio::test]
async fn window_fallback_on_absent_failing_or_unlisted_bridge() {
    let unavailable = "desktop bridge unavailable";
    let failure = json!({"status":"error", "message":"bridge down"});
    for (reply, cause, witness) in [
        (None, unavailable, "no Beta Agents Window"),
        (Some((1, failure)), unavailable, "Agents Window path"),
        (Some((0, thread(OTHER, "completed", 5))), "not listed by desktop ls", "Agents Window path"),
    ] {
        let live = reply.is_some();
        let d = Desk::new(live);
        if let Some((code, body)) = reply {
            d.answers("ls", code, body);
        }
        let outcome = d.with_window().deliver(&letter("batch-1")).await.unwrap();
        assert_eq!(outcome.kind, SessionNotLoaded, "{}", outcome.evidence);
        assert!(outcome.evidence.contains(cause) && outcome.evidence.contains(witness), "{}", outcome.evidence);
        assert_eq!(d.log("cli.log"), if live { "ls\n" } else { "" });
        assert!(d.log("cua.log").contains("list_windows"));
        if !live {
            assert_eq!(d.log("cua.log"), "list_windows\nend_session\n");
        }
    }
}

#[tokio::test]
async fn listed_thread_still_uses_bridge_even_with_window_configured() {
    let d = Desk::new(true);
    d.answers("ls", 0, thread(SESSION, "completed", 5));
    d.answers("send", 0, json!({"status":"submitted", "threadId":"t"}));
    let outcome = d.with_window().deliver(&letter("batch-1")).await.unwrap();
    assert_eq!(outcome.kind, TransportAccepted, "{}", outcome.evidence);
    assert_eq!(d.log("cli.log"), "ls\nsend\n");
    assert!(d.log("cua.log").is_empty());
}

#[tokio::test]
async fn field_absent_keeps_bridge_only_outcomes() {
    for (live, expected, start) in
        [(false, ProvenNotSent, "desktop bridge unavailable before send"), (true, SessionNotLoaded, "thread ")]
    {
        let d = Desk::new(live);
        d.answers("ls", 0, thread(OTHER, "completed", 5));
        let outcome = d.adapter("cli").deliver(&letter("batch-1")).await.unwrap();
        assert_eq!(outcome.kind, expected);
        assert!(outcome.evidence.starts_with(start), "{}", outcome.evidence);
        assert!(d.log("cua.log").is_empty());
    }
}

#[tokio::test]
async fn window_marker_is_accepted_by_check_started_for_its_batch_only() {
    let d = Desk::new(false);
    let marker = "gbw:batch-1:1796700000000";
    let own = check(&d.with_window(), "batch-1", marker).await;
    assert!(own.started);
    assert_eq!(own.external_progress_marker.as_deref(), Some(marker));
    assert!(!check(&d.with_window(), "batch-2", marker).await.started);
    assert!(d.log("cli.log").is_empty() && d.log("cua.log").is_empty());
}

/// The window already shows our chat, so no link is opened.
#[tokio::test]
async fn dry_run_never_writes_or_clicks() {
    let d = Desk::new(false);
    d.set("windows.json", &windows(BETA));
    d.shows("initial", TITLE, ("", false));
    let result = d.window().send(SESSION, "b1", TEXT, options(true, false)).await;
    assert_eq!(result.kind, None, "{}", result.evidence);
    assert!(result.evidence.contains("dry run passed"), "{}", result.evidence);
    assert_eq!(d.touched(), [0, 0, 0]);
    assert!(d.log("open.log").is_empty());
}

/// What the window shows before, after the text was written and after the click decides. A
/// click without a witness is never taken for a letter that was not sent.
#[tokio::test]
async fn send_is_started_only_by_a_witness_and_leaves_foreign_drafts_alone() {
    let (empty, own, message) = (("", false), (TEXT, false), ("", true));
    let cut = ("[courier-recipient role=WorkerB-2-W1] Inbox", false);
    let draft = ("half-typed note from a person", false);
    for (initial, written, clicked, again, expected, notes, touched) in [
        (empty, own, message, false, VerifiedStarted, ["", ""], [1, 0, 1]),
        (
            empty,
            cut,
            empty,
            false,
            ProvenNotSent,
            ["write-back mismatch", "composer restored to empty"],
            [1, 1, 0],
        ),
        (own, own, message, false, VerifiedStarted, ["own leftover", ""], [0, 0, 1]),
        (draft, own, message, false, SessionWaitingOnUser, ["", ""], [0, 0, 0]),
        (empty, own, own, false, DeliveryUncertain, ["composer still holds exactly our text", ""], [1, 0, 1]),
        (message, own, message, false, VerifiedStarted, ["already delivered", ""], [0, 0, 0]),
        (message, (TEXT, true), message, true, DeliveryUncertain, ["", ""], [1, 0, 1]),
    ] {
        let d = Desk::new(false);
        d.set("windows.json", &windows(BETA));
        for (phase, state) in [("initial", initial), ("written", written), ("clicked", clicked)] {
            d.shows(phase, TITLE, state);
        }
        let result = d.window().send(SESSION, "b1", TEXT, options(false, again)).await;
        let evidence = &result.evidence;
        assert_eq!(result.kind, Some(expected), "{evidence}");
        assert!(notes.iter().all(|note| evidence.contains(note)), "{evidence}");
        assert_eq!(result.already_delivered, notes[0] == "already delivered");
        assert_eq!(d.touched(), touched, "{evidence}");
        assert!(d.log("open.log").is_empty());
        if initial == empty && clicked == message {
            assert!(result.marker.unwrap().starts_with("gbw:b1:"));
        }
    }
}

#[tokio::test]
async fn only_a_running_app_can_reopen_a_closed_window() {
    for (code, expected, note, opened) in
        [(0, None, "reopened by deep link", 1), (1, Some(SessionNotLoaded), "not running", 0)]
    {
        let d = Desk::new(false);
        d.set("windows.opened.json", &windows(BETA));
        d.set("pgrep.code", &json!(code));
        d.shows("initial", TITLE, ("", false));
        let result = d.window().send(SESSION, "b1", TEXT, options(true, false)).await;
        assert_eq!(result.kind, expected, "{}", result.evidence);
        assert!(result.evidence.contains(note), "{}", result.evidence);
        assert_eq!(d.log("open.log").lines().count(), opened);
    }
}

#[tokio::test]
async fn wrong_heading_after_link_is_not_loaded_and_nothing_written() {
    let d = Desk::new(false);
    d.set("windows.json", &windows(BETA));
    d.shows("initial", "some other seat", ("", false));
    let result = d.window().send(SESSION, "b1", TEXT, options(false, false)).await;
    assert_eq!(result.kind, Some(SessionNotLoaded), "{}", result.evidence);
    assert_eq!(d.touched(), [0, 0, 0]);
}

#[tokio::test]
async fn default_mode_windows_never_open_link() {
    let d = Desk::new(false);
    d.set("windows.json", &windows("[Extension Development Host] Grok Build"));
    d.set("windows.opened.json", &windows(BETA));
    d.set("pgrep.code", &json!(0));
    d.shows("initial", TITLE, ("", false));
    let result = d.window().send(SESSION, "b1", TEXT, options(false, false)).await;
    assert_eq!(result.kind, Some(SessionNotLoaded), "{}", result.evidence);
    for note in ["2 non-Beta Grok Build window(s)", "deep link not opened"] {
        assert!(result.evidence.contains(note), "{}", result.evidence);
    }
    assert!(d.log("open.log").is_empty());
    assert_eq!(d.log("cua.log"), "list_windows\nend_session\n");
}
