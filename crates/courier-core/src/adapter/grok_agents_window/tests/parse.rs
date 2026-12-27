use super::*;

fn window(app: &str, title: &str, pid: i64, id: i64) -> Value {
    json!({"app_name": app, "title": title, "pid": pid, "window_id": id})
}

#[test]
fn windows_are_counted_and_the_beta_is_picked_by_its_version_title() {
    let dev_host = "[Extension Development Host] Grok Build";
    let mut rows = vec![
        window("Grok Build", "Grok Build Agents", 1, 2),
        window("Grok Build", dev_host, 1, 3),
        window("Finder", "x", 9, 4),
    ];
    let without_beta = json!({ "windows": rows });
    assert_eq!(count_app_windows(&without_beta), 2);
    assert_eq!(pick_beta_window(&without_beta), None);
    rows.push(window("Grok Build", "Grok Build 3.33.34", 87482, 498));
    let beta = BetaWindow { pid: 87482, window_id: 498, title: "Grok Build 3.33.34".into() };
    assert_eq!(pick_beta_window(&json!({ "windows": rows })), Some(beta));
    let none = json!({"windows": []});
    assert_eq!(pick_beta_window(&none), None);
    assert_eq!(count_app_windows(&none), 0);
    assert_eq!(count_app_windows(&json!({"status": "refused"})), 0);
    assert!(!is_beta_window_title("Grok Build Agents"));
    assert!(!is_beta_window_title("Grok Build "));
}

#[test]
fn ids_titles_urls_and_markers() {
    let id = "abcdefab-0123-4def-8abc-000000000004";
    assert!(validate_thread_id(id).is_ok());
    assert!(validate_thread_id("ba87f0eb").is_err());
    assert!(validate_thread_id("ba87f0eb-57ab-4f9d-bfc7-60eb276c3d0&").is_err());
    assert!(validate_window_title(TITLE).is_ok());
    assert!(validate_window_title(" x").is_err());
    assert!(validate_window_title("a\nb").is_err());
    let url = format!("cursor://anysphere.cursor-deeplink/agent?id={id}");
    assert_eq!(deeplink_url(id), url);
    let marker = encode_window_marker("b:1:x", 1_700_000_000_000);
    assert_eq!(decode_window_marker_batch(&marker), Some("b:1:x"));
    assert_eq!(decode_window_marker_batch("gbd:s:1:b"), None);
    assert_eq!(decode_window_marker_batch("gbw::5"), None);
}

#[test]
fn queries_carry_one_needle_and_no_foreign_separator() {
    let notice = "[agent-courier|mbx] Inbox batch abc: /srv/example/inbox/TASK-1.md (manifest)";
    let query = window_query_for(notice);
    assert_eq!(query, format!("{WINDOW_QUERY}|/srv/example/inbox/TASK-1.md"));
    assert_eq!(window_query_for("  |  "), WINDOW_QUERY);
    let long = window_query_for(&"字".repeat(100));
    assert_eq!(long, format!("{WINDOW_QUERY}|{}", "字".repeat(60)));

    let query = navigation_query_for("Seat A | Mirror");
    let needle = query.strip_prefix(NAVIGATION_BASE_QUERY).unwrap();
    assert!(!needle.trim_start_matches('|').contains('|'), "{query}");
    let query = navigation_query_for("Task (v2) [test]+");
    let escaped = r"Task \(v2\) \[test\]\+";
    assert_eq!(query, format!("{NAVIGATION_BASE_QUERY}|{escaped}"));
}

#[test]
fn hid_idle_and_frontmost_app_match_live_macos_shapes() {
    let sample = "\n| | |   \"HIDIdleTime\" = 34614267416\n    ";
    assert_eq!(parse_hid_idle_ns(sample), Some(34_614_267_416));
    assert_eq!(parse_hid_idle_ns("no hid here"), None);
    for (idle, defer) in [(Some(200), true), (Some(1_500), false), (None, false)] {
        assert_eq!(should_defer_for_hid_idle(idle, 1_500), defer, "{idle:?}");
    }
    for (grok_in_front, prior) in [(true, None), (false, Some("Antigravity"))] {
        let apps = json!({"apps": [
            {"active": grok_in_front, "running": true, "pid": 5567, "name": "Cursor",
             "launch_path": "/Applications/Grok Build.app"},
            {"active": !grok_in_front, "running": true, "pid": 8835, "name": "Antigravity",
             "launch_path": "/Applications/Antigravity.app"}
        ]});
        let prior = prior.map(|name| PriorFrontApp { pid: 8835, name: name.into() });
        assert_eq!(pick_prior_frontmost_app(&apps, Some(5567)), prior);
    }
}

#[test]
fn sidebar_choice_ignores_menu_tab_text_and_chat_column() {
    let mut tab = placed(48, 47, "AXRadioButton", TITLE, [306.0, 44.0, 232.0, 32.0]);
    tab["subrole"] = json!("AXTabButton");
    tab["actions"] = json!(["AXPress"]);
    let mut button = placed(99, 1, "AXButton", TITLE, [350.0, 400.0, 200.0, 30.0]);
    button["actions"] = json!(["AXPress"]);
    let group = placed(47, 1, "AXTabGroup", "Chat", [306.0, 44.0, 234.0, 32.0]);
    let rows = with(sidebar(&[&[TITLE]]), [heading(OTHER_TITLE), group, tab, button]);
    let unique = SidebarSelection::Unique { element_token: "s01:21".into() };
    assert_eq!(assess_sidebar_selection(&snap(with(rows, tray_menu())), TITLE), unique);
}

#[test]
fn zh_sidebar_boundary_accepts_each_anchor() {
    for (role, name) in [
        ("AXSplitter", "調整側邊欄大小"),
        ("AXHeading", "聊天：標題"),
        ("AXTabGroup", "聊天"),
        ("AXTextArea", "提示詞"),
    ] {
        let row = placed(1, 0, role, name, [310.0, 38.0, 4.0, 100.0]);
        assert_eq!(find_sidebar_right_boundary(&snap(vec![row])), Some(310.0));
    }
}
