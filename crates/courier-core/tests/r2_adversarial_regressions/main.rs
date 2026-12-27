//! Adversarial regressions of the file, token, wire and delivery guards.

mod modal;
mod pocs;
mod recovery;
mod review;

use courier_core::adapter::local_bridge::{run_resident_bridge_server, BridgeBackend};
use courier_core::*;
use courier_testkit::*;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Whether the ledger holds what an older version left there, or only what this one sent.
#[derive(Clone, Copy, PartialEq)]
enum Ledger {
    Legacy,
    Fresh,
}

/// The real resident bridge of an Antigravity conversation, whose `agentapi` accepts everything
/// and writes nothing. The test writes the transcript.
struct Studio {
    bench: Bench,
    transcript: PathBuf,
}

async fn studio(socket: Option<&str>, change: impl FnOnce(&mut CourierConfig)) -> Studio {
    let home = short_tempdir();
    let (state, root) = (home.path().join("state"), home.path().join("brain"));
    let transcript = agy_transcript(&root, SESSION);
    let agentapi = write(home.path().join("agentapi"), "#!/bin/sh\nexit 0\n", 0o755);
    let backend = BridgeBackend::AgySidecar(agy_shim(&agentapi, &root, 20));
    let chosen = socket.map(|name| home.path().join(name));
    let path = chosen.clone().unwrap_or_else(|| state.join("bridges/box.sock"));
    tokio::spawn(async move { run_resident_bridge_server("box", &state, chosen, backend).await });
    assert!(socket_answers(&path, Duration::from_secs(15)).await);
    Studio { bench: Bench::real(home, local_bridge(&path), change), transcript }
}

impl Studio {
    fn rows(&self, rows: &[Value]) {
        let text: String = rows.iter().map(|row| format!("{row}\n")).collect();
        fs::write(&self.transcript, text).unwrap();
    }

    /// The system row that proves the start of a batch.
    fn receipt(&self, batch: &str, at: &str) -> String {
        let query = format!("SELECT pointer_text FROM batches WHERE batch_id='{batch}'");
        let pointer: String = self.bench.cell(&query);
        format!("<SYSTEM_MESSAGE>\n[Message] timestamp={at} sender=system priority=MESSAGE_PRIORITY_HIGH content={pointer}\n</SYSTEM_MESSAGE>")
    }
}

fn row(step: u32, source: &str, kind: &str, at: &str, content: &str) -> Value {
    json!({"step_index":step, "source":source, "type":kind, "status":"DONE", "created_at":at, "content":content})
}

/// A model row that opens a question to the user.
fn question(step: u32, tool: &str, at: &str) -> Value {
    let mut row = row(step, "MODEL", "PLANNER_RESPONSE", at, "A question.");
    row["tool_calls"] = json!([{"name":tool, "id":"call_modal"}]);
    row
}

fn stamp(seconds: i64) -> String {
    let time = chrono::DateTime::from_timestamp(seconds, 0);
    time.unwrap().to_rfc3339()
}

const BATCH: &str = "0123456789abcdef0123456789abcdef";

fn check(session: &str, batch: &str) -> CheckStartedRequest {
    CheckStartedRequest { batch_id: Some(batch.into()), ..check_request(session) }
}
