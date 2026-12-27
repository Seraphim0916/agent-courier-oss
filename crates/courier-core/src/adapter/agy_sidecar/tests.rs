use super::*;
use crate::adapter::ndjson_exec::EXIT_CODE_PROVEN_NOT_SENT;
use crate::CourierConfig;
use serde_json::json;
use std::os::unix::fs::{symlink, PermissionsExt};
use tempfile::TempDir;

mod clock;
mod seats;
mod system_rows;
mod user_rows;

const BATCH: &str = "161008dd9f134bf145d06bfaad25df6c9caa6c38b2c48550ae546ab427fc9b30";
const OTHER_BATCH: &str = "ffffffffffffffff000000000000000011111111111111112222222222222222";
const FORBIDDEN: &str = "abcdefab-0123-4def-8abc-000000000001";
const PREAMBLE: &str = "The following is a <SYSTEM_MESSAGE> not actually sent by the user. It is provided by the system as important information to pay attention to.";
/// 2026-12-08T14:00:26Z, a little before the fixed rows of these tests.
const SINCE_MS: i64 = 1_796_738_426_048;

/// One home with a bridge socket (also reached through the symlink `alias`), Antigravity
/// transcripts, and a stand-in for `agentapi`.
struct Lab {
    tmp: TempDir,
}

impl Lab {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join("state/bridges")).unwrap();
        symlink(tmp.path().join("state"), tmp.path().join("alias")).unwrap();
        Self { tmp }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    fn socket(&self) -> String {
        self.path("state/bridges/AgentA-1.sock").display().to_string()
    }

    /// The compact transcript of a session, in a folder made for it; the file is not made.
    fn transcript(&self, session: &str) -> PathBuf {
        let logs = self.path("brain").join(session).join(".system_generated/logs");
        fs::create_dir_all(&logs).unwrap();
        logs.join("transcript.jsonl")
    }

    /// Reads `(id, session, model or effort line, socket_path)` seats; an empty path is left out.
    fn seats(&self, seats: &[(&str, &str, &str, &str)]) -> (CourierConfig, SidecarModelBindings) {
        let mut text = format!("state_dir='{}'\n", self.path("state").display());
        for (id, session, extra, socket) in seats {
            let inbox = self.path(&format!("in-{id}"));
            text += &format!(
                "[[targets]]\nid='{id}'\nsession_id='{session}'\ninbox_dir='{}'\n{extra}\n\
                 [targets.adapter]\ntype='local_bridge'\n",
                inbox.display()
            );
            if !socket.is_empty() {
                text += &format!("socket_path='{socket}'\n");
            }
        }
        let config: CourierConfig = toml::from_str(&text).unwrap();
        let socket = PathBuf::from(self.socket());
        let bindings = SidecarModelBindings::from_config_for_socket(&config, &socket);
        (config, bindings)
    }

    fn shim(&self, model_bindings: SidecarModelBindings) -> AgySidecarShimConfig {
        AgySidecarShimConfig {
            model_bindings,
            agentapi_bin: self.agentapi(&[], ""),
            transcript_root: Some(self.path("brain")),
            confirm_wait_ms: 100,
            exec_timeout_ms: 15_000,
        }
    }

    /// Writes the stand-in: it logs its arguments, appends each text to its file with `@NOW@`
    /// filled in, and runs `end`.
    fn agentapi(&self, adds: &[(&Path, String)], end: &str) -> String {
        let (bin, argv) = (self.path("agentapi.sh"), self.path("argv.log"));
        let mut script = format!("#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\n", argv.display());
        for (n, (file, text)) in adds.iter().enumerate() {
            let rows = self.path(&format!("add-{n}"));
            fs::write(&rows, text).unwrap();
            script += &format!(
                "sed \"s/@NOW@/$(date -u +%Y-%m-%dT%H:%M:%SZ)/\" '{}' >> '{}'\n",
                rows.display(),
                file.display()
            );
        }
        fs::write(&bin, script + end).unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        bin.display().to_string()
    }

    /// What the stand-in was called with, `None` when it was never started.
    fn argv(&self) -> Option<String> {
        fs::read_to_string(self.path("argv.log")).ok()
    }
}

fn row(step: u64, source: &str, kind: &str, created: &str, content: &str) -> Value {
    json!({
        "step_index": step, "source": source, "type": kind, "status": "DONE",
        "created_at": created, "content": content
    })
}

fn lines(rows: &[Value]) -> String {
    rows.iter().map(|row| format!("{row}\n")).collect()
}

fn system_block(sender: &str, content: &str) -> String {
    format!(
        "{PREAMBLE}\n\n<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-08T14:00:31Z sender={sender} \
         priority=MESSAGE_PRIORITY_HIGH content={content}\n</SYSTEM_MESSAGE>"
    )
}

/// The notice for `BATCH`.
fn pointer(mailbox: &str) -> String {
    format!(
        "[courier-recipient role={mailbox} controller=AgentA-1] [agent-courier|{mailbox}] \
         Inbox batch {} (1 new, 0 revised): new: /tmp/mailbox-{mailbox}/TASK.md \
         (sha256:07450daa86c49945) (manifest: /tmp/manifests/{mailbox}/{BATCH}.json)",
        &BATCH[..16]
    )
}

fn five_seconds_ago() -> i64 {
    (chrono::Utc::now().timestamp() - 5) * 1000
}

async fn deliver(shim: &AgySidecarShimConfig, mailbox: &str, session: &str, text: &str) -> (i32, Value) {
    let request = DeliverRequest {
        protocol_version: 1,
        mailbox_id: mailbox.into(),
        batch_id: BATCH.into(),
        pointer_text: text.into(),
        target_session: session.into(),
        files: vec![],
    };
    let wire = NdjsonWireRequest::Deliver { request };
    let (code, line) = execute_agy_sidecar_shim(shim, &wire).await.unwrap();
    (code, serde_json::from_str(&line).unwrap())
}

async fn check(
    shim: &AgySidecarShimConfig,
    mailbox: &str,
    session: &str,
    batch: Option<&str>,
    since_ms: i64,
    marker: Option<&str>,
) -> Value {
    let request = CheckStartedRequest {
        protocol_version: 1,
        mailbox_id: mailbox.into(),
        batch_id: batch.map(str::to_owned),
        target_session: session.into(),
        since_ms,
        last_known_marker: marker.map(str::to_owned),
    };
    let wire = NdjsonWireRequest::CheckStarted { request };
    let (_, line) = execute_agy_sidecar_shim(shim, &wire).await.unwrap();
    serde_json::from_str(&line).unwrap()
}

fn assert_evidence(reply: &Value, part: &str) {
    assert!(reply["evidence"].as_str().unwrap().contains(part), "{part}: {reply}");
}
