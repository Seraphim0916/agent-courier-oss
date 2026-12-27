//! Schema checks and small SQL helpers shared by ledger modules.
use crate::{BatchFileEntry, DeliveryStage};
use anyhow::{bail, ensure, Result};
use rusqlite::{params, types::FromSql, Connection, OptionalExtension, Params};
use std::path::Path;

/// The single column of a query that always yields a row.
pub(super) fn scalar<T: FromSql>(db: &Connection, sql: &str, args: impl Params) -> Result<T> {
    Ok(db.query_row(sql, args, |r| r.get(0))?)
}

/// Append one step of a batch to the delivery evidence chain.
pub(super) fn record_transition(
    db: &Connection,
    batch_id: &str,
    mailbox_id: &str,
    from: Option<&str>,
    to: &str,
    evidence: &str,
    now_ms: i64,
) -> Result<()> {
    db.execute(
        "INSERT INTO stage_transitions (batch_id, mailbox_id, from_stage, to_stage, evidence, transitioned_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![batch_id, mailbox_id, from, to, evidence, now_ms],
    )?;
    Ok(())
}

pub(super) fn ensure_health_row(db: &Connection, mailbox_id: &str, now_ms: i64) -> Result<()> {
    db.execute(
        "INSERT INTO target_health (mailbox_id, updated_at_ms) VALUES (?1, ?2)
         ON CONFLICT(mailbox_id) DO NOTHING",
        params![mailbox_id, now_ms],
    )?;
    Ok(())
}

pub(super) fn unsettled_batches(db: &Connection, mailbox_id: &str) -> Result<bool> {
    scalar(
        db,
        "SELECT EXISTS(SELECT 1 FROM batches WHERE mailbox_id = ?1 AND stage NOT IN ('verified_started','superseded'))",
        [mailbox_id],
    )
}

pub(super) fn last_occurrence(db: &Connection) -> Result<i64> {
    let sql = "SELECT COALESCE(MAX(id),0) FROM queue_occurrences";
    scalar(db, sql, [])
}

/// Decode a `files_json` column.
pub(super) fn files_column(r: &rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<Vec<BatchFileEntry>> {
    serde_json::from_str(&r.get::<_, String>(idx)?).map_err(|_| rusqlite::Error::InvalidQuery)
}

pub(super) fn cutover_baseline_directory(conn: &Connection, mailbox_id: &str) -> Result<Option<Option<String>>> {
    Ok(conn
        .query_row("SELECT inbox_dir FROM cutover_baselines WHERE mailbox_id = ?1", params![mailbox_id], |row| {
            row.get(0)
        })
        .optional()?)
}

pub(super) fn repin_instructions(mailbox_id: &str) -> String {
    format!(
        "use a new mailbox ID, or stop the daemon, reconcile unsettled sends, and run baseline --target {mailbox_id} --snapshot <verified-snapshot>"
    )
}

pub(super) fn ledger_recovery_message(path: &Path) -> String {
    format!(
        "ledger unavailable at {}: stop delivery; \
         preserve the state directory and restore a verified SQLite backup (including its WAL if applicable). \
         Reconcile unresolved sends before restarting; \
         use baseline --target only for deliberate first-time initialization",
        path.display()
    )
}

pub(crate) fn validate_existing_schema(conn: &Connection, initialized: bool) -> Result<()> {
    let checked: String = scalar(conn, "PRAGMA quick_check", [])?;
    ensure!(checked == "ok", "SQLite integrity check failed: {checked}");
    // All base tables and columns from the supported pre-cutover ledger must
    // already exist. Migrations only add columns with documented defaults.
    for table in [
        "target_health mailbox_id baseline_initialized consecutive_uncertain halted halted_at_ms halt_reason rate_limit_warned skipped_private_total skipped_ack_total unavailable_scan_total last_scan_status last_progress_marker updated_at_ms",
        "seen_files mailbox_id filename sha256 size mtime_ns first_seen_ms last_notified_ms disposition",
        "processed_digests mailbox_id filename sha256 disposition batch_id recorded_at_ms",
        "batches batch_id mailbox_id stage pointer_text manifest_path files_json attempts next_retry_at_ms turn_id created_at_ms updated_at_ms",
        "stage_transitions id batch_id mailbox_id from_stage to_stage evidence transitioned_at_ms",
        "rate_events id mailbox_id batch_id sent_at_ms",
        "skipped_private_files mailbox_id filename mode size mtime_ns recorded_at_ms",
        "alert_events mailbox_id kind first_at_ms last_emitted_ms emit_count resolved_at_ms",
    ] {
        validate_table_columns(conn, table)?;
    }
    let has_cutover_table: bool = scalar(
        conn,
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'cutover_baselines')",
        [],
    )?;
    if has_cutover_table && !initialized {
        bail!("cutover ledger is missing its initialization marker");
    }
    if initialized {
        for table in [
            "cutover_baselines mailbox_id captured_at_ms versions_json",
            "batches rate_reservation_id",
            "target_health manual_dispatch_hold",
        ] {
            validate_table_columns(conn, table)?;
        }
    }
    Ok(())
}

/// `spec` is a table name followed by the columns it must have.
fn validate_table_columns(conn: &Connection, spec: &str) -> Result<()> {
    let (table, required) = spec.split_once(' ').unwrap_or((spec, ""));
    let mut stmt = conn.prepare(
        "SELECT p.name FROM sqlite_schema AS s, pragma_table_info(s.name) AS p
         WHERE s.type = 'table' AND s.name = ?1",
    )?;
    let columns = stmt.query_map([table], |row| row.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    if columns.is_empty() {
        bail!("missing core ledger table {table}");
    }
    for name in required.split_whitespace() {
        if !columns.iter().any(|column| column == name) {
            bail!("missing required ledger column {table}.{name}");
        }
    }
    Ok(())
}

/// Return a batch to the queue after an attempt that sent nothing, and free its rate slot.
pub(super) fn requeue(
    tx: &Connection,
    batch_id: &str,
    mailbox_id: &str,
    stage: &str,
    evidence: &str,
    now_ms: i64,
    backoff_ms: i64,
) -> Result<()> {
    if stage == "dispatching" {
        let removed = tx.execute(
            "DELETE FROM rate_events WHERE batch_id = ?1 AND id =
             (SELECT rate_reservation_id FROM batches WHERE batch_id = ?1)",
            [batch_id],
        )?;
        ensure!(removed == 1, "missing rate reservation for dispatching batch {batch_id}");
    } else if stage != "queued" {
        bail!("cannot requeue batch {batch_id} from {stage}");
    }
    tx.execute(
        "UPDATE batches SET stage = 'queued', rate_reservation_id = NULL,
             attempts = attempts + 1, next_retry_at_ms = ?2, updated_at_ms = ?3
         WHERE batch_id = ?1",
        params![batch_id, now_ms.saturating_add(backoff_ms), now_ms],
    )?;
    record_transition(tx, batch_id, mailbox_id, Some(stage), "queued", evidence, now_ms)
}

/// `definition` is a column name followed by its type and default.
pub(super) fn ensure_column(conn: &Connection, table: &str, definition: &str) -> Result<()> {
    // Check and add inside one write transaction so two processes opening an old ledger at the
    // same time cannot both decide the column is missing; a lost race is still tolerated.
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let result = (|| -> Result<()> {
        let column = definition.split(' ').next();
        let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let exists = stmt
            .query_map([], |r| r.get::<_, String>(1))?
            .filter_map(|c| c.ok())
            .any(|c| Some(c.as_str()) == column);
        if exists {
            return Ok(());
        }
        match conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {definition};")) {
            Err(err) if !err.to_string().contains("duplicate column name") => Err(err.into()),
            _ => Ok(()),
        }
    })();
    if result.is_ok() {
        conn.execute_batch("COMMIT")?;
    } else {
        let _ = conn.execute_batch("ROLLBACK");
    }
    result
}

const PARKED_STATES_SQL: &str = "('not_found', 'archived')";

/// Record the observed session state inside a transaction. A session park (`not_found` /
/// `archived`) is never overwritten here; only unhalt, a session-id change or a new park may.
pub(super) fn tx_set_session_state(tx: &Connection, mailbox_id: &str, state: &str, now_ms: i64) -> Result<()> {
    tx.execute(
        &format!(
            "UPDATE target_health
             SET session_state_since_ms = CASE WHEN session_state = ?2
                                               THEN COALESCE(session_state_since_ms, ?3)
                                               ELSE ?3 END,
                 session_state = ?2
             WHERE mailbox_id = ?1 AND session_state NOT IN {PARKED_STATES_SQL}"
        ),
        params![mailbox_id, state, now_ms],
    )?;
    Ok(())
}

pub(super) fn tx_record_failure(tx: &Connection, mailbox_id: &str, kind: &str, evidence: &str) -> Result<()> {
    tx.execute(
        "UPDATE target_health
         SET consecutive_failures = consecutive_failures + 1,
             last_failure_kind = ?2,
             last_failure_evidence = ?3
         WHERE mailbox_id = ?1",
        params![mailbox_id, kind, truncate_chars(evidence, 400)],
    )?;
    Ok(())
}

pub(crate) fn truncate_chars(raw: &str, max: usize) -> String {
    if raw.chars().count() <= max {
        return raw.to_string();
    }
    let kept: String = raw.chars().take(max.saturating_sub(1)).collect();
    kept + "…"
}

pub(super) fn str_to_stage(raw: &str) -> DeliveryStage {
    match raw {
        "queued" => DeliveryStage::Queued,
        "dispatching" => DeliveryStage::Dispatching,
        "transport_accepted" => DeliveryStage::TransportAccepted,
        "verified_started" => DeliveryStage::VerifiedStarted,
        _ => DeliveryStage::DeliveryUncertain,
    }
}
