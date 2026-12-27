//! Decide from a window snapshot whether a send may proceed, and whether it landed.
use super::*;
use AdapterOutcomeKind::{ProvenNotSent, SessionBusy, SessionNotLoaded, SessionWaitingOnUser};

/// A refusal decided before anything was sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub kind: AdapterOutcomeKind,
    pub evidence: String,
}

pub(super) fn refuse(kind: AdapterOutcomeKind, evidence: impl Into<String>) -> Refusal {
    Refusal { kind, evidence: evidence.into() }
}

/// Result of the pre-write checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreWrite {
    pub prompt_index: i64,
    pub prompt_token: String,
    /// The composer already holds exactly this text (an earlier interrupted run of ours).
    pub own_leftover: bool,
    /// Transcript nodes that already equal the text.
    pub already_present: usize,
}

/// Checks on the snapshot read after the heading matched and before anything is written.
pub fn assess_before_write(snap: &WindowSnapshot, title: &str, text: &str) -> Result<PreWrite, Refusal> {
    if snap.truncated {
        let evidence = "accessibility snapshot truncated; refusing to act on a partial tree";
        return Err(refuse(ProvenNotSent, evidence));
    }
    if !heading_matches(snap, title) {
        let shown = current_heading(snap);
        let evidence = format!("Beta window shows '{shown}', expected chat title '{title}'");
        return Err(refuse(SessionNotLoaded, evidence));
    }
    if stop_present(snap) {
        let evidence = "seat is running a turn (Stop generation present); nothing written";
        return Err(refuse(SessionBusy, evidence));
    }
    let Some(prompt) = find_prompt(snap) else {
        let evidence = "composer (single AXTextArea 'Prompt') not found; nothing written";
        return Err(refuse(ProvenNotSent, evidence));
    };
    if composer_shows_running(prompt) {
        let evidence = "composer shows the running placeholder; nothing written";
        return Err(refuse(SessionBusy, evidence));
    }
    let own_leftover = composer_holds_text(prompt, text);
    if !own_leftover && !composer_is_empty(prompt) {
        let evidence = "composer holds someone's draft; nothing written";
        return Err(refuse(SessionWaitingOnUser, evidence));
    }
    Ok(PreWrite {
        prompt_index: prompt.element_index,
        prompt_token: snap.token(prompt),
        own_leftover,
        already_present: transcript_matches(snap, text),
    })
}

/// Decision after `set_value` (or an own leftover) on a fresh read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AfterWrite {
    /// Text verified; click this token (the composer's own send button).
    Click { send_token: String },
    /// The chat is still ours and the composer holds our write, which must not be sent:
    /// restore it with this token.
    Restore { prompt_token: String, kind: AdapterOutcomeKind, evidence: String },
    /// This snapshot cannot be acted on (truncated, chat switched, composer gone); the caller
    /// re-reads and clears the composer only if it still holds exactly our text in our chat.
    Abort(Refusal),
}

pub fn assess_after_write(snap: &WindowSnapshot, title: &str, text: &str) -> AfterWrite {
    let abort = |kind, evidence: &str| AfterWrite::Abort(refuse(kind, evidence));
    if snap.truncated {
        return abort(ProvenNotSent, "snapshot after write truncated; nothing sent");
    }
    if !heading_matches(snap, title) {
        let shown = current_heading(snap);
        let evidence = format!("chat switched to '{shown}' after the write; nothing sent");
        return abort(ProvenNotSent, &evidence);
    }
    let Some(prompt) = find_prompt(snap) else {
        let evidence = "composer missing after the write; nothing sent";
        return abort(ProvenNotSent, evidence);
    };
    let got = normalize_written(prompt.value.as_deref().unwrap_or(""));
    let want = normalize_written(text);
    if !composer_is_empty(prompt) && !want.starts_with(&got) {
        let evidence = "composer holds more than our text after the write; nothing sent";
        return abort(SessionWaitingOnUser, evidence);
    }
    let (kind, evidence) = if stop_present(snap) || composer_shows_running(prompt) {
        let evidence = "seat started a turn during the write; restoring composer, nothing sent";
        (SessionBusy, evidence.to_string())
    } else if got != want {
        let evidence = format!(
            "composer write-back mismatch ({} chars read, {} expected); restoring composer",
            got.chars().count(),
            want.chars().count()
        );
        (ProvenNotSent, evidence)
    } else if let Some(send) = find_composer_send(snap, prompt.element_index) {
        return AfterWrite::Click { send_token: snap.token(send) };
    } else {
        let evidence = "no enabled composer Send message button after the composer; restoring composer";
        (ProvenNotSent, evidence.to_string())
    };
    AfterWrite::Restore { prompt_token: snap.token(prompt), kind, evidence }
}

/// The composer's send button: the enabled `Send message` button with the smallest index greater
/// than the composer's. Transcript buttons (lower indexes), disabled buttons and
/// `Stop generation` are never chosen.
pub fn find_composer_send(snap: &WindowSnapshot, prompt_index: i64) -> Option<&AxElement> {
    snap.elements
        .iter()
        .filter(|e| e.role == "AXButton" && e.named(SEND_LABELS) && !e.named(STOP_LABELS))
        .filter(|e| e.element_index > prompt_index)
        .min_by_key(|e| e.element_index)
        .filter(|e| e.enabled != Some(false))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WitnessState {
    Witnessed { running: bool },
    Pending(String),
}

/// After the click: the chat is unchanged, the composer is back to a placeholder, and the
/// transcript shows the text. With no earlier copy (`baseline_matches == 0`) one transcript node
/// suffices; for an intentional resend the count must grow, or stay level while the seat runs
/// (older copies may scroll out of the rendered transcript).
pub fn assess_witness(snap: &WindowSnapshot, title: &str, text: &str, baseline_matches: usize) -> WitnessState {
    let pending = |why: &str| WitnessState::Pending(why.to_string());
    if snap.truncated {
        return pending("read truncated");
    }
    if !heading_matches(snap, title) {
        return WitnessState::Pending(format!("heading is '{}'", current_heading(snap)));
    }
    let Some(prompt) = find_prompt(snap) else {
        return pending("composer not visible");
    };
    if !composer_is_empty(prompt) {
        return pending("composer still holds text");
    }
    let running = stop_present(snap) || composer_shows_running(prompt);
    let shown = transcript_matches(snap, text);
    let grown = shown > baseline_matches;
    if grown || (baseline_matches > 0 && shown == baseline_matches && running) {
        return WitnessState::Witnessed { running };
    }
    pending("transcript does not show the text yet")
}

#[derive(Debug, Clone)]
pub struct WindowTiming {
    pub lock_wait_ms: u64,
    pub heading_wait_ms: u64,
    pub window_wait_ms: u64,
    pub witness_wait_ms: u64,
    pub hid_idle_min_ms: u64,
    pub hid_idle_wait_ms: u64,
    pub poll_ms: u64,
    pub call_timeout_ms: u64,
}

impl Default for WindowTiming {
    fn default() -> Self {
        Self {
            lock_wait_ms: 20_000,
            heading_wait_ms: 8_000,
            window_wait_ms: 8_000,
            witness_wait_ms: 20_000,
            hid_idle_min_ms: DEFAULT_HID_IDLE_MIN_MS,
            hid_idle_wait_ms: DEFAULT_HID_IDLE_WAIT_MS,
            poll_ms: 400,
            call_timeout_ms: 15_000,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SendOptions {
    /// Run every check up to, but excluding, the first write (the lock file is still created,
    /// and a different open thread may still be switched via background AX sidebar click or the
    /// guarded deep link if absent/closed).
    pub dry_run: bool,
    /// Send even when the transcript already shows this exact text (manual `grok-send` only).
    pub allow_duplicate: bool,
}

/// Result of one window-path run. `kind == None` only for a passing dry run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowOutcome {
    pub kind: Option<AdapterOutcomeKind>,
    pub evidence: String,
    /// Set for `VerifiedStarted`: `gbw:<batch_id>:<epoch ms>`.
    pub marker: Option<String>,
    /// `VerifiedStarted` because the transcript already showed the text; nothing was sent now.
    pub already_delivered: bool,
}

pub fn encode_window_marker(batch_id: &str, witnessed_ms: i64) -> String {
    format!("{WINDOW_MARKER_PREFIX}:{batch_id}:{witnessed_ms}")
}

/// Batch id of a window marker (`gbw:<batch_id>:<ms>`; batch ids may contain colons).
pub fn decode_window_marker_batch(raw: &str) -> Option<&str> {
    let rest = raw.strip_prefix(WINDOW_MARKER_PREFIX)?.strip_prefix(':')?;
    let (batch, ms) = rest.rsplit_once(':')?;
    ms.parse::<i64>().ok()?;
    (!batch.is_empty()).then_some(batch)
}
