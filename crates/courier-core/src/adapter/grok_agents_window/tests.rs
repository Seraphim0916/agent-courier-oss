use super::*;
use serde_json::json;

mod assess;
mod parse;
mod send;

const TITLE: &str = "Node B GrokBuild Ultra 被控端1";
const OTHER_TITLE: &str = "Node B GrokBuild Ultra 主控端";
const TEXT: &str = "[courier-recipient role=WorkerB-2-W1] Inbox batch abc: TASK-1.md";
const FOLLOW_UP: &str = "Send follow-up";
const STEER: &str = "Steer without interrupting";

fn el(i: i64, role: &str, label: &str, value: Option<&str>) -> Value {
    json!({"element_index": i, "role": role, "label": label, "value": value})
}

fn button(i: i64, label: &str) -> Value {
    el(i, "AXButton", label, None)
}

fn heading(title: &str) -> Value {
    el(45, "AXHeading", &format!("Chat: {title}"), Some("1"))
}

fn prompt(i: i64, value: &str, placeholder: &str) -> Value {
    let mut row = el(i, "AXTextArea", "Prompt", Some(value));
    row["description"] = json!("Prompt");
    row["placeholder"] = json!(placeholder);
    row
}

/// An element of the page: `frame` is x, y, width and height.
fn placed(i: i64, parent: i64, role: &str, label: &str, frame: [f64; 4]) -> Value {
    let [x, y, w, h] = frame;
    json!({
        "element_index": i, "role": role, "label": label, "description": label,
        "parent_index": parent, "in_web_content": true,
        "frame": {"x": x, "y": y, "w": w, "h": h}
    })
}

/// A sidebar with one list of chat rows per item; row 0 of list 0 is element 21.
fn sidebar(lists: &[&[&str]]) -> Vec<Value> {
    let mut rows = vec![el(1, "AXWebArea", "Grok Build", None)];
    for (n, titles) in (0..).zip(lists) {
        let list = 20 + 10 * n;
        let mut top = 100.0 + 100.0 * n as f64;
        rows.push(placed(list, 1, "AXList", "dual-host-ops", [16.0, top, 274.0, 90.0]));
        for (row, title) in (list + 1..).step_by(2).zip(*titles) {
            let mut chat = placed(row, list, "AXButton", title, [16.0, top, 268.0, 30.0]);
            chat["actions"] = json!(["AXPress", "AXShowMenu", "AXScrollToVisible"]);
            chat["enabled"] = json!(true);
            let mut text = placed(row + 1, row, "AXStaticText", title, [48.0, top + 8.0, 194.0, 15.0]);
            text["value"] = json!(title);
            text["actions"] = json!(["AXShowMenu", "AXScrollToVisible"]);
            rows.extend([chat, text]);
            top += 32.0;
        }
    }
    rows.push(placed(44, 1, "AXSplitter", "Resize sidebar", [294.0, 38.0, 4.0, 1319.0]));
    rows
}

/// The tray menu outside the page; it names the chat too.
fn tray_menu() -> Vec<Value> {
    vec![
        json!({"element_index": 346, "role": "AXMenuBarItem", "subrole": "AXMenuExtra",
               "frame": {"x": 1417.0, "y": 3.0, "w": 34.0, "h": 24.0}}),
        json!({"element_index": 347, "role": "AXMenu", "label": "Grok Build", "parent_index": 346}),
        json!({"element_index": 350, "role": "AXMenuItem", "label": TITLE,
               "parent_index": 347, "actions": ["AXCancel", "AXPress", "AXPick"]}),
    ]
}

/// A chat with one user message (its own send button is element 116) and this composer.
fn chat(title: &str, message: &str, composer: Value) -> Vec<Value> {
    vec![
        heading(title),
        el(109, "AXTextArea", "Edit message", Some(message)),
        button(116, "Send message"),
        composer,
    ]
}

fn idle(title: &str, message: &str) -> Vec<Value> {
    chat(title, message, prompt(131, FOLLOW_UP, FOLLOW_UP))
}

/// `value` stands in the composer, whose send button is element 135.
fn written(value: &str) -> Vec<Value> {
    let rows = chat(TITLE, "earlier", prompt(131, value, FOLLOW_UP));
    with(rows, [button(135, "Send message"), button(150, "Send message")])
}

fn with(mut rows: Vec<Value>, more: impl IntoIterator<Item = Value>) -> Vec<Value> {
    rows.extend(more);
    rows
}

fn snap(rows: Vec<Value>) -> WindowSnapshot {
    parse_snapshot(&json!({"snapshot_id": "s01", "truncated": false, "elements": rows})).unwrap()
}

fn cut_short(rows: Vec<Value>) -> WindowSnapshot {
    let mut snapshot = snap(rows);
    snapshot.truncated = true;
    snapshot
}
