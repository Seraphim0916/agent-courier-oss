//! Stand-ins for Antigravity: its language server, its `agentapi`, its transcripts.

use crate::http::{self, Call};
use crate::{deliver_request, write, Lab};
use courier_core::DeliverRequest;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

pub const PROJECT: &str = "22222222-2222-4222-8222-000000000222";

pub fn transcript(lab: &Lab, conversation: &str) -> PathBuf {
    let logs = "/.system_generated/logs/transcript.jsonl";
    lab.path(&format!("brain/{conversation}{logs}"))
}

/// Writes the transcript of a conversation whose model has answered once.
pub fn converse(lab: &Lab, conversation: &str) {
    let answer = json!({
        "step_index":1, "source":"MODEL", "type":"PLANNER_RESPONSE", "status":"DONE", "content":"Ready"
    });
    write(transcript(lab, conversation), format!("{answer}\n"), 0o600);
}

const AGENTAPI: &str = r#"#!/bin/sh
printf '%s\n' "$*" >>"@/agentapi.log"
now=$(date -u +%Y-%m-%dT%H:%M:%SZ)
if [ "$2" = --as-user ]; then
  id=$4 source=USER_EXPLICIT type=USER_INPUT
  text="<USER_REQUEST>\\n$5\\n</USER_REQUEST>\\n<ADDITIONAL_METADATA>\\nok\\n</ADDITIONAL_METADATA>"
else
  id=$2 source=SYSTEM type=SYSTEM_MESSAGE
  text="The following is a <SYSTEM_MESSAGE> not actually sent by the user."
  text="$text It is provided by the system as important information to pay attention to."
  text="$text\\n\\n<SYSTEM_MESSAGE>\\n[Message] timestamp=$now sender=system"
  text="$text priority=MESSAGE_PRIORITY_HIGH content=$3\\n</SYSTEM_MESSAGE>"
fi
if [ -e "@/broken-$id" ]; then echo 'simulated agentapi error' >&2; exit 1; fi
if [ -e "@/silent-$id" ]; then exit 0; fi
file="@/brain/$id/.system_generated/logs/transcript.jsonl"
step=$(($(wc -l <"$file") + 1))
printf '{"step_index":%d,"source":"%s","type":"%s","status":"DONE","created_at":"%s","content":"%s"}\n' \
  "$step" "$source" "$type" "$now" "$text" >>"$file"
"#;

/// Makes `@/agentapi`. It logs its arguments to `@/agentapi.log`, one line per call, and writes the
/// transcript row of the app, unless `@/silent-<conversation>` or `@/broken-<conversation>` exists.
pub fn agentapi(lab: &Lab) {
    lab.script("agentapi", AGENTAPI);
}

/// A wake for `mailbox`; the number makes its batch and letter unique.
pub fn wake(mailbox: &str, session: &str, number: u8) -> DeliverRequest {
    let mut request = deliver_request(session);
    request.mailbox_id = mailbox.into();
    request.batch_id = format!("{number:02x}").repeat(32);
    let batch = &request.batch_id;
    // The receipt is known by this very form of the pointer.
    request.pointer_text = format!(
        "[agent-courier|{mailbox}] Inbox batch {} (1 new, 0 revised): new: /tmp/TASK-{number}.md \
         (sha256:abcdef0123456789) (manifest: /tmp/manifests/{mailbox}/{batch}.json)",
        &batch[..16]
    );
    request
}

#[derive(Debug, Clone, Default)]
pub struct Conversation {
    pub project: String,
    pub title: String,
    pub archived: bool,
    /// An update answers with an error.
    pub refuses_update: bool,
    /// An update answers as if it was done and changes nothing.
    pub ignores_update: bool,
}

#[derive(Default)]
pub struct State {
    pub conversations: BTreeMap<String, Conversation>,
    /// Every call ends with an error.
    pub broken: bool,
    pub opening_takes: Duration,
}

/// Keeps conversations in memory. Every error it answers repeats the token of the caller.
pub struct LanguageServer {
    pub address: String,
    calls: Arc<Mutex<Vec<Call>>>,
    state: Arc<Mutex<State>>,
}

impl LanguageServer {
    pub async fn start() -> Self {
        let state = Arc::<Mutex<State>>::default();
        let served = state.clone();
        let (address, calls) = http::serve(move |number, call| {
            let served = served.clone();
            async move {
                if call.is("CreateConversation") {
                    let delay = served.lock().unwrap().opening_takes;
                    tokio::time::sleep(delay).await;
                }
                let answer = answer(&mut served.lock().unwrap(), number, &call);
                answer.unwrap_or_else(|(status, code)| {
                    let token = call.header("x-antigravity-csrf-token").unwrap_or_default();
                    let message = format!("failed for {token}");
                    (status, json!({"code":code, "message":message}).to_string())
                })
            }
        })
        .await;
        Self { address, calls, state }
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// The calls since the last time this was asked.
    pub fn take_calls(&self) -> Vec<Call> {
        std::mem::take(&mut self.calls.lock().unwrap())
    }
}

fn answer(state: &mut State, number: usize, call: &Call) -> Result<(u16, String), (u16, &'static str)> {
    if state.broken {
        return Err((500, "internal"));
    }
    let text = |key: &str| call.body[key].as_str().unwrap_or_default().to_owned();
    let conversations = &mut state.conversations;
    let mut id = text("conversationId");
    if call.is("CreateConversation") {
        id = format!("aaaaaaaa-1111-4111-8111-{number:012}");
        let (project, title) = (text("projectId"), text("title"));
        let made = Conversation { project, title, ..Default::default() };
        conversations.insert(id.clone(), made);
    } else if call.is("exa.language_server_pb.LanguageServerService/ForkConversation") {
        let mut fork = conversations[&text("sourceCascadeId")].clone();
        fork.title.clear();
        conversations.insert("fork-new-1".into(), fork);
        return Ok((200, json!({"newCascadeId":"fork-new-1"}).to_string()));
    } else if call.is("exa.language_server_pb.LanguageServerService/SendAgentMessage") {
        return Ok((200, "{}".into()));
    } else if !call.is("GetConversation") && !call.is("UpdateConversation") {
        return Err((400, "unexpected_endpoint"));
    }
    let known = conversations.get_mut(&id).ok_or((404, "not_found"))?;
    if call.is("UpdateConversation") {
        if known.refuses_update {
            return Err((500, "internal"));
        }
        let wanted = &call.body["annotations"];
        if !known.ignores_update {
            known.archived = wanted["archived"].as_bool().unwrap_or(known.archived);
            if let Some(title) = wanted["title"].as_str() {
                known.title = title.into();
            }
        }
    }
    let mut annotations = json!({"title":known.title});
    if known.archived {
        annotations["archived"] = Value::Bool(true);
    }
    let conversation = json!({
        "id":id, "metadata":{"projectId":known.project, "rootConversationId":id},
        "annotations":annotations, "state":{"runState":"RUN_STATE_IDLE"}
    });
    // The app has answered with and without the envelope.
    let bare = call.is("GetConversation") && number.is_multiple_of(2);
    let body = if bare { conversation } else { json!({"conversation":conversation}) };
    Ok((200, body.to_string()))
}
