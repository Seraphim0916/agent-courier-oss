//! A scripted recipient in place of a real adapter, and the configuration around it.

use crate::SESSION;
use anyhow::Result;
use async_trait::async_trait;
use courier_core::{
    capture_baseline, AdapterConfig, AdapterDeliverOutcome, AdapterOutcomeKind, CheckStartedRequest,
    CourierAdapter, CourierConfig, CourierEngine, DeliverRequest, StartedEvidence, TargetConfig,
};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

/// What the recipient answers, and what it got. The last outcome repeats once the queue is empty.
#[derive(Default)]
pub struct Script {
    pub outcomes: VecDeque<AdapterOutcomeKind>,
    pub last: Option<AdapterOutcomeKind>,
    pub evidence: Option<String>,
    pub started: bool,
    pub marker: Option<String>,
    /// Counts up to report a fresh progress marker on every check.
    pub marker_seq: Option<u64>,
    /// Names no turn at delivery, and the batch itself once it has started.
    pub scoped: bool,
    /// What a check says.
    pub note: Option<String>,
    pub check_fails: bool,
    /// Makes the delivery itself end in this error.
    pub fail: Option<String>,
    /// A file to change while the delivery is under way.
    pub rewrite: Option<(PathBuf, String)>,
    pub calls: Vec<DeliverRequest>,
}

#[derive(Default)]
pub struct Recipient(Mutex<Script>);

impl Recipient {
    pub fn new(outcomes: &[AdapterOutcomeKind]) -> Arc<Self> {
        let recipient = Self::default();
        recipient.script().outcomes.extend(outcomes.iter().cloned());
        Arc::new(recipient)
    }

    pub fn script(&self) -> MutexGuard<'_, Script> {
        self.0.lock().unwrap()
    }

    pub fn calls(&self) -> Vec<DeliverRequest> {
        self.script().calls.clone()
    }

    pub fn pointers(&self) -> Vec<String> {
        self.calls().into_iter().map(|call| call.pointer_text).collect()
    }
}

#[async_trait]
impl CourierAdapter for Recipient {
    fn adapter_kind(&self) -> &'static str {
        "scripted"
    }

    async fn deliver(&self, req: &DeliverRequest) -> Result<AdapterDeliverOutcome> {
        let mut script = self.script();
        script.calls.push(req.clone());
        if let Some((path, body)) = script.rewrite.take() {
            std::fs::write(path, body)?;
        }
        if let Some(error) = &script.fail {
            anyhow::bail!("{error}");
        }
        if let Some(next) = script.outcomes.pop_front() {
            script.last = Some(next);
        }
        Ok(AdapterDeliverOutcome {
            kind: script.last.clone().unwrap_or(AdapterOutcomeKind::VerifiedStarted),
            turn_id: (!script.scoped).then(|| format!("turn-{}", script.calls.len())),
            evidence: script.evidence.clone().unwrap_or_else(|| "scripted".into()),
        })
    }

    async fn check_started(&self, req: &CheckStartedRequest) -> Result<StartedEvidence> {
        let mut script = self.script();
        if script.check_fails {
            anyhow::bail!("synthetic failure of the check");
        }
        let fresh = script.marker_seq.map(|n| format!("progress-{n}"));
        script.marker_seq = script.marker_seq.map(|n| n + 1);
        let known = match script.scoped {
            true => req.batch_id.clone().filter(|_| script.started),
            false => req.last_known_marker.clone(),
        };
        let marker = script.marker.clone().or(fresh).or(known);
        Ok(StartedEvidence {
            started: script.started,
            external_progress_marker: marker,
            evidence: script.note.clone().unwrap_or_else(|| "scripted".into()),
        })
    }
}

pub fn ndjson(program: &Path) -> AdapterConfig {
    AdapterConfig::NdjsonExec {
        program: program.display().to_string(),
        args: Vec::new(),
        env: Default::default(),
        timeout_ms: 15_000,
    }
}

pub fn target(id: &str, inbox: &Path, adapter: AdapterConfig) -> TargetConfig {
    TargetConfig {
        id: id.into(),
        inbox_dir: inbox.into(),
        session_id: SESSION.into(),
        role: None,
        controller: None,
        model: None,
        effort: None,
        adapter,
    }
}

/// Defaults of the product, without the waiting times.
pub fn config(state_dir: &Path, targets: Vec<TargetConfig>) -> CourierConfig {
    let text = format!(
        "state_dir = {state_dir:?}\npoll_interval_ms = 100\ndebounce_ms = 50\n\
         confirm_grace_secs = 0\nmin_send_interval_ms = 0\ntargets = []\n"
    );
    let parsed: CourierConfig = toml::from_str(&text).unwrap();
    CourierConfig { targets, ..parsed }
}

/// Pins the inboxes as they are before the first letter. An existing ledger keeps its history.
pub fn pinned_engine(config: CourierConfig) -> CourierEngine {
    if !config.state_dir.join("ledger.db").exists() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        config.save_to_path(&path).unwrap();
        for target in &config.targets {
            capture_baseline(&path, &target.id).unwrap();
        }
    }
    CourierEngine::new(config).unwrap()
}

pub fn deliver_request(session: &str) -> DeliverRequest {
    DeliverRequest {
        protocol_version: 1,
        mailbox_id: "box".into(),
        batch_id: "0123456789abcdef0123456789abcdef".into(),
        pointer_text: "[agent-courier|box] synthetic".into(),
        target_session: session.into(),
        files: Vec::new(),
    }
}

pub fn check_request(session: &str) -> CheckStartedRequest {
    CheckStartedRequest {
        protocol_version: 1,
        mailbox_id: "box".into(),
        batch_id: None,
        target_session: session.into(),
        since_ms: 0,
        last_known_marker: None,
    }
}
