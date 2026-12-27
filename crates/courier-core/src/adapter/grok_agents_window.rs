//! Parse a Grok Build Agents Window snapshot and decide sidebar selection.

use crate::fs_sec::validate_safe_session_id;
use crate::AdapterOutcomeKind;
use anyhow::{anyhow, bail, Result};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;

/// URL scheme registered by Grok Build (a Cursor fork). Change here if the fork renames it.
pub const DEEPLINK_SCHEME: &str = "cursor";
/// Host and path of the "open agent thread" deep link.
pub const DEEPLINK_AGENT_PATH: &str = "anysphere.cursor-deeplink/agent";
pub const OPEN_BIN: &str = "/usr/bin/open";
pub const PGREP_BIN: &str = "/usr/bin/pgrep";
pub const IOREG_BIN: &str = "/usr/sbin/ioreg";
/// Main executable of the running app; its presence decides whether a closed window may be
/// re-opened by deep link.
pub const APP_EXECUTABLE: &str = "/Applications/Grok Build.app/Contents/MacOS/Cursor";
pub const APP_NAME: &str = "Grok Build";
pub const IDLE_PLACEHOLDER: &str = "Send follow-up";
pub const RUNNING_PLACEHOLDER: &str = "Steer without interrupting";
pub const HEADING_PREFIX: &str = "Chat: ";
pub const PROMPT_LABEL: &str = "Prompt";
pub const SEND_LABEL: &str = "Send message";
pub const STOP_LABEL: &str = "Stop generation";
pub const TRANSCRIPT_MESSAGE_LABEL: &str = "Edit message";
pub const SIDEBAR_SPLITTER_LABEL: &str = "Resize sidebar";
pub const SIDEBAR_SHOW_LABEL: &str = "Show Sidebar";
pub const SIDEBAR_HIDE_LABEL: &str = "Hide Sidebar";
pub const CHAT_TAB_GROUP_LABEL: &str = "Chat";

// Match each AX element independently: a snapshot may contain both languages.
const HEADING_PREFIXES: &[&str] = &[HEADING_PREFIX, "聊天："];
const PROMPT_LABELS: &[&str] = &[PROMPT_LABEL, "提示詞"];
const SEND_LABELS: &[&str] = &[SEND_LABEL, "傳送訊息"];
const STOP_LABELS: &[&str] = &[STOP_LABEL, "停止產生"];
const TRANSCRIPT_MESSAGE_LABELS: &[&str] = &[TRANSCRIPT_MESSAGE_LABEL, "編輯訊息"];
const SIDEBAR_SPLITTER_LABELS: &[&str] = &[SIDEBAR_SPLITTER_LABEL, "調整側邊欄大小"];
const CHAT_TAB_GROUP_LABELS: &[&str] = &[CHAT_TAB_GROUP_LABEL, "聊天"];
// The driver filters by substring before we can check roles and exact names.
pub const WINDOW_QUERY: &str =
    "Chat:|Prompt|Send message|Stop generation|Edit message|聊天：|提示詞|傳送訊息|停止產生|編輯訊息";
pub const NAVIGATION_BASE_QUERY: &str =
    "Chat:|Prompt|Resize sidebar|Show Sidebar|Hide Sidebar|聊天：|提示詞|調整側邊欄大小|顯示側邊欄|隱藏側邊欄";
/// Deliver marker prefix for a witnessed window-path send: `gbw:<batch_id>:<witness epoch ms>`.
pub const WINDOW_MARKER_PREFIX: &str = "gbw";
/// With `query`, `max_elements` caps the matching rows; the walk is bounded by `READ_TIMEOUT_MS`.
pub const READ_MAX_ELEMENTS: u64 = 2_000;
pub const READ_TIMEOUT_MS: u64 = 6_000;
pub const DEFAULT_HID_IDLE_MIN_MS: u64 = 1_500;
pub const DEFAULT_HID_IDLE_WAIT_MS: u64 = 3_000;
const MAX_TITLE_CHARS: usize = 200;
const MAX_NEEDLE_CHARS: usize = 60;
const MAX_CUA_OUTPUT_BYTES: u64 = 4 * 1024 * 1024;
const MAX_PARENT_HOPS: usize = 32;
const SIDEBAR_RIGHT_SLACK_PX: f64 = 4.0;

fn home_dir() -> Result<PathBuf> {
    match std::env::var_os("HOME").map(PathBuf::from) {
        Some(h) if h.is_absolute() => Ok(h),
        _ => bail!("HOME is unset or not absolute; cannot locate cua-driver or the host lock"),
    }
}

/// Default `cua-driver` location: `$HOME/.local/bin/cua-driver`.
pub fn default_cua_driver_bin() -> Result<PathBuf> {
    Ok(home_dir()?.join(".local/bin/cua-driver"))
}

/// Host-wide lock file shared by the daemon and the `grok-send` CLI.
pub fn default_lock_path() -> Result<PathBuf> {
    Ok(home_dir()?.join(".local/state/agent-courier/locks/grok-agents-window.lock"))
}

pub fn deeplink_url(thread_id: &str) -> String {
    format!("{DEEPLINK_SCHEME}://{DEEPLINK_AGENT_PATH}?id={thread_id}")
}

/// Thread ids are UUIDs; anything else never reaches `open`.
pub fn validate_thread_id(thread_id: &str) -> Result<()> {
    validate_safe_session_id(thread_id)?;
    let ok = thread_id.len() == 36
        && thread_id.chars().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_hexdigit(),
        });
    if !ok {
        bail!("thread id is not a UUID: {thread_id}");
    }
    Ok(())
}

/// Seat titles come from config; the heading match is exact, so reject blanks and control chars.
pub fn validate_window_title(title: &str) -> Result<()> {
    if title.trim().is_empty()
        || title.trim() != title
        || title.chars().count() > MAX_TITLE_CHARS
        || title.chars().any(char::is_control)
    {
        bail!("agents_window_title must be 1..={MAX_TITLE_CHARS} chars, trimmed, no control characters");
    }
    Ok(())
}

/// Window-space pixel bounding box reported by `cua-driver` `get_window_state`.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
pub struct AxFrame {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Eq for AxFrame {}

/// One row of `get_window_state` with `tree_format: "elements"`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct AxElement {
    pub element_index: i64,
    #[serde(default)]
    pub role: String,
    pub subrole: Option<String>,
    #[serde(default)]
    pub label: String,
    pub description: Option<String>,
    pub title: Option<String>,
    pub value: Option<String>,
    pub placeholder: Option<String>,
    /// cua-driver reports `enabled` per element; absent means unknown (treated as enabled).
    pub enabled: Option<bool>,
    pub parent_index: Option<i64>,
    pub frame: Option<AxFrame>,
    #[serde(default)]
    pub actions: Vec<String>,
    pub in_web_content: Option<bool>,
}

impl AxElement {
    fn named(&self, names: &[&str]) -> bool {
        let description = self.description.as_deref();
        names.contains(&self.label.as_str()) || description.is_some_and(|d| names.contains(&d))
    }

    fn chat_title(&self) -> Option<&str> {
        let mut prefixes = HEADING_PREFIXES.iter();
        prefixes.find_map(|prefix| self.label.strip_prefix(prefix)).filter(|_| self.role == "AXHeading")
    }

    fn is_prompt(&self) -> bool {
        self.role == "AXTextArea" && self.named(PROMPT_LABELS)
    }

    fn matches_thread_title(&self, title: &str) -> bool {
        self.label == title || self.description.as_deref() == Some(title) || self.title.as_deref() == Some(title)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WindowSnapshot {
    pub snapshot_id: String,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub elements: Vec<AxElement>,
}

impl WindowSnapshot {
    pub fn token(&self, el: &AxElement) -> String {
        format!("{}:{}", self.snapshot_id, el.element_index)
    }
}

pub fn parse_snapshot(raw: &Value) -> Result<WindowSnapshot> {
    let snap: WindowSnapshot = serde_json::from_value(raw.clone())
        .map_err(|e| anyhow!("get_window_state output is not an elements snapshot: {e}"))?;
    if snap.snapshot_id.is_empty() {
        bail!("get_window_state returned an empty snapshot_id");
    }
    Ok(snap)
}

/// The Beta window: title `Grok Build ` followed by a version digit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BetaWindow {
    pub pid: i64,
    pub window_id: i64,
    pub title: String,
}

pub fn is_beta_window_title(title: &str) -> bool {
    title.strip_prefix("Grok Build ").and_then(|rest| rest.chars().next()).is_some_and(|c| c.is_ascii_digit())
}

fn app_windows(list_windows: &Value) -> impl Iterator<Item = &Value> {
    let windows = list_windows["windows"].as_array();
    windows.into_iter().flatten().filter(|w| w["app_name"] == APP_NAME)
}

pub fn pick_beta_window(list_windows: &Value) -> Option<BetaWindow> {
    app_windows(list_windows).find_map(|w| {
        Some(BetaWindow {
            title: w["title"].as_str().filter(|title| is_beta_window_title(title))?.to_string(),
            pid: w["pid"].as_i64()?,
            window_id: w["window_id"].as_i64()?,
        })
    })
}

/// Number of Grok Build windows in a `list_windows` result (Beta or not).
pub fn count_app_windows(list_windows: &Value) -> usize {
    app_windows(list_windows).count()
}

/// Require at least one chat heading and exact agreement across both languages.
pub fn heading_matches(snap: &WindowSnapshot, title: &str) -> bool {
    let mut titles = snap.elements.iter().filter_map(AxElement::chat_title);
    titles.next() == Some(title) && titles.all(|t| t == title)
}

fn current_heading(snap: &WindowSnapshot) -> String {
    let heading = snap.elements.iter().find(|e| e.chat_title().is_some());
    heading.map_or_else(|| "<none>".to_string(), |e| e.label.clone())
}

/// Query string for the initial open-window inspection (active heading + sidebar thread search).
pub fn navigation_query_for(title: &str) -> String {
    let pieces = title.split('|').map(str::trim);
    let needle = pieces.max_by_key(|piece| piece.chars().count()).unwrap_or("");
    if needle.is_empty() {
        NAVIGATION_BASE_QUERY.to_string()
    } else {
        format!("{NAVIGATION_BASE_QUERY}|{}", regex::escape(needle))
    }
}

/// Leftmost x boundary separating the sidebar from the chat/composer/tab area, derived dynamically
/// from live AX geometry (`Resize sidebar` splitter first, otherwise chat column anchors).
pub fn find_sidebar_right_boundary(snap: &WindowSnapshot) -> Option<f64> {
    let leftmost = |wanted: &dyn Fn(&AxElement) -> bool| {
        snap.elements
            .iter()
            .filter(|e| wanted(e))
            .filter_map(|e| e.frame.map(|f| f.x))
            .filter(|x| x.is_finite())
            .min_by(f64::total_cmp)
    };
    leftmost(&|e| e.role == "AXSplitter" && e.named(SIDEBAR_SPLITTER_LABELS)).or_else(|| {
        leftmost(&|e| {
            e.chat_title().is_some() || (e.role == "AXTabGroup" && e.named(CHAT_TAB_GROUP_LABELS)) || e.is_prompt()
        })
    })
}

fn is_sidebar_thread_candidate(
    by_index: &HashMap<i64, &AxElement>,
    el: &AxElement,
    title: &str,
    chat_left_x: Option<f64>,
    has_ax_list: bool,
) -> bool {
    let pressable = el.actions.is_empty() || el.actions.iter().any(|a| a == "AXPress");
    if el.role != "AXButton"
        || !el.matches_thread_title(title)
        || el.subrole.as_deref() == Some("AXTabButton")
        || el.in_web_content == Some(false)
        || el.enabled == Some(false)
        || !pressable
    {
        return false;
    }
    let parent = |el: &&AxElement| by_index.get(&el.parent_index?).copied();
    let mut under_ax_list = false;
    for ancestor in std::iter::successors(parent(&el), parent).take(MAX_PARENT_HOPS) {
        match ancestor.role.as_str() {
            "AXMenu" | "AXMenuBar" | "AXMenuBarItem" | "AXTabGroup" => return false,
            "AXList" => under_ax_list = true,
            _ => {}
        }
    }
    if has_ax_list && el.parent_index.is_some() && !under_ax_list {
        return false;
    }
    let Some(f) = el.frame else {
        return under_ax_list;
    };
    let sized = [f.x, f.w, f.h].iter().all(|v| v.is_finite()) && f.w > 0.0 && f.h > 0.0;
    sized
        && chat_left_x
            .map_or(under_ax_list, |boundary| f.x < boundary && f.x + f.w <= boundary + SIDEBAR_RIGHT_SLACK_PX)
}

/// Result of searching the open Beta Agents Window sidebar for a thread matching `<title>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidebarSelection {
    Unique { element_token: String },
    Ambiguous { count: usize },
    Absent,
}

/// Find the single clickable sidebar `AXButton` for `<title>`, strictly separated from tabs,
/// menu-bar extras, static child text nodes, and the chat/composer column.
pub fn assess_sidebar_selection(snap: &WindowSnapshot, title: &str) -> SidebarSelection {
    let by_index: HashMap<i64, &AxElement> = snap.elements.iter().map(|e| (e.element_index, e)).collect();
    let chat_left_x = find_sidebar_right_boundary(snap);
    let has_ax_list = snap.elements.iter().any(|e| e.role == "AXList");
    let matches: Vec<&AxElement> = snap
        .elements
        .iter()
        .filter(|el| is_sidebar_thread_candidate(&by_index, el, title, chat_left_x, has_ax_list))
        .collect();
    match matches.len() {
        0 => SidebarSelection::Absent,
        1 => SidebarSelection::Unique { element_token: snap.token(matches[0]) },
        count => SidebarSelection::Ambiguous { count },
    }
}

/// Parse `"HIDIdleTime" = <nanoseconds>` from `ioreg -c IOHIDSystem` output.
pub fn parse_hid_idle_ns(ioreg_stdout: &str) -> Option<u64> {
    ioreg_stdout
        .lines()
        .filter(|line| line.contains("HIDIdleTime"))
        .filter_map(|line| line.split_once('='))
        .filter_map(|(_, rhs)| rhs.trim().trim_matches('"').parse::<u64>().ok())
        .min()
}

pub fn should_defer_for_hid_idle(idle_ms: Option<u64>, min_idle_ms: u64) -> bool {
    min_idle_ms > 0 && idle_ms.is_some_and(|ms| ms < min_idle_ms)
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct ListedApp {
    pub pid: i64,
    pub name: String,
    pub launch_path: Option<String>,
    pub active: bool,
    pub running: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PriorFrontApp {
    pub pid: i64,
    pub name: String,
}

pub fn is_grok_build_app(app: &ListedApp, beta_pid: Option<i64>) -> bool {
    beta_pid.is_some_and(|p| p == app.pid)
        || app.name == APP_NAME
        || app.name == "Cursor"
        || app.launch_path.as_deref().is_some_and(|p| p.contains("Grok Build.app"))
}

/// Select the prior active regular app to restore after a fallback deep link; excludes Grok Build
/// / Cursor so we never re-activate Grok Build itself or restore onto an unknown background service.
pub fn pick_prior_frontmost_app(list_apps: &Value, beta_pid: Option<i64>) -> Option<PriorFrontApp> {
    let apps = list_apps["apps"].as_array().or_else(|| list_apps.as_array())?;
    apps.iter()
        .filter_map(|raw| ListedApp::deserialize(raw).ok())
        .find(|app| app.active && app.running && app.pid > 0 && !is_grok_build_app(app, beta_pid))
        .map(|app| PriorFrontApp { pid: app.pid, name: app.name })
}

/// The composer must be unique across both languages.
pub fn find_prompt(snap: &WindowSnapshot) -> Option<&AxElement> {
    let mut prompts = snap.elements.iter().filter(|e| e.is_prompt());
    let first = prompts.next()?;
    prompts.next().is_none().then_some(first)
}

fn stop_present(snap: &WindowSnapshot) -> bool {
    snap.elements.iter().any(|e| e.role == "AXButton" && e.named(STOP_LABELS))
}

/// AX may expose the composer's own localized placeholder as its value.
pub fn composer_is_empty(prompt: &AxElement) -> bool {
    matches!(prompt.value.as_deref(), None | Some("" | IDLE_PLACEHOLDER | "傳送後續訊息" | RUNNING_PLACEHOLDER))
        || prompt.placeholder == prompt.value
}

fn composer_shows_running(prompt: &AxElement) -> bool {
    prompt.placeholder.as_deref() == Some(RUNNING_PLACEHOLDER)
        || prompt.value.as_deref() == Some(RUNNING_PLACEHOLDER)
}

/// The composer holds exactly `text` (write-back normalisation).
pub fn composer_holds_text(prompt: &AxElement, text: &str) -> bool {
    !composer_is_empty(prompt)
        && normalize_written(prompt.value.as_deref().unwrap_or("")) == normalize_written(text)
}

/// Write-back comparison: CRLF/CR become LF and trailing whitespace is dropped.
pub fn normalize_written(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\r', "\n").trim_end().to_string()
}

/// Transcript comparison: every whitespace run collapses to one space, ends trimmed.
pub fn normalize_transcript(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Transcript nodes whose text equals `text`: the user message renders as `AXStaticText`
/// right after a send, and as an `Edit message` text area in some states.
pub fn transcript_matches(snap: &WindowSnapshot, text: &str) -> usize {
    let want = normalize_transcript(text);
    snap.elements
        .iter()
        .filter(|e| (e.role == "AXTextArea" && e.named(TRANSCRIPT_MESSAGE_LABELS)) || e.role == "AXStaticText")
        .filter(|e| {
            let value = e.value.as_deref().filter(|v| !v.is_empty());
            let shown = value.unwrap_or(&e.label);
            normalize_transcript(shown) == want
        })
        .count()
}

/// `get_window_state` query for one run: the fixed labels plus a needle from the message, so the
/// transcript's static text for this message is returned. `query` is a case-insensitive
/// substring filter with `|` as the separator, so the needle is the longest whitespace-free run
/// of the text that contains no `|`, cut to 60 characters.
pub fn window_query_for(text: &str) -> String {
    let needle: String = text
        .split(|c: char| c.is_whitespace() || c == '|')
        .max_by_key(|piece| piece.chars().count())
        .unwrap_or("")
        .chars()
        .take(MAX_NEEDLE_CHARS)
        .collect();
    if needle.is_empty() {
        WINDOW_QUERY.to_string()
    } else {
        format!("{WINDOW_QUERY}|{needle}")
    }
}

mod assess;
pub use assess::*;

mod send;
mod session;
pub use send::AgentsWindowPath;

#[cfg(test)]
mod tests;
