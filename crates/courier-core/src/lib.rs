//! Core reliability engine, SQLite WAL ledger, and pluggable transport adapters for `agent-courier`.
#![deny(unsafe_code)]

pub mod ack;
pub mod adapter;
pub mod agy_opener;
pub mod batcher;
pub mod config;
pub mod daemon;
pub mod doctor;
pub mod downloads;
pub mod engine;
pub mod fs_sec;
pub mod ledger;
pub mod scanner;
pub mod sys;
pub mod watcher;

use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub use ack::{is_pure_ack, CompiledPureAckMatcher};
pub use batcher::{freeze_batch, FrozenBatchManifest, FrozenBatchPlan};
pub use config::{
    acquire_config_write_lock, load_worker_settings_from_path, load_worker_settings_from_str,
    register_target_in_config, validate_worker_title_job, AdapterConfig, AlertConfig, CodexSandboxMode,
    CourierConfig, GrokAdapterMode, RegisterTargetRequest, TargetConfig, WorkerSettingsConfig,
};
pub use daemon::{
    capture_baseline, capture_baseline_with_snapshot, effective_held_control_timeout, fast_forward_seen,
    run_daemon, send_control_request_detailed, try_send_control_request, try_send_control_request_with_timeout,
    ControlRequest, ControlResponse, ControlSocketOutcome, FastForwardOutcome, FastForwardTargetCount,
    DEFAULT_HELD_CONTROL_TIMEOUT,
};
pub use doctor::{run_doctor, DoctorCheckItem, DoctorReport};
pub use engine::{current_epoch_ms, CourierEngine, TickReport};
pub use ledger::{
    AlertEventRecord, CourierLedger, PendingBatchRow, RateLimitDecision, StageTransitionRecord,
    TargetHealthSnapshot, UnhaltOutcome,
};
pub use scanner::{scan_inbox, scan_inbox_cached, scan_inbox_with_flags_hook, ScanCache};
pub use watcher::SelfHealingWatcher;

/// Permission gate policy for scanned inbox files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PermissionPolicy {
    /// Fail-safe default: require at least one group or world read bit `(mode & 0o044) != 0`
    /// and `nlink == 1` owned by the current effective UID.
    #[default]
    RequirePublicOrGroupRead,
    /// Explicit opt-in: allow owner-readable regular files `(mode & 0o400) != 0`.
    AllowOwnerRead,
}

/// Classification of a file item within a frozen batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileChangeKind {
    New,
    Revised,
}

/// Metadata-only representation of an eligible file in an inbox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScannedFile {
    pub name: String,
    pub path: PathBuf,
    pub size: u64,
    pub mtime_ns: i64,
    pub mode: u32,
    pub sha256: String,
    pub header_preview: Vec<u8>,
}

/// Metadata-only fingerprint of a skipped private (`0600`/`0400`/hardlinked) file (never opened).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedPrivateMeta {
    pub name: String,
    pub mode: u32,
    pub size: u64,
    pub mtime_ns: i64,
}

/// Outcome of scanning an inbox directory.
#[derive(Debug, Clone)]
pub enum ScanOutcome {
    /// Directory was read cleanly.
    Available {
        files: Vec<ScannedFile>,
        skipped_private_mode: u64,
        skipped_private_items: Vec<SkippedPrivateMeta>,
        skipped_symlink_or_special: u64,
        skipped_temp_or_cloud: u64,
        skipped_dataless: u64,
        skipped_empty: u64,
        skipped_unstable: u64,
        skipped_cloud_placeholders: u64,
    },
    /// Directory encountered `EPERM`, `EACCES`, `ENOENT`, or I/O fault.
    /// Callers MUST NOT overwrite or clear the known baseline snapshot.
    Unavailable { errno: Option<i32>, reason: String },
}

/// 4-tier delivery evidence model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryStage {
    /// Persisted in ledger and waiting for dispatch (or deferred because target is busy).
    Queued,
    /// Rate capacity reserved before calling the transport.
    Dispatching,
    /// Transport interface accepted payload (exit 0 / socket write ok), NOT proof of turn start.
    TransportAccepted,
    /// Transport outcome ambiguous or turn start unconfirmed after `confirm_grace_secs`.
    DeliveryUncertain,
    /// Confirmed turn start or completion for this exact delivery.
    VerifiedStarted,
}

/// Adapter-level immediate outcome for a `deliver` call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdapterOutcomeKind {
    ProvenNotSent,
    Queued,
    TransportAccepted,
    DeliveryUncertain,
    VerifiedStarted,
    /// Target session is mid-turn or another client holds its writer; nothing was sent.
    SessionBusy,
    /// Target session is blocked on a human approval or input prompt; nothing was sent.
    SessionWaitingOnUser,
    /// Target session exists but is not running/loaded where the transport can reach it.
    SessionNotLoaded,
    /// Target session identifier does not resolve to any known session.
    SessionNotFound,
    /// Target session exists but has been archived.
    SessionArchived,
}

/// Structured response from a `deliver` operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterDeliverOutcome {
    pub kind: AdapterOutcomeKind,
    pub turn_id: Option<String>,
    pub evidence: String,
}

/// Structured request for `deliver`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeliverRequest {
    pub protocol_version: u32,
    pub mailbox_id: String,
    pub batch_id: String,
    pub pointer_text: String,
    pub target_session: String,
    pub files: Vec<BatchFileEntry>,
}

/// Entry inside a frozen delivery batch (zero file content).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchFileEntry {
    pub name: String,
    pub path: PathBuf,
    pub sha256: String,
    pub sha256_prefix: String,
    pub size: u64,
    pub mtime_ns: i64,
    pub kind: FileChangeKind,
}

/// Structured request for `check_started`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckStartedRequest {
    pub protocol_version: u32,
    pub mailbox_id: String,
    pub batch_id: Option<String>,
    pub target_session: String,
    pub since_ms: i64,
    /// With a batch ID, the exact turn identifier returned by that batch's deliver call.
    /// Without a batch ID, the previous observation for legacy health monitoring.
    pub last_known_marker: Option<String>,
}

/// Structured response from `check_started`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartedEvidence {
    /// Scoped checks set this only when the event proves that the requested batch started.
    pub started: bool,
    /// For scoped positive evidence, the exact expected turn ID or the full batch ID.
    pub external_progress_marker: Option<String>,
    pub evidence: String,
}

/// Pluggable transport adapter trait.
#[async_trait]
pub trait CourierAdapter: Send + Sync {
    fn adapter_kind(&self) -> &'static str;
    async fn deliver(&self, req: &DeliverRequest) -> Result<AdapterDeliverOutcome>;
    async fn check_started(&self, req: &CheckStartedRequest) -> Result<StartedEvidence>;
}

/// Pure-ACK suppression configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PureAckRules {
    pub filename_patterns: Vec<String>,
    pub header_patterns: Vec<String>,
}

impl Default for PureAckRules {
    fn default() -> Self {
        Self {
            filename_patterns: vec![
                r"(?i)(?:^|[-_. ])(RECEIPT|ACK|PONG|NOTED)(?:[-_. ]|(?:\.[A-Za-z0-9._-]+)?$)".to_string()
            ],
            header_patterns: vec![
                r"(?im)^\s*(?:<!--\s*courier:pure-ack\s*-->|x-agent-courier-ack:\s*true|#\s*pure-ack\b)"
                    .to_string(),
            ],
        }
    }
}

impl AdapterDeliverOutcome {
    pub(crate) fn without_turn(kind: AdapterOutcomeKind, evidence: impl Into<String>) -> Self {
        Self { kind, turn_id: None, evidence: evidence.into() }
    }
}

impl StartedEvidence {
    pub(crate) fn pending(evidence: impl Into<String>) -> Self {
        Self { started: false, external_progress_marker: None, evidence: evidence.into() }
    }
}
