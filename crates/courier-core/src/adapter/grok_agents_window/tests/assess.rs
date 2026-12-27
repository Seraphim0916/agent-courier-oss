use super::*;
use AdapterOutcomeKind::*;

const ZH_TITLE: &str = "Node A GrokBuild Ultra 被控端1";

/// Copied from a live window in Chinese (zh-TW); the composer is the last element, 388.
fn zh_idle() -> Vec<Value> {
    vec![
        button(226, "隱藏側邊欄"),
        el(282, "AXSplitter", "調整側邊欄大小", None),
        el(283, "AXHeading", &format!("聊天：{ZH_TITLE}"), None),
        el(298, "AXStaticText", "", Some("已傳送訊息：12月23日 上午1:25")),
        el(388, "AXTextArea", "提示詞", None),
    ]
}

fn zh_composer(value: &str) -> Vec<Value> {
    let mut rows = zh_idle();
    rows[4]["value"] = json!(value);
    rows
}

/// The composer shows a placeholder this program does not know, next to a stop button.
fn zh_running() -> Vec<Value> {
    let mut rows = zh_composer("執行中可追加指示");
    rows[4]["placeholder"] = rows[4]["value"].clone();
    with(rows, [button(390, "停止產生")])
}

fn stop() -> Value {
    button(140, "Stop generation")
}

#[test]
fn before_write_refusals() {
    let composer = |value, hint| snap(vec![heading(TITLE), prompt(131, value, hint)]);
    let old_title = format!("{TITLE} (old)");
    assert!(!heading_matches(&snap(idle(&old_title, "x")), TITLE));
    let other_chat = idle(&TITLE.replace('1', "2"), "x");
    let no_heading = vec![prompt(131, FOLLOW_UP, FOLLOW_UP)];
    let draft = composer("half-typed note", FOLLOW_UP);
    let zh_busy = with(zh_idle(), [button(390, "停止產生")]);
    let mut cases = vec![
        (TITLE, snap(other_chat), SessionNotLoaded),
        (TITLE, snap(no_heading), SessionNotLoaded),
        (TITLE, snap(with(idle(TITLE, "x"), [stop()])), SessionBusy),
        (TITLE, composer(STEER, STEER), SessionBusy),
        (TITLE, draft, SessionWaitingOnUser),
        (TITLE, cut_short(idle(TITLE, "x")), ProvenNotSent),
        (TITLE, snap(vec![heading(TITLE)]), ProvenNotSent),
        (ZH_TITLE, snap(zh_running()), SessionBusy),
        (ZH_TITLE, snap(zh_busy), SessionBusy),
    ];
    // A draft that reads like a placeholder is still a draft.
    for draft in ["尚未寫完", "傳送時不中斷代理", "傳送但不中斷代理"] {
        let label = el(131, "AXTextArea", "提示詞", Some(draft));
        cases.push((TITLE, composer(draft, "傳送後續訊息"), SessionWaitingOnUser));
        cases.push((TITLE, snap(vec![heading(TITLE), label]), SessionWaitingOnUser));
        assert!(composer_is_empty(find_prompt(&composer(draft, draft)).unwrap()));
    }
    for (title, snapshot, expected) in cases {
        let err = assess_before_write(&snapshot, title, TEXT).unwrap_err();
        assert_eq!(err.kind, expected, "{snapshot:?}");
    }
    // The first heading counts, also when a later one has the wanted title.
    let two_headings = snap(with(zh_idle(), [heading(OTHER_TITLE)]));
    let err = assess_before_write(&two_headings, OTHER_TITLE, TEXT).unwrap_err();
    assert_eq!(err.kind, SessionNotLoaded);
    assert!(err.evidence.contains(ZH_TITLE));
    let two_prompts = snap(with(zh_idle(), [prompt(400, "", FOLLOW_UP)]));
    assert!(find_prompt(&two_prompts).is_none());
}

#[test]
fn before_write_accepts_an_empty_composer_or_our_own_leftover() {
    assert_eq!(current_heading(&snap(zh_idle())), format!("聊天：{ZH_TITLE}"));
    let empty = vec![heading(TITLE), prompt(131, "", FOLLOW_UP)];
    let own = vec![heading(TITLE), prompt(131, &format!("{TEXT}\r\n"), FOLLOW_UP)];
    for (title, rows, index, already_present, own_leftover) in [
        (ZH_TITLE, zh_idle(), 388, 0, false),
        (TITLE, empty, 131, 0, false),
        (TITLE, own, 131, 0, true),
        (TITLE, idle(TITLE, TEXT), 131, 1, false),
        (TITLE, idle(TITLE, "earlier"), 131, 0, false),
    ] {
        let pre = assess_before_write(&snap(rows), title, TEXT).unwrap();
        assert_eq!(pre.prompt_index, index);
        assert_eq!(pre.prompt_token, format!("s01:{index}"));
        assert_eq!(pre.already_present, already_present);
        assert_eq!(pre.own_leftover, own_leftover);
    }
}

#[test]
fn after_write_restores_on_mismatch_busy_or_missing_send() {
    let without_send = chat(TITLE, "earlier", prompt(131, TEXT, FOLLOW_UP));
    let mut disabled = button(135, "Send message");
    disabled["enabled"] = json!(false);
    let running = vec![heading(TITLE), prompt(131, TEXT, STEER), button(135, "Send message")];
    for (rows, expected) in [
        (written(&TEXT[..5]), ProvenNotSent),
        (running, SessionBusy),
        (without_send.clone(), ProvenNotSent),
        (with(without_send, [disabled]), ProvenNotSent),
    ] {
        match assess_after_write(&snap(rows), TITLE, TEXT) {
            AfterWrite::Restore { prompt_token, kind, .. } => {
                assert_eq!(prompt_token, "s01:131");
                assert_eq!(kind, expected);
            }
            other => panic!("{other:?}"),
        }
    }
    let mut switched = written(TEXT);
    switched[0] = heading("other");
    let result = assess_after_write(&snap(switched), TITLE, TEXT);
    assert!(matches!(result, AfterWrite::Abort(_)), "{result:?}");
}

#[test]
fn after_write_clicks_the_nearest_send_button_after_the_composer() {
    let zh = [
        button(380, "傳送訊息"),
        el(389, "AXStaticText", "傳送訊息", None),
        button(390, "已傳送訊息：昨天"),
        button(391, "傳送訊息"),
    ];
    for (title, rows, send) in [
        (TITLE, written(TEXT), "s01:135"),
        (TITLE, written(&format!("{TEXT}\r\n ")), "s01:135"),
        (ZH_TITLE, with(zh_composer(TEXT), zh), "s01:391"),
    ] {
        let click = AfterWrite::Click { send_token: send.into() };
        assert_eq!(assess_after_write(&snap(rows), title, TEXT), click);
    }
    let rows = vec![heading(TITLE), prompt(131, TEXT, FOLLOW_UP), stop()];
    assert!(find_composer_send(&snap(rows), 131).is_none());
}

#[test]
fn witness_needs_a_cleared_composer_and_new_transcript_text() {
    let steer = || prompt(131, STEER, STEER);
    let message = el(117, "AXStaticText", &TEXT[..20], Some(TEXT));
    let zh_message = || el(360, "AXTextArea", "編輯訊息", Some(TEXT));
    let zh_sent = with(zh_composer("傳送後續訊息"), [zh_message()]);
    let sent = snap(zh_sent.clone());
    assert!(composer_is_empty(find_prompt(&sent).unwrap()));
    assert_eq!(transcript_matches(&sent, TEXT), 1);
    assert_eq!(transcript_matches(&snap(idle(TITLE, "earlier")), TEXT), 0);
    let working = with(chat(TITLE, TEXT, steer()), [stop()]);
    let as_message = vec![heading(TITLE), message, steer(), stop()];
    let still_typed = chat(TITLE, "earlier", prompt(131, TEXT, FOLLOW_UP));
    // `copies`: how often the text stood in the chat before; `None`: not witnessed.
    for (title, rows, copies, running) in [
        (TITLE, working, 0, Some(true)),
        (TITLE, idle(TITLE, &TEXT.replace(' ', "  ")), 0, Some(false)),
        (TITLE, as_message, 0, Some(true)),
        (TITLE, with(idle(TITLE, TEXT), [stop()]), 1, Some(true)),
        (TITLE, idle(TITLE, TEXT), 1, None),
        (TITLE, still_typed, 0, None),
        (TITLE, idle(TITLE, "earlier"), 0, None),
        (TITLE, idle("other", TEXT), 0, None),
        (ZH_TITLE, with(zh_running(), [zh_message()]), 0, Some(true)),
        (ZH_TITLE, zh_sent, 0, Some(false)),
    ] {
        let state = assess_witness(&snap(rows), title, TEXT, copies);
        match running {
            Some(running) => assert_eq!(state, WitnessState::Witnessed { running }),
            None => assert!(matches!(state, WitnessState::Pending(_)), "{state:?}"),
        }
    }
    let state = assess_witness(&cut_short(idle(TITLE, TEXT)), TITLE, TEXT, 0);
    assert_eq!(state, WitnessState::Pending("read truncated".into()));
}
