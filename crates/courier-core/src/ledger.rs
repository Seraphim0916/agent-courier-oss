//! Single transactional SQLite WAL ledger enforcing Invariants (2), (4), (5), (6), and (7).

mod membership;
mod prune;
mod queue;

pub use prune::prune_retired;

use std::cell::Cell;
use std::fs;
use std::path::{Path, PathBuf};

use crate::fs_sec::{atomic_write_private, ensure_private_dir, node_identity, validate_safe_id, NodeIdentity};
use crate::{BatchFileEntry, DeliveryStage, ScannedFile, SkippedPrivateMeta};
use anyhow::{bail, Context, Result};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

pub(super) const MAX_RETAINED_TRANSITIONS_PER_MAILBOX: usize = 500;
const INITIALIZED_MARKER: &[u8] = b"agent-courier ledger\n";

pub(crate) fn receipt_matches(marker: Option<&str>, turn_id: Option<&str>, batch_id: &str) -> bool {
    marker.is_some_and(|m| !m.trim().is_empty() && (Some(m) == turn_id || m == batch_id))
}

/// Recorded transition in the 4-tier delivery evidence chain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageTransitionRecord {
    pub id: i64,
    pub batch_id: String,
    pub mailbox_id: String,
    pub from_stage: Option<DeliveryStage>,
    pub to_stage: DeliveryStage,
    pub evidence: String,
    pub transitioned_at_ms: i64,
}

/// Per-target health and circuit-breaker status snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetHealthSnapshot {
    pub mailbox_id: String,
    pub consecutive_uncertain: u32,
    /// Attempts in a row that did not prove delivery (busy defers excluded).
    /// Defaulted so a status reply from an older daemon still deserializes.
    #[serde(default)]
    pub consecutive_failures: u32,
    /// `unknown` | `ok` | `busy` | `waiting_on_user` | `not_loaded` | `not_found` | `archived`.
    #[serde(default = "default_session_state")]
    pub session_state: String,
    pub halted: bool,
    pub halted_at_ms: Option<i64>,
    pub halt_reason: Option<String>,
    pub rate_used_in_window: usize,
    pub rate_max_in_window: usize,
    pub rate_limited: bool,
    pub skipped_private_total: u64,
    pub skipped_ack_total: u64,
    pub unavailable_scan_total: u64,
    pub baseline_file_count: usize,
    pub queued_batches: usize,
    pub pending_confirm_batches: usize,
    pub last_scan_status: String,
    pub last_progress_marker: Option<String>,
    pub updated_at_ms: i64,
}

fn default_session_state() -> String {
    "unknown".to_string()
}

/// Stored batch row fetched for dispatch or start-confirmation recheck.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingBatchRow {
    pub batch_id: String,
    pub mailbox_id: String,
    pub stage: DeliveryStage,
    pub pointer_text: String,
    pub manifest_path: PathBuf,
    pub files: Vec<BatchFileEntry>,
    pub attempts: u32,
    pub next_retry_at_ms: i64,
    pub turn_id: Option<String>,
    pub updated_at_ms: i64,
}

/// Decision returned by the rolling-window rate limiter + minimum send interval check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RateLimitDecision {
    Allowed { used: usize, max_sends: usize },
    MinIntervalSpacing { remaining_ms: i64 },
    Throttled { used: usize, max_sends: usize, emit_single_warning: bool },
}

/// Input parameters for evaluating a clean directory scan against the SQLite ledger.
pub struct ScanEvalInput<'a> {
    pub mailbox_id: &'a str,
    pub files: &'a [ScannedFile],
    pub skipped_private_items: &'a [SkippedPrivateMeta],
    pub pure_ack_flags: &'a [bool],
    pub revision_hold_secs: u64,
    pub initial_baseline_max_age_secs: u64,
    pub max_notify_age_secs: Option<u64>,
    pub now_ms: i64,
}

/// Preview/result of manual `unhalt`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnhaltOutcome {
    pub mailbox_id: String,
    pub was_halted: bool,
    pub previous_consecutive_uncertain: u32,
    pub dry_run: bool,
    pub backup_path: Option<PathBuf>,
}

/// Embedded SQLite WAL ledger.
pub struct CourierLedger {
    state_dir: PathBuf,
    conn: Connection,
    identity: NodeIdentity,
    ledger_size: Cell<u64>,
    fault_before_failure_accounting: bool,
}

impl CourierLedger {
    pub fn open(state_dir: &Path) -> Result<Self> {
        Self::open_inner(state_dir, true)
    }

    /// Runtime entry points require a ledger prepared by the operator.
    pub fn open_existing(state_dir: &Path) -> Result<Self> {
        Self::open_inner(state_dir, false)
    }

    fn open_inner(state_dir: &Path, allow_initialize: bool) -> Result<Self> {
        let db_path = state_dir.join("ledger.db");
        let initialized_path = state_dir.join("ledger-initialized");
        let recovery = || ledger_recovery_message(&db_path);
        let stat = |path: &Path| match fs::symlink_metadata(path) {
            Ok(meta) => Ok(Some(meta)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err).with_context(recovery),
        };
        let initialized = match stat(&initialized_path)? {
            None => false,
            Some(meta)
                if meta.is_file()
                    && meta.len() == INITIALIZED_MARKER.len() as u64
                    && fs::read(&initialized_path).with_context(recovery)? == INITIALIZED_MARKER =>
            {
                true
            }
            Some(_) => bail!("{}; ledger initialization marker is invalid", recovery()),
        };
        let exists = match stat(&db_path)? {
            Some(meta) if meta.is_file() && meta.len() >= 100 => true,
            Some(_) => bail!("{}; ledger is truncated or not a regular file", recovery()),
            None if !allow_initialize
                || initialized
                || stat(&state_dir.join("ledger.db-wal"))?.is_some()
                || stat(&state_dir.join("ledger.db-shm"))?.is_some() =>
            {
                bail!("{}; ledger file is missing", recovery())
            }
            None => false,
        };
        ensure_private_dir(state_dir)?;
        let mut flags =
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        if !exists {
            // Publish the guard before creating SQLite, so interrupted initialization fails closed.
            atomic_write_private(&initialized_path, INITIALIZED_MARKER, 0o600)?;
            flags |= OpenFlags::SQLITE_OPEN_CREATE;
        }
        // Resolve trusted directory aliases (including macOS /tmp) while refusing a
        // symlink at the ledger itself with SQLITE_OPEN_NOFOLLOW.
        let canonical_db_path = fs::canonicalize(state_dir).with_context(recovery)?.join("ledger.db");
        let conn = Connection::open_with_flags(&canonical_db_path, flags).with_context(recovery)?;
        if exists {
            validate_existing_schema(&conn, initialized).with_context(recovery)?;
        }
        #[cfg(unix)]
        {
            fs::set_permissions(&db_path, fs::Permissions::from_mode(0o600))?;
        }
        conn.busy_timeout(std::time::Duration::from_millis(5_000))?;
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = FULL;
            PRAGMA foreign_keys = ON;
            PRAGMA busy_timeout = 5000;

            CREATE TABLE IF NOT EXISTS target_health (
                mailbox_id TEXT PRIMARY KEY,
                baseline_initialized INTEGER NOT NULL DEFAULT 0,
                consecutive_uncertain INTEGER NOT NULL DEFAULT 0,
                halted INTEGER NOT NULL DEFAULT 0,
                halted_at_ms INTEGER,
                halt_reason TEXT,
                rate_limit_warned INTEGER NOT NULL DEFAULT 0,
                skipped_private_total INTEGER NOT NULL DEFAULT 0,
                skipped_ack_total INTEGER NOT NULL DEFAULT 0,
                unavailable_scan_total INTEGER NOT NULL DEFAULT 0,
                last_scan_status TEXT NOT NULL DEFAULT 'init',
                last_progress_marker TEXT,
                updated_at_ms INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS cutover_baselines (
                mailbox_id TEXT PRIMARY KEY,
                captured_at_ms INTEGER NOT NULL,
                versions_json TEXT NOT NULL,
                inbox_dir TEXT
            );

            CREATE TABLE IF NOT EXISTS seen_files (
                mailbox_id TEXT NOT NULL,
                filename TEXT NOT NULL,
                sha256 TEXT NOT NULL,
                size INTEGER NOT NULL,
                mtime_ns INTEGER NOT NULL,
                first_seen_ms INTEGER NOT NULL,
                last_notified_ms INTEGER,
                disposition TEXT NOT NULL,
                PRIMARY KEY (mailbox_id, filename)
            );

            CREATE TABLE IF NOT EXISTS processed_digests (
                mailbox_id TEXT NOT NULL,
                filename TEXT NOT NULL,
                sha256 TEXT NOT NULL,
                disposition TEXT NOT NULL,
                batch_id TEXT,
                recorded_at_ms INTEGER NOT NULL,
                PRIMARY KEY (mailbox_id, filename, sha256)
            );

            CREATE TABLE IF NOT EXISTS batches (
                batch_id TEXT PRIMARY KEY,
                mailbox_id TEXT NOT NULL,
                stage TEXT NOT NULL,
                pointer_text TEXT NOT NULL,
                manifest_path TEXT NOT NULL,
                files_json TEXT NOT NULL,
                attempts INTEGER NOT NULL DEFAULT 0,
                next_retry_at_ms INTEGER NOT NULL DEFAULT 0,
                turn_id TEXT,
                created_at_ms INTEGER NOT NULL,
                updated_at_ms INTEGER NOT NULL
            );

            -- The health snapshot counts by stage for every mailbox at every tick; without this
            -- each count reads the whole table from disk.
            CREATE INDEX IF NOT EXISTS idx_batches_mailbox_stage ON batches(mailbox_id, stage);

            -- Immutable even when an earlier, never-sent digest is queued again.
            CREATE TABLE IF NOT EXISTS queue_occurrences (
                id INTEGER PRIMARY KEY, mailbox_id TEXT NOT NULL, filename TEXT NOT NULL,
                sha256 TEXT NOT NULL, batch_id TEXT NOT NULL, recorded_at_ms INTEGER NOT NULL,
                UNIQUE(batch_id, filename)
            );
            CREATE INDEX IF NOT EXISTS idx_occurrence_history ON queue_occurrences(mailbox_id,filename,id);
            CREATE TABLE IF NOT EXISTS queue_supersessions (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                mailbox_id TEXT NOT NULL, filename TEXT NOT NULL, batch_id TEXT NOT NULL,
                prior_sha256 TEXT NOT NULL, replacement_sha256 TEXT, recorded_at_ms INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS stage_transitions (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                batch_id TEXT NOT NULL,
                mailbox_id TEXT NOT NULL,
                from_stage TEXT,
                to_stage TEXT NOT NULL,
                evidence TEXT NOT NULL,
                transitioned_at_ms INTEGER NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_stage_transitions_batch ON stage_transitions(batch_id);

            CREATE TABLE IF NOT EXISTS rate_events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                mailbox_id TEXT NOT NULL,
                batch_id TEXT NOT NULL,
                sent_at_ms INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_rate_events_mailbox_time
                ON rate_events(mailbox_id, sent_at_ms);

            CREATE TABLE IF NOT EXISTS skipped_private_files (
                mailbox_id TEXT NOT NULL,
                filename TEXT NOT NULL,
                mode INTEGER NOT NULL,
                size INTEGER NOT NULL,
                mtime_ns INTEGER NOT NULL,
                recorded_at_ms INTEGER NOT NULL,
                PRIMARY KEY (mailbox_id, filename, mode, size, mtime_ns)
            );

            CREATE TABLE IF NOT EXISTS alert_events (
                mailbox_id TEXT NOT NULL,
                kind TEXT NOT NULL,
                first_at_ms INTEGER NOT NULL,
                last_emitted_ms INTEGER,
                emit_count INTEGER NOT NULL DEFAULT 0,
                resolved_at_ms INTEGER,
                PRIMARY KEY (mailbox_id, kind)
            );
            ",
        )?;
        // `CREATE TABLE IF NOT EXISTS` never adds columns to a ledger created by an older build.
        for column in [
            "consecutive_failures INTEGER NOT NULL DEFAULT 0",
            "session_state TEXT NOT NULL DEFAULT 'unknown'",
            "session_state_since_ms INTEGER",
            "last_failure_evidence TEXT",
            "last_failure_kind TEXT",
            "manual_dispatch_hold INTEGER NOT NULL DEFAULT 0",
            "queue_retry_ms INTEGER NOT NULL DEFAULT 0",
        ] {
            ensure_column(&conn, "target_health", column)?;
        }
        for (table, column) in [
            ("batches", "rate_reservation_id INTEGER"),
            ("batches", "queue_seq INTEGER"),
            // Legacy pins have no verified directory. Leave them NULL until explicitly re-pinned.
            ("cutover_baselines", "inbox_dir TEXT"),
            ("alert_events", "pending_tag TEXT"),
            ("alert_events", "pending_name TEXT"),
            ("alert_events", "pending_body TEXT"),
            ("alert_events", "pending_dest TEXT"),
        ] {
            ensure_column(&conn, table, column)?;
        }
        membership::initialize(&conn)?;
        if exists && !initialized {
            atomic_write_private(&initialized_path, INITIALIZED_MARKER, 0o600)?;
        }
        Ok(Self {
            state_dir: state_dir.to_path_buf(),
            conn,
            identity: node_identity(&db_path).with_context(recovery)?,
            ledger_size: Cell::new(fs::metadata(&db_path).with_context(recovery)?.len()),
            fault_before_failure_accounting: false,
        })
    }

    pub(crate) fn verify_ledger_file(&self) -> Result<()> {
        let path = self.state_dir.join("ledger.db");
        let recovery = || ledger_recovery_message(&path);
        let meta = fs::symlink_metadata(&path).with_context(recovery)?;
        if !meta.is_file()
            || meta.len() < self.ledger_size.get()
            || node_identity(&path).with_context(recovery)? != self.identity
        {
            bail!("{}; ledger removed, replaced, or truncated while open", recovery());
        }
        self.ledger_size.set(meta.len());
        Ok(())
    }

    /// Write a pretty-printed private JSON file under `<state_dir>/<dir>/`.
    fn write_json(&self, dir: &str, name: String, value: &serde_json::Value) -> Result<PathBuf> {
        let path = self.state_dir.join(dir).join(name);
        atomic_write_private(&path, format!("{value:#}").as_bytes(), 0o600)?;
        Ok(path)
    }
}

mod alerts;
mod dispatch;
mod schema;
mod seen;
mod settle;
mod status;

use schema::{ensure_column, ledger_recovery_message};

pub use alerts::{AlertEventRecord, AlertInputs};
pub(crate) use schema::{truncate_chars, validate_existing_schema};

#[cfg(test)]
mod tests;
