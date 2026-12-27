//! Grok desktop through its bridge and, where that fails, through the Agents Window. The bridge
//! CLI, `cua-driver`, `open`, `pgrep` and `ioreg` are scripts here. No window is touched.

mod bridge;
mod window;

use courier_core::adapter::grok_desktop::GrokDesktopAdapter;
use courier_core::AdapterOutcomeKind::*;
use courier_core::*;
use courier_testkit::*;
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};
use tempfile::TempDir;

const OTHER: &str = "00000000-0000-4000-8000-000000000002";
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// The command line of the bridge: `ls` and `send` print their file and end with its code.
const CLI: &str = r#"#!/bin/sh
D=$(dirname "$0")
echo "$2" >> "$D/cli.log"
if [ "$2" = send ]; then echo "$@" > "$D/send.args"; cat > "$D/send.stdin"; fi
cat "$D/$2.json"; exit "$(cat "$D/$2.code")"
"#;

struct Desk {
    _turn: MutexGuard<'static, ()>,
    tmp: TempDir,
}

impl Desk {
    /// The bridge counts as running when the process that its file names is alive.
    fn new(live: bool) -> Self {
        let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
        let desk = Self { _turn, tmp: short_tempdir() };
        desk.script("cli", CLI);
        let pid = if live { std::process::id() } else { 2_147_483_000 };
        let instance = json!({"protocolVersion":1, "pid":pid});
        write(desk.path("bridge/inst.json"), instance.to_string(), 0o644);
        desk
    }

    fn path(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    fn script(&self, name: &str, body: &str) -> PathBuf {
        write(self.path(name), body, 0o755)
    }

    fn set(&self, name: &str, body: &Value) {
        write(self.path(name), body.to_string(), 0o644);
    }

    fn answers(&self, command: &str, code: u8, body: Value) {
        self.set(&format!("{command}.json"), &body);
        self.set(&format!("{command}.code"), &json!(code));
    }

    fn log(&self, name: &str) -> String {
        fs::read_to_string(self.path(name)).unwrap_or_default()
    }

    fn adapter(&self, cli: &str) -> GrokDesktopAdapter {
        let cli = self.path(cli).display().to_string();
        GrokDesktopAdapter::new(cli, Some(self.path("bridge")), Vec::new(), 5_000)
    }
}

fn thread(id: &str, status: &str, updated: i64) -> Value {
    json!([{"id":id, "title":"Synthetic Thread", "source":"local", "status":status,
        "lastUpdatedAt":updated, "windowId":2, "instance":{"label":"Cursor 3.33.23"}}])
}

fn letter(batch: &str) -> DeliverRequest {
    DeliverRequest {
        batch_id: batch.into(),
        pointer_text: "pointer; with $(not-a-shell) `text`".into(),
        ..deliver_request(SESSION)
    }
}

async fn check(adapter: &GrokDesktopAdapter, batch: &str, marker: &str) -> StartedEvidence {
    let request = CheckStartedRequest {
        batch_id: Some(batch.into()),
        last_known_marker: Some(marker.into()),
        ..check_request(SESSION)
    };
    adapter.check_started(&request).await.unwrap()
}
