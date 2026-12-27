//! One Agents Window send: lock, navigate, write, click, and witness.
use super::assess::refuse;
use super::send::{acquire_lock, WindowOps};
use super::*;
use crate::AdapterOutcomeKind as K;
use chrono::Utc;
use serde_json::json;
use std::time::{Duration, Instant};

impl AgentsWindowPath {
    pub async fn send(&self, thread_id: &str, batch_id: &str, text: &str, opts: SendOptions) -> WindowOutcome {
        let (pid, now) = (std::process::id(), Utc::now().timestamp_millis());
        let sess = format!("agent-courier-gaw-{pid}-{now}");
        let out = self.send_in_session(self, &sess, thread_id, batch_id, text, opts).await;
        let _ = self.cua_call(&sess, "end_session", &json!({})).await;
        out
    }

    pub(super) async fn send_in_session(
        &self,
        ops: &dyn WindowOps,
        sess: &str,
        thread_id: &str,
        batch_id: &str,
        text: &str,
        opts: SendOptions,
    ) -> WindowOutcome {
        self.try_send(ops, sess, thread_id, batch_id, text, opts).await.unwrap_or_else(|refusal| WindowOutcome {
            kind: Some(refusal.kind),
            evidence: refusal.evidence,
            marker: None,
            already_delivered: false,
        })
    }

    async fn try_send(
        &self,
        ops: &dyn WindowOps,
        sess: &str,
        thread_id: &str,
        batch_id: &str,
        text: &str,
        opts: SendOptions,
    ) -> Result<WindowOutcome, Refusal> {
        let query = window_query_for(text);
        validate_thread_id(thread_id)
            .and_then(|()| validate_window_title(&self.title))
            .map_err(|e| refuse(K::ProvenNotSent, e.to_string()))?;
        if text.trim().is_empty() {
            return Err(refuse(K::ProvenNotSent, "message text is empty"));
        }
        let wait_ms = self.timing.lock_wait_ms;
        let _lock = acquire_lock(&self.lock_path, wait_ms, self.timing.poll_ms)
            .await
            .map_err(|e| refuse(K::ProvenNotSent, format!("lock error: {e}")))?
            .ok_or_else(|| {
                let lock = self.lock_path.display();
                let evidence = format!("another Agents Window delivery holds {lock} after {wait_ms}ms");
                refuse(K::SessionBusy, evidence)
            })?;
        let (w, nav_note) = self.open_chat(ops, sess, thread_id, &query).await?;
        let noted = |r: Refusal| refuse(r.kind, format!("{nav_note}{}", r.evidence));
        self.wait_while_typed_in(ops, sess, &w).await.map_err(noted)?;
        let snap = ops
            .read_state(sess, &w, &query)
            .await
            .map_err(|e| refuse(K::ProvenNotSent, format!("pre-write read failed: {e}")))?;
        let mut written = Instant::now();
        let pre = assess_before_write(&snap, &self.title, text).map_err(noted)?;
        let copies = pre.already_present;
        if opts.dry_run {
            let already_delivered = copies > 0 && !opts.allow_duplicate;
            let evidence = if already_delivered {
                format!(
                    "{nav_note}dry run: the transcript already shows this text ({copies} node(s)); a real run would report it as already delivered; nothing written"
                )
            } else {
                let composer = if pre.own_leftover {
                    "holds this exact text (own leftover; a real run sends it)"
                } else {
                    "empty"
                };
                format!(
                    "{nav_note}dry run passed: window '{}' shows '{}', seat idle, composer {composer}; nothing written",
                    w.title,
                    current_heading(&snap)
                )
            };
            return Ok(WindowOutcome { kind: None, evidence, marker: None, already_delivered });
        }
        let delivered = |evidence, already_delivered| WindowOutcome {
            kind: Some(K::VerifiedStarted),
            evidence,
            marker: Some(encode_window_marker(batch_id, Utc::now().timestamp_millis())),
            already_delivered,
        };
        if copies > 0 && !opts.allow_duplicate {
            let leftover_note = if pre.own_leftover {
                format!("; {}", self.restore(ops, sess, &w, &pre.prompt_token).await)
            } else {
                String::new()
            };
            let evidence = format!(
                "{nav_note}already delivered: '{}' transcript shows this exact text ({copies} node(s)); pointer texts are unique per batch, so nothing was sent now{leftover_note}",
                current_heading(&snap)
            );
            return Ok(delivered(evidence, true));
        }
        let mut note = nav_note.clone();
        let after = if pre.own_leftover {
            // Our own text from an interrupted run: treat it as just written.
            note.push_str("composer already held this exact text (own leftover), sent without rewriting; ");
            snap
        } else {
            let wrote = ops.set_value(sess, &w, &pre.prompt_token, text).await;
            written = Instant::now();
            let after = match wrote {
                Ok(_) => {
                    ops.read_state(sess, &w, &query).await.map_err(|e| format!("post-write read failed: {e}"))
                }
                Err(e) => Err(format!("set_value failed: {e}")),
            };
            match after {
                Ok(after) => after,
                Err(why) => {
                    let cleared = self.clear_own_text(ops, sess, &w, text, &query).await;
                    let evidence = format!("{note}{why}; {cleared}");
                    return Err(refuse(K::ProvenNotSent, evidence));
                }
            }
        };
        let send_token = match assess_after_write(&after, &self.title, text) {
            AfterWrite::Click { send_token } => send_token,
            AfterWrite::Restore { prompt_token, kind, evidence } => {
                let restored = self.restore(ops, sess, &w, &prompt_token).await;
                return Err(refuse(kind, format!("{note}{evidence}; {restored}")));
            }
            AfterWrite::Abort(r) => {
                let cleared = self.clear_own_text(ops, sess, &w, text, &query).await;
                let evidence = format!("{note}{}; {cleared}", r.evidence);
                return Err(refuse(r.kind, evidence));
            }
        };
        // Input since the write: it may be meant for this composer and must not go out with ours.
        if self.may_be_typed_in(ops, sess, &w).await {
            if let Ok(Some(idle_ms)) = ops.hid_idle_ms().await {
                if u128::from(idle_ms) <= written.elapsed().as_millis() {
                    let cleared = self.clear_own_text(ops, sess, &w, text, &query).await;
                    let evidence = format!("{note}user input since the write; nothing sent; {cleared}");
                    return Err(refuse(K::SessionBusy, evidence));
                }
            }
        }
        // From here on nothing maps to ProvenNotSent: the click may have reached the app.
        let click_note = match ops.click(sess, &w, &send_token).await {
            Ok(_) => "click issued".to_string(),
            Err(e) => format!("click call error ({e})"),
        };
        let wait_ms = self.timing.witness_wait_ms;
        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        loop {
            self.pause().await;
            let last = match ops.read_state(sess, &w, &query).await {
                Ok(s) => match assess_witness(&s, &self.title, text, copies) {
                    WitnessState::Witnessed { running } => {
                        let evidence = format!(
                            "{note}Agents Window send witnessed in '{}': composer cleared and transcript shows the message (running indicator seen: {running}); {click_note}",
                            current_heading(&s)
                        );
                        return Ok(delivered(evidence, false));
                    }
                    WitnessState::Pending(why) => why,
                },
                Err(e) => format!("read error: {e}"),
            };
            if Instant::now() >= deadline {
                let composer = self.final_look(ops, sess, &w, text, &query).await;
                let evidence = format!(
                    "{note}send not witnessed within {wait_ms}ms ({click_note}; last: {last}; {composer}); not retried"
                );
                return Err(refuse(K::DeliveryUncertain, evidence));
            }
        }
    }

    async fn pause(&self) {
        tokio::time::sleep(Duration::from_millis(self.timing.poll_ms.max(1))).await;
    }

    /// Select our chat: inspect the open Beta window first (Option 1), or do a guarded deep-link
    /// reopen if it is closed to tray while the app runs (Option 2). Gives a note for the evidence.
    async fn open_chat(
        &self,
        ops: &dyn WindowOps,
        sess: &str,
        thread_id: &str,
        query: &str,
    ) -> Result<(BetaWindow, String), Refusal> {
        let (window, others) = ops
            .find_window(sess)
            .await
            .map_err(|e| refuse(K::ProvenNotSent, format!("list_windows failed: {e}")))?;
        let Some(w) = window else {
            if others > 0 {
                // Default Agents Window type: the deep link opens a new empty Extension
                // Development Host window instead of selecting the thread, so never open it.
                let evidence = format!(
                    "no Beta Agents Window; host shows {others} non-Beta Grok Build window(s) (Default Agents Window type); deep link not opened"
                );
                return Err(refuse(K::SessionNotLoaded, evidence));
            }
            let (w, note) = self.reopen_window(ops, sess, thread_id).await?;
            let note = self.await_heading(ops, sess, &w, query, note, None).await?;
            return Ok((w, note));
        };
        let nav_query = navigation_query_for(&self.title);
        let snap = ops.read_state(sess, &w, &nav_query).await.map_err(|e| {
            let evidence = format!("initial window inspection failed: {e}; deep link not opened");
            refuse(K::SessionNotLoaded, evidence)
        })?;
        if snap.truncated {
            let evidence = "accessibility snapshot truncated while inspecting open Beta window; refusing to act on a partial tree";
            return Err(refuse(K::ProvenNotSent, evidence));
        }
        let selection = assess_sidebar_selection(&snap, &self.title);
        if let SidebarSelection::Ambiguous { count } = selection {
            return Err(self.title_exists_twice(count));
        }
        if heading_matches(&snap, &self.title) {
            let note = "already on target chat (no sidebar click or deep link); ";
            return Ok((w, note.to_string()));
        }
        let (note, prior) = if let SidebarSelection::Unique { element_token } = selection {
            self.wait_while_typed_in(ops, sess, &w).await?;
            let clicked = ops.click(sess, &w, &element_token).await;
            clicked.map_err(|e| {
                let evidence = format!("background sidebar click ({element_token}) failed: {e}");
                refuse(K::ProvenNotSent, evidence)
            })?;
            let note = format!("selected thread via background AX sidebar click ({element_token}); ");
            (note, None)
        } else {
            let prior = self.guarded_deeplink(ops, sess, thread_id, Some(w.pid));
            let note = "thread absent from visible sidebar; switched via guarded deep link; ";
            (note.to_string(), prior.await?)
        };
        let note = self.await_heading(ops, sess, &w, query, note, prior).await?;
        Ok((w, note))
    }

    /// Open the thread by deep link once nobody types. Gives the app that was in front.
    async fn guarded_deeplink(
        &self,
        ops: &dyn WindowOps,
        sess: &str,
        thread_id: &str,
        beta_pid: Option<i64>,
    ) -> Result<Option<PriorFrontApp>, Refusal> {
        self.wait_for_hid_idle(ops).await?;
        let prior = ops.capture_frontmost_app(sess, beta_pid).await;
        ops.open_deeplink(thread_id)
            .await
            .map_err(|e| refuse(K::SessionNotLoaded, format!("deep link failed: {e}")))?;
        Ok(prior)
    }

    async fn reopen_window(
        &self,
        ops: &dyn WindowOps,
        sess: &str,
        thread_id: &str,
    ) -> Result<(BetaWindow, String), Refusal> {
        let not_loaded = |evidence: String| refuse(K::SessionNotLoaded, evidence);
        let running = ops.app_running().await.map_err(|e| {
            not_loaded(format!("no Beta Agents Window and app check failed ({e}); deep link not opened"))
        })?;
        if !running {
            let evidence = "no Beta Agents Window and Grok Build is not running; deep link not opened (it would launch the app outside its launcher)";
            return Err(not_loaded(evidence.to_string()));
        }
        let prior = self.guarded_deeplink(ops, sess, thread_id, None).await?;
        let wait_ms = self.timing.window_wait_ms;
        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        let window = loop {
            self.pause().await;
            let found = ops.find_window(sess).await.ok().and_then(|(w, _)| w);
            if found.is_some() || Instant::now() >= deadline {
                break found;
            }
        };
        let restored = self.maybe_restore_frontmost(ops, sess, prior.as_ref());
        let note = format!("window was closed; reopened by deep link (guarded); {}", restored.await);
        match window {
            Some(w) => Ok((w, note)),
            None => Err(not_loaded(format!(
                "{note}Beta Agents Window did not reopen within {wait_ms}ms after the deep link; nothing written"
            ))),
        }
    }

    /// Wait until the window shows our chat, then give the front back to `prior`.
    async fn await_heading(
        &self,
        ops: &dyn WindowOps,
        sess: &str,
        w: &BetaWindow,
        query: &str,
        note: String,
        prior: Option<PriorFrontApp>,
    ) -> Result<String, Refusal> {
        let deadline = Instant::now() + Duration::from_millis(self.timing.heading_wait_ms);
        let wrong = loop {
            let last = match ops.read_state(sess, w, query).await {
                Ok(s) if heading_matches(&s, &self.title) => break None,
                Ok(s) => current_heading(&s),
                Err(e) => format!("<read error: {e}>"),
            };
            if Instant::now() >= deadline {
                break Some(last);
            }
            self.pause().await;
        };
        let restored = self.maybe_restore_frontmost(ops, sess, prior.as_ref());
        let note = format!("{note}{}", restored.await);
        let Some(last) = wrong else {
            return Ok(note);
        };
        let evidence = format!("{note}chat title never became '{}' (last: {last}); nothing written", self.title);
        Err(refuse(K::SessionNotLoaded, evidence))
    }

    /// What the composer shows after a send that was not witnessed.
    async fn final_look(
        &self,
        ops: &dyn WindowOps,
        sess: &str,
        w: &BetaWindow,
        text: &str,
        query: &str,
    ) -> String {
        let snap = match ops.read_state(sess, w, query).await {
            Ok(snap) => snap,
            Err(e) => return format!("final read failed: {e}"),
        };
        if snap.truncated {
            return "final read truncated".to_string();
        }
        if !heading_matches(&snap, &self.title) {
            return format!("final read shows '{}'", current_heading(&snap));
        }
        match find_prompt(&snap) {
            Some(p) if composer_holds_text(p, text) => {
                "composer still holds exactly our text (click likely not taken)"
            }
            Some(p) if composer_is_empty(p) => "composer empty (message may have been submitted)",
            Some(_) => "composer holds other text",
            None => "composer not visible",
        }
        .to_string()
    }
}

pub(super) fn compact_detail(s: &str) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    flat.chars().take(400).collect()
}
