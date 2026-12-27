//! Codex desktop app-server dialogue.
//!
//! The state machine is messages in, messages out. The socket runner is separate
//! so tests can drive the dialogue without a connection.

use crate::model::text;
use serde_json::{json, Value};
use std::time::Duration;

/// What a conversation title `<label>｜<job>｜<model>[<suffix>]` is made of, except the model.
#[derive(Debug, Clone)]
pub struct TitleContext {
    pub project_label: String,
    pub job: String,
    pub settings: courier_core::WorkerSettingsConfig,
}

impl TitleContext {
    pub fn title(&self, model: &str) -> Result<String, String> {
        self.settings.format_conversation_title(&self.project_label, &self.job, model)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexOpened {
    pub session_id: String,
    pub model: String,
    pub title: String,
}

#[derive(Debug, Clone)]
pub struct OpenJob {
    pub cwd: String,
    /// Computed before when `--model` was supplied; empty when the title needs the model that
    /// `thread/start` reports.
    pub title: String,
    pub model: Option<String>,
    pub title_context: TitleContext,
    pub writable_root: String,
}

#[derive(Debug, Clone)]
pub struct IntroJob {
    pub thread_id: String,
    pub text: String,
    pub effort: Option<String>,
    pub writable_root: String,
}

/// One Codex conversation step. `start` emits the first frame; `on_message`
/// consumes one server frame and returns the frames to send next.
#[derive(Debug)]
pub struct CodexDialog {
    /// The request that follows the handshake.
    request: (&'static str, Value),
    opening: Option<OpenJob>,
    next_id: i64,
    pending: Option<(i64, &'static str)>,
    session_id: Option<String>,
    reported_model: Option<String>,
    resolved_title: Option<String>,
    running: Option<bool>,
    done: bool,
    step: &'static str,
}

impl CodexDialog {
    pub fn open_and_name(job: OpenJob) -> Self {
        let mut params = json!({
            "cwd": job.cwd, "sandbox": "workspace-write", "approvalPolicy": "never",
            "config": {"sandbox_workspace_write": {"writable_roots": [job.writable_root]}}
        });
        if let Some(model) = &job.model {
            params["model"] = json!(model);
        }
        Self { opening: Some(job), ..Self::new("thread", "thread/start", params) }
    }

    pub fn set_name(thread_id: impl Into<String>, title: impl Into<String>) -> Self {
        let params = json!({"threadId": thread_id.into(), "name": title.into()});
        Self::new("title", "thread/name/set", params)
    }

    pub fn introduce(job: IntroJob) -> Self {
        let mut params = json!({
            "threadId": job.thread_id, "input": [{"type": "text", "text": job.text}],
            "sandboxPolicy": {
                "type": "workspaceWrite", "networkAccess": false, "writableRoots": [job.writable_root]
            }
        });
        if let Some(effort) = job.effort {
            params["effort"] = json!(effort);
        }
        Self::new("introduce", "turn/start", params)
    }

    pub fn archive(thread_id: impl Into<String>) -> Self {
        let params = json!({"threadId": thread_id.into()});
        Self::new("archive", "thread/archive", params)
    }

    pub fn read_thread(thread_id: impl Into<String>) -> Self {
        let params = json!({"threadId": thread_id.into(), "includeTurns": false});
        Self::new("turn", "thread/read", params)
    }

    fn new(step: &'static str, method: &'static str, params: Value) -> Self {
        Self {
            session_id: params["threadId"].as_str().map(String::from),
            request: (method, params),
            opening: None,
            next_id: 1,
            pending: None,
            reported_model: None,
            resolved_title: None,
            running: None,
            done: false,
            step,
        }
    }

    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    pub fn reported_model(&self) -> Option<&str> {
        self.reported_model.as_deref()
    }

    pub fn resolved_title(&self) -> Option<&str> {
        self.resolved_title.as_deref()
    }

    pub fn is_done(&self) -> bool {
        self.done
    }

    pub fn is_running(&self) -> Option<bool> {
        self.running
    }

    pub fn step(&self) -> &'static str {
        self.step
    }

    fn failed(&self, what: impl std::fmt::Display) -> String {
        format!("step {} failed: {what}", self.step)
    }

    pub fn start(&mut self) -> Vec<String> {
        let client = json!({"name": "agent-courier", "title": "agent-courier", "version": "0.1.0"});
        vec![self.request("initialize", json!({ "clientInfo": client }))]
    }

    fn request(&mut self, method: &'static str, params: Value) -> String {
        let id = self.next_id;
        self.next_id += 1;
        self.pending = Some((id, method));
        json!({"id": id, "method": method, "params": params}).to_string()
    }

    /// Feed one server text frame. Returns frames to send, or an error naming the step.
    pub fn on_message(&mut self, text: &str) -> Result<Vec<String>, String> {
        if self.done {
            return Ok(Vec::new());
        }
        let value: Value =
            serde_json::from_str(text).map_err(|err| self.failed(format!("invalid JSON from Codex ({err})")))?;
        let has = |key: &str| value.get(key).is_some();
        if has("method") && !has("result") && !has("error") {
            return Ok(Vec::new());
        }
        let (want, method) = self.pending.ok_or_else(|| self.failed("Codex spoke before a request"))?;
        let id = &value["id"];
        let got = id.as_i64().or_else(|| id.as_str()?.parse().ok());
        if got != Some(want) {
            return Err(self.failed(format!("Codex response id {got:?} != {want}")));
        }
        self.pending = None;
        if let Some(err) = value.get("error").map(Value::to_string) {
            if method == "thread/archive" && archive_error_is_gone(&err) {
                self.done = true;
                return Ok(Vec::new());
            }
            return Err(self.failed(format!("Codex error {err}")));
        }
        let result = &value["result"];
        match method {
            "initialize" => {
                let (method, params) = self.request.clone();
                let note = json!({"method": "initialized"}).to_string();
                return Ok(vec![note, self.request(method, params)]);
            }
            "thread/start" => return Ok(vec![self.name_thread(result)?]),
            "thread/read" => self.running = Some(thread_is_running(result)?),
            _ => {}
        }
        self.done = true;
        Ok(Vec::new())
    }

    fn name_thread(&mut self, result: &Value) -> Result<String, String> {
        let id = result.pointer("/thread/id").and_then(Value::as_str);
        let id = id
            .filter(|id| !id.is_empty())
            .ok_or_else(|| self.failed(format!("thread/start result has no thread.id ({result})")))?;
        self.session_id = Some(id.into());
        let job = self.opening.as_ref().expect("thread/start only opens");
        let reported = result.get("model").filter(|model| model.is_string());
        let model =
            text(reported.or_else(|| result.pointer("/thread/model"))).or(job.model.as_deref()).map(String::from);
        self.step = "model";
        let model = model.ok_or_else(|| self.failed("Codex thread/start did not report a model"))?;
        self.step = "title";
        let title = match job.title.as_str() {
            "" => job.title_context.title(&model).map_err(|err| self.failed(err))?,
            title => title.into(),
        };
        self.reported_model = Some(model);
        self.resolved_title = Some(title.clone());
        Ok(self.request("thread/name/set", json!({"threadId": id, "name": title})))
    }
}

/// An archive call that finds the thread already gone is success on retry.
fn archive_error_is_gone(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    ["already archived", "not found", "not_found", "unknown thread"].iter().any(|gone| lower.contains(gone))
}

/// `thread/read` status. `active` is the middle of a turn. Idle, not loaded,
/// and system error are not.
fn thread_is_running(result: &Value) -> Result<bool, String> {
    let status = result
        .pointer("/thread/status/type")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("thread/read result has no thread.status.type ({result})"))?;
    let turns = result.pointer("/thread/turns").and_then(Value::as_array);
    let in_progress = |turn: &Value| turn["status"] == "inProgress";
    Ok(status == "active" || turns.is_some_and(|turns| turns.iter().any(in_progress)))
}

/// Drive `dialog` over a `ws://` connection. Does not itself decide policy.
pub fn drive_socket(url: &str, dialog: &mut CodexDialog, timeout: Duration) -> Result<(), String> {
    use tungstenite::{stream::MaybeTlsStream, Message};
    let (mut socket, _) =
        tungstenite::connect(url).map_err(|err| dialog.failed(format!("cannot connect to {url} ({err})")))?;
    if let MaybeTlsStream::Plain(tcp) = socket.get_mut() {
        let _ = tcp.set_read_timeout(Some(timeout));
        let _ = tcp.set_write_timeout(Some(timeout));
    }
    let mut outgoing = dialog.start();
    loop {
        for frame in outgoing {
            socket.send(Message::text(frame)).map_err(|err| dialog.failed(format!("send ({err})")))?;
        }
        if dialog.is_done() {
            break;
        }
        let message = socket.read().map_err(|err| dialog.failed(format!("read ({err})")))?;
        outgoing = match message {
            Message::Text(text) => dialog.on_message(text.as_str())?,
            Message::Ping(payload) => {
                socket.send(Message::Pong(payload)).map_err(|err| dialog.failed(format!("pong ({err})")))?;
                Vec::new()
            }
            Message::Close(_) => return Err(dialog.failed("Codex closed the socket")),
            _ => Vec::new(),
        };
    }
    let _ = socket.close(None);
    Ok(())
}

#[cfg(test)]
mod tests;
