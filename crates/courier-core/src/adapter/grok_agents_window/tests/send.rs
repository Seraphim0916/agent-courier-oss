use super::super::send::{acquire_lock, WindowOps};
use super::*;
use async_trait::async_trait;
use std::collections::VecDeque;
use std::sync::Mutex;
use AdapterOutcomeKind::*;

const THREAD_ID: &str = "abcdefab-0123-4def-8abc-000000000004";
const TERMINAL: (i64, &str) = (9001, "Terminal");

/// What the window will show, and what was done to it.
#[derive(Default)]
struct State {
    /// Whether the window is there, one answer per look.
    windows: VecDeque<bool>,
    snapshots: VecDeque<Vec<Value>>,
    /// Milliseconds since the last input; `idle_ms` when used up.
    hid_idles: VecDeque<u64>,
    idle_ms: u64,
    app_running: bool,
    /// The application in front, `None` for Grok Build itself.
    front: Option<(i64, &'static str)>,
    clicks: Vec<String>,
    deeplinks: Vec<String>,
    values: Vec<String>,
    captures: usize,
    restores: Vec<PriorFrontApp>,
}

struct Window(Mutex<State>);

#[async_trait]
impl WindowOps for Window {
    async fn find_window(&self, _: &str) -> Result<(Option<BetaWindow>, usize)> {
        let there = self.0.lock().unwrap().windows.pop_front() == Some(true);
        let window = there.then(|| BetaWindow { pid: 5567, window_id: 123, title: "Grok Build 3.33.38".into() });
        Ok((window, there.into()))
    }

    async fn read_state(&self, _: &str, _: &BetaWindow, _: &str) -> Result<WindowSnapshot> {
        let next = self.0.lock().unwrap().snapshots.pop_front();
        next.map(snap).ok_or_else(|| anyhow!("no more scripted snapshots"))
    }

    async fn set_value(&self, _: &str, _: &BetaWindow, _: &str, value: &str) -> Result<Value> {
        self.0.lock().unwrap().values.push(value.into());
        Ok(json!({"status": "ok"}))
    }

    async fn click(&self, _: &str, _: &BetaWindow, token: &str) -> Result<Value> {
        self.0.lock().unwrap().clicks.push(token.into());
        Ok(json!({"status": "ok"}))
    }

    async fn app_running(&self) -> Result<bool> {
        Ok(self.0.lock().unwrap().app_running)
    }

    async fn open_deeplink(&self, thread_id: &str) -> Result<()> {
        self.0.lock().unwrap().deeplinks.push(thread_id.into());
        Ok(())
    }

    async fn hid_idle_ms(&self) -> Result<Option<u64>> {
        let mut state = self.0.lock().unwrap();
        let next = state.hid_idles.pop_front();
        Ok(Some(next.unwrap_or(state.idle_ms)))
    }

    async fn capture_frontmost_app(&self, _: &str, _: Option<i64>) -> Option<PriorFrontApp> {
        let mut state = self.0.lock().unwrap();
        state.captures += 1;
        state.front.map(front_app)
    }

    async fn restore_frontmost_app(&self, _: &str, app: &PriorFrontApp) -> Result<()> {
        self.0.lock().unwrap().restores.push(app.clone());
        Ok(())
    }
}

fn front_app((pid, name): (i64, &str)) -> PriorFrontApp {
    PriorFrontApp { pid, name: name.into() }
}

/// An open window and nobody at the keyboard. `first` is shown before a send that works.
fn window(first: Option<Vec<Value>>) -> State {
    let earlier = || idle(TITLE, "earlier");
    let send = [earlier(), earlier(), written(TEXT), idle(TITLE, TEXT)];
    State {
        windows: [true].into(),
        idle_ms: 5_000,
        snapshots: first.into_iter().chain(send).collect(),
        ..Default::default()
    }
}

async fn send(state: State) -> (WindowOutcome, State) {
    let tmp = tempfile::TempDir::new().unwrap();
    let cua = Some(PathBuf::from("/bin/true"));
    let mut path = AgentsWindowPath::new(TITLE.into(), cua, vec![]).unwrap();
    path.lock_path = tmp.path().join("locks/gaw.lock");
    path.timing = WindowTiming {
        lock_wait_ms: 200,
        heading_wait_ms: 200,
        window_wait_ms: 200,
        witness_wait_ms: 200,
        hid_idle_min_ms: 1_500,
        hid_idle_wait_ms: 40,
        poll_ms: 5,
        call_timeout_ms: 500,
    };
    let window = Window(Mutex::new(state));
    let options = SendOptions::default();
    let outcome = path.send_in_session(&window, "s", THREAD_ID, "b1", TEXT, options).await;
    (outcome, window.0.into_inner().unwrap())
}

#[tokio::test]
async fn sends_through_the_open_chat_the_sidebar_or_a_guarded_deep_link() {
    let shown = |mut rows: Vec<Value>| {
        rows.extend([heading(OTHER_TITLE), prompt(131, FOLLOW_UP, FOLLOW_UP)]);
        window(Some(with(rows, tray_menu())))
    };
    let closed = State {
        windows: [false, true].into(),
        app_running: true,
        hid_idles: [2_500].into(),
        front: Some((8835, "Antigravity")),
        ..window(None)
    };
    let not_listed = State {
        hid_idles: [3_000].into(),
        front: Some(TERMINAL),
        ..window(Some(with(sidebar(&[&[OTHER_TITLE]]), [heading(OTHER_TITLE)])))
    };
    let typing_elsewhere = State { idle_ms: 100, front: Some(TERMINAL), ..window(None) };
    let in_sidebar = shown(sidebar(&[&[TITLE]]));
    for (case, state, clicks, linked) in [
        ("chat is open", window(None), "s01:135", false),
        ("sidebar has it", in_sidebar, "s01:21 s01:135", false),
        ("window is closed", closed, "s01:135", true),
        ("sidebar lacks it", not_listed, "s01:135", true),
        ("typing in another app", typing_elsewhere, "s01:135", false),
    ] {
        let front = state.front.map(front_app);
        let (outcome, state) = send(state).await;
        assert_eq!(outcome.kind, Some(VerifiedStarted), "{case}: {outcome:?}");
        assert_eq!(state.clicks.join(" "), clicks, "{case}");
        if linked {
            assert_eq!(state.deeplinks, [THREAD_ID], "{case}");
            assert_eq!(state.captures, 3, "deep link, before the write, before the click");
            assert_eq!(state.restores, [front.unwrap()], "{case}");
        } else {
            assert!(state.deeplinks.is_empty(), "{case}");
            assert!(state.restores.is_empty(), "{case}");
        }
    }
}

#[tokio::test]
async fn refuses_an_ambiguous_chat_and_a_window_somebody_types_in() {
    let twice = || sidebar(&[&[TITLE], &[TITLE]]);
    let elsewhere = with(twice(), [heading(OTHER_TITLE)]);
    let both = format!("{TEXT} and my own words");
    let earlier = || idle(TITLE, "earlier");
    let closed = State {
        windows: [false].into(),
        app_running: true,
        hid_idles: [120, 200].into(),
        idle_ms: 250,
        ..Default::default()
    };
    let typing = State { idle_ms: 100, ..window(None) };
    let typing_after_write = State {
        hid_idles: [5_000, 0].into(),
        snapshots: [earlier(), earlier(), written(TEXT), written(TEXT), earlier()].into(),
        ..window(None)
    };
    let own_words =
        State { snapshots: [earlier(), earlier(), written(&both), written(&both)].into(), ..window(None) };
    let ambiguous = "ambiguous sidebar thread match";
    let elsewhere = window(Some(elsewhere));
    let beside_the_chat = window(Some(with(twice(), earlier())));
    // `values`: what was put into the composer; our own text is taken back, theirs is not.
    for (state, kind, evidence, values) in [
        (elsewhere, ProvenNotSent, ambiguous, vec![]),
        (beside_the_chat, ProvenNotSent, ambiguous, vec![]),
        (closed, SessionBusy, "HID idle", vec![]),
        (typing, SessionBusy, "", vec![]),
        (typing_after_write, SessionBusy, "", vec![TEXT, ""]),
        (own_words, SessionWaitingOnUser, "", vec![TEXT]),
    ] {
        let (outcome, state) = send(state).await;
        assert_eq!(outcome.kind, Some(kind), "{outcome:?}");
        assert!(outcome.evidence.contains(evidence), "{outcome:?}");
        assert_eq!(state.values, values, "{outcome:?}");
        assert!(state.clicks.is_empty(), "{outcome:?}");
        assert!(state.deeplinks.is_empty() && state.restores.is_empty());
    }
}

#[tokio::test]
async fn lock_is_exclusive_with_bounded_wait() {
    let tmp = tempfile::TempDir::new().unwrap();
    let path = tmp.path().join("locks/w.lock");
    let first = acquire_lock(&path, 100, 10).await.unwrap();
    assert!(first.is_some());
    assert!(acquire_lock(&path, 100, 10).await.unwrap().is_none());
    drop(first);
    assert!(acquire_lock(&path, 100, 10).await.unwrap().is_some());
}
