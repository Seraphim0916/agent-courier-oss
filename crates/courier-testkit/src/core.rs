//! One engine over a real ledger in a temporary home. Its letters go to a scripted recipient,
//! or to the real adapter a test configures.

use crate::{config, ndjson, pinned_engine, short_tempdir, target, write, Recipient};
use courier_core::adapter::agy_sidecar::{execute_agy_sidecar_shim, AgySidecarShimConfig};
use courier_core::adapter::claude_socket::{execute_claude_socket_shim, ClaudeSocketShimConfig, SecretToken};
use courier_core::adapter::ndjson_exec::{NdjsonCheckWireResponse, NdjsonWireRequest};
use courier_core::{
    freeze_batch, scan_inbox, AdapterConfig, AdapterOutcomeKind, BatchFileEntry, CheckStartedRequest,
    CourierConfig, CourierEngine, DeliverRequest, FileChangeKind, FrozenBatchPlan, PendingBatchRow, ScanOutcome,
    StageTransitionRecord, TargetHealthSnapshot, TickReport,
};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub struct Bench {
    pub tmp: TempDir,
    pub inbox: PathBuf,
    pub engine: CourierEngine,
    pub recipient: Arc<Recipient>,
    scripted: bool,
}

impl Bench {
    /// A mailbox "box" whose recipient answers with these outcomes.
    pub fn new(outcomes: &[AdapterOutcomeKind], change: impl FnOnce(&mut CourierConfig)) -> Self {
        let adapter = ndjson(Path::new("/usr/bin/true"));
        Self::open(short_tempdir(), adapter, Recipient::new(outcomes), true, change)
    }

    /// A mailbox "box" behind the adapter itself, in a home that may hold its files already.
    pub fn real(home: TempDir, adapter: AdapterConfig, change: impl FnOnce(&mut CourierConfig)) -> Self {
        Self::open(home, adapter, Recipient::new(&[]), false, change)
    }

    fn open(
        tmp: TempDir,
        adapter: AdapterConfig,
        recipient: Arc<Recipient>,
        scripted: bool,
        change: impl FnOnce(&mut CourierConfig),
    ) -> Self {
        let inbox = tmp.path().join("inbox");
        let mut config = config(&tmp.path().join("state"), vec![target("box", &inbox, adapter)]);
        change(&mut config);
        let engine = engine(config, &recipient, scripted);
        Self { tmp, inbox, engine, recipient, scripted }
    }

    /// Starts the engine again, on the same ledger unless the state directory changes.
    pub fn reopen(&mut self, change: impl FnOnce(&mut CourierConfig)) {
        let mut config = self.engine.config().clone();
        change(&mut config);
        self.engine = engine(config, &self.recipient, self.scripted);
    }

    pub fn restart(&mut self) {
        self.reopen(|_| ());
    }

    pub fn state(&self, name: &str) -> PathBuf {
        self.engine.config().state_dir.join(name)
    }

    pub fn letter(&self, name: &str, body: &str) -> PathBuf {
        write(self.inbox.join(name), body, 0o644)
    }

    pub fn calls(&self) -> Vec<DeliverRequest> {
        self.recipient.calls()
    }

    pub async fn tick(&mut self, at: i64) -> TickReport {
        self.engine.tick_target("box", at).await.unwrap()
    }

    pub fn snap(&self, at: i64) -> TargetHealthSnapshot {
        let mut all = self.engine.status_snapshots(at).unwrap().into_iter();
        all.find(|snap| snap.mailbox_id == "box").unwrap()
    }

    /// Batches waiting for their start, batches in the queue, and sends charged to the limit.
    pub fn load(&self, at: i64) -> (usize, usize, usize) {
        let snap = self.snap(at);
        let (pending, queued) = (snap.pending_confirm_batches, snap.queued_batches);
        (pending, queued, snap.rate_used_in_window)
    }

    pub fn db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.state("ledger.db")).unwrap()
    }

    /// The single cell a query returns.
    pub fn cell<T: rusqlite::types::FromSql>(&self, query: &str) -> T {
        self.db().query_row(query, [], |row| row.get(0)).unwrap()
    }

    /// The batches that wait for their start.
    pub fn waiting(&self) -> Vec<PendingBatchRow> {
        let ledger = self.engine.ledger();
        ledger.pending_confirm_batches("box").unwrap()
    }

    pub fn history(&self) -> Vec<StageTransitionRecord> {
        let ledger = self.engine.ledger();
        ledger.transitions_for_mailbox("box").unwrap()
    }

    pub fn halted(&self) -> bool {
        self.engine.ledger().is_target_halted("box").unwrap()
    }

    /// Changes the configuration of the running engine.
    pub fn reload(&mut self, at: i64, change: impl FnOnce(&mut CourierConfig)) {
        let mut config = self.engine.config().clone();
        change(&mut config);
        self.engine.reload_targets(config, at).unwrap();
        self.engine.set_adapter_override("box", self.recipient.clone());
    }

    /// Whether only the operator may release this mailbox.
    pub fn manual_hold(&self) -> bool {
        self.cell("SELECT manual_dispatch_hold FROM target_health WHERE mailbox_id='box'")
    }

    /// Freezes one letter of the inbox the way the former public writer did.
    pub fn freeze(&self, name: &str) -> FrozenBatchPlan {
        let config = self.engine.config();
        let inbox = self.inbox.canonicalize().unwrap();
        let ScanOutcome::Available { files, .. } = scan_inbox(&inbox, config.permission_policy) else {
            panic!("the inbox cannot be read");
        };
        let file = files.into_iter().find(|file| file.name == name).unwrap();
        let entry = BatchFileEntry {
            name: file.name,
            path: file.path,
            sha256_prefix: file.sha256[..16].into(),
            sha256: file.sha256,
            size: file.size,
            mtime_ns: file.mtime_ns,
            kind: FileChangeKind::New,
        };
        freeze_batch(&config.state_dir, "box", &inbox, vec![entry], config.max_listed_files).unwrap()
    }

    /// Writes a letter that an older version handed over without a confirmed start.
    pub fn accepted_before(&mut self, name: &str, turn: Option<&str>, at: i64) -> String {
        self.letter(name, name);
        let plan = self.freeze(name);
        let ledger = self.engine.ledger_mut();
        assert!(ledger.enqueue_frozen_batch(&plan, at).unwrap());
        ledger.record_rate_send("box", &plan.batch_id, at).unwrap();
        ledger.mark_transport_accepted(&plan.batch_id, turn, "legacy", at).unwrap();
        plan.batch_id
    }
}

fn engine(config: CourierConfig, recipient: &Arc<Recipient>, scripted: bool) -> CourierEngine {
    let ids: Vec<_> = config.targets.iter().map(|target| target.id.clone()).collect();
    for target in &config.targets {
        fs::create_dir_all(&target.inbox_dir).unwrap();
    }
    let mut engine = pinned_engine(config);
    for id in ids.iter().filter(|_| scripted) {
        engine.set_adapter_override(id, recipient.clone());
    }
    engine
}

pub fn set_modified(path: &Path, since_epoch: Duration) {
    let file = fs::File::options().write(true).open(path).unwrap();
    file.set_modified(UNIX_EPOCH + since_epoch).unwrap();
}

/// An adapter from its lines in the configuration file, `;` between them, with the defaults.
pub fn adapter(settings: &str) -> AdapterConfig {
    toml::from_str(&settings.replace(';', "\n")).unwrap()
}

pub fn codex_ws(url: &str) -> AdapterConfig {
    adapter(&format!("type='codex_ws'; ws_url='{url}'; timeout_ms=15000"))
}

pub fn local_bridge(socket: &Path) -> AdapterConfig {
    adapter(&format!("type='local_bridge'; socket_path={socket:?}; timeout_ms=15000"))
}

/// A bridge that gives every connection one answer to its request line.
pub fn bridge_peer(socket: &Path, answer: impl Fn(&Value) -> Value + Send + 'static) {
    let listener = tokio::net::UnixListener::bind(socket).unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut request = Vec::new();
            stream.read_to_end(&mut request).await.unwrap();
            let reply = answer(&serde_json::from_slice(&request).unwrap());
            stream.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
        }
    });
}

/// The empty transcript of an Antigravity conversation below `root`.
pub fn agy_transcript(root: &Path, session: &str) -> PathBuf {
    let path = root.join(session).join(".system_generated/logs/transcript.jsonl");
    write(path, "", 0o644)
}

pub fn agy_shim(agentapi: &Path, root: &Path, confirm_wait_ms: u64) -> AgySidecarShimConfig {
    AgySidecarShimConfig {
        model_bindings: Default::default(),
        agentapi_bin: agentapi.display().to_string(),
        transcript_root: Some(root.into()),
        confirm_wait_ms,
        exec_timeout_ms: 15_000,
    }
}

pub fn claude_shim(socket: &Path, root: &Path) -> ClaudeSocketShimConfig {
    ClaudeSocketShimConfig {
        socket_path: socket.into(),
        token: SecretToken::new("synthetic-token"),
        transcript_dir: Some(root.into()),
        confirm_wait_ms: 50,
        require_ancestor_check: false,
    }
}

pub async fn agy_check(shim: &AgySidecarShimConfig, request: &CheckStartedRequest) -> NdjsonCheckWireResponse {
    let request = request.clone();
    let query = NdjsonWireRequest::CheckStarted { request };
    let (exit, body) = execute_agy_sidecar_shim(shim, &query).await.unwrap();
    assert_eq!(exit, 0);
    serde_json::from_str(&body).unwrap()
}

pub async fn claude_check(
    shim: &ClaudeSocketShimConfig,
    request: &CheckStartedRequest,
) -> NdjsonCheckWireResponse {
    let request = request.clone();
    let query = NdjsonWireRequest::CheckStarted { request };
    let (exit, body) = execute_claude_socket_shim(shim, &query).await.unwrap();
    assert_eq!(exit, 0);
    serde_json::from_str(&body).unwrap()
}
