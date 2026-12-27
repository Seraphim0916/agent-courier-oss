//! Offline maintenance. Do not use open_existing here: it can migrate and normalize rows.
use super::schema::scalar;
use super::{validate_existing_schema, INITIALIZED_MARKER};
use crate::fs_sec::{ensure_private_dir, node_identity, validate_safe_id, ExclusiveFileLock};
use crate::CourierConfig;
use anyhow::{ensure, Context, Result};
use rusqlite::backup::{Backup, StepResult};
use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use std::fs;
use std::path::{Path, PathBuf};

const READ: OpenFlags = OpenFlags::SQLITE_OPEN_READ_ONLY;

fn connect(path: &Path, mode: OpenFlags) -> Result<Connection> {
    let db = Connection::open_with_flags(path, mode | OpenFlags::SQLITE_OPEN_NOFOLLOW)?;
    db.busy_timeout(std::time::Duration::from_secs(2))?;
    Ok(db)
}

fn eligible_rows(db: &Connection, target: &str) -> Result<(i64, i64)> {
    // R5 requires a health owner even for completed, superseded and dropped batches.
    // Distinguish the active/unknown case for the operator, but never orphan history.
    let active: bool = scalar(
        db,
        "SELECT EXISTS(SELECT 1 FROM batches WHERE mailbox_id = ?1 AND
         (stage IS NULL OR stage NOT IN ('verified_started', 'delivery_uncertain', 'superseded', 'dropped')))",
        [target],
    )?;
    ensure!(!active, "target '{target}' has active or unknown batch stages");
    let sql = "SELECT EXISTS(SELECT 1 FROM batches WHERE mailbox_id = ?1)";
    ensure!(
        !scalar::<bool>(db, sql, [target])?,
        "target '{target}' owns terminal batch history; retain its health row"
    );
    Ok(db.query_row(
        "SELECT (SELECT count(*) FROM target_health WHERE mailbox_id = ?1),
                (SELECT count(*) FROM alert_events WHERE mailbox_id = ?1)",
        [target],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?)
}

// The caller holds BEGIN IMMEDIATE. Read via a second handle to include committed WAL
// frames without attempting a backup from a connection in a write transaction.
fn backup(db_path: &Path, dir: &Path, target: &str, rows: (i64, i64)) -> Result<PathBuf> {
    ensure_private_dir(dir)?;
    let (file, path) = tempfile::Builder::new()
        .prefix(&format!("prune-retired-{target}-"))
        .suffix(".db")
        .tempfile_in(dir)?
        .keep()?;
    let src = connect(db_path, READ)?;
    let mut dest = connect(&path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let result = Backup::new(&src, &mut dest)?.step(-1)?;
    ensure!(matches!(result, StepResult::Done), "incomplete SQLite backup");
    // Leave a standalone, checked database, without any dependency on a WAL sidecar.
    let journal: String = scalar(&dest, "PRAGMA journal_mode=DELETE", [])?;
    ensure!(journal == "delete", "backup is not self-contained");
    validate_existing_schema(&dest, true)?;
    ensure!(eligible_rows(&dest, target)? == rows, "backup row mismatch");
    dest.close().map_err(|(_, err)| err)?;
    file.sync_all()?;
    fs::File::open(dir)?.sync_all()?;
    // Persist the backups/ directory entry on the first run as well.
    fs::File::open(dir.parent().context("missing state directory")?)?.sync_all()?;
    Ok(path)
}

/// Preview by default. Apply to one explicitly named mailbox only under the daemon lock.
pub fn prune_retired(config_path: &Path, target: &str, apply: bool) -> Result<serde_json::Value> {
    validate_safe_id(target)?;
    let raw = fs::read_to_string(config_path).context("reading courier configuration")?;
    let cfg: CourierConfig = toml::from_str(&raw).map_err(|_| anyhow::anyhow!("invalid courier configuration"))?;
    cfg.validate()?;
    ensure!(!cfg.targets.is_empty(), "refusing an empty target roster");
    ensure!(!cfg.targets.iter().any(|t| t.id == target), "target '{target}' is still configured");
    ensure!(cfg.state_dir.symlink_metadata()?.is_dir(), "expected a real state directory");
    let state = cfg.state_dir.canonicalize()?;
    let marker = state.join("ledger-initialized");
    ensure!(
        marker.symlink_metadata()?.is_file() && fs::read(&marker)? == INITIALIZED_MARKER,
        "invalid ledger initialization marker"
    );
    let path = state.join("ledger.db");
    ensure!(path.symlink_metadata()?.is_file(), "expected a regular ledger");
    let identity = node_identity(&path)?;
    let _lock = if apply {
        // A lock file is written by the daemon lock helper. Never let an alias
        // of the database (or another file) be truncated through that path.
        #[cfg(unix)]
        if let Ok(meta) = cfg.lock_file_path().symlink_metadata() {
            use std::os::unix::fs::MetadataExt;
            ensure!(meta.is_file() && meta.nlink() == 1, "unsafe daemon lock");
        }
        Some(ExclusiveFileLock::try_acquire(&cfg.lock_file_path())?.context("courier daemon lock is held")?)
    } else {
        None
    };
    let (mode, behavior) = if apply {
        (OpenFlags::SQLITE_OPEN_READ_WRITE, TransactionBehavior::Immediate)
    } else {
        (READ, TransactionBehavior::Deferred)
    };
    let mut db = connect(&path, mode)?;
    if apply {
        db.execute_batch("PRAGMA synchronous = FULL; PRAGMA foreign_keys = ON;")?;
    }
    let tx = db.transaction_with_behavior(behavior)?;
    validate_existing_schema(&tx, true)?;
    let (health, alerts) = eligible_rows(&tx, target)?;
    super::membership::check_before_prune(&tx)?;
    let check_inputs = || -> Result<()> {
        ensure!(
            cfg.state_dir.canonicalize()? == state && node_identity(&path)? == identity,
            "ledger changed during prune"
        );
        ensure!(fs::read(config_path)? == raw.as_bytes(), "configuration changed during prune");
        Ok(())
    };
    check_inputs()?;
    let mut backup_path = None;
    if apply && health + alerts > 0 {
        let saved =
            backup(&path, &state.join("backups"), target, (health, alerts)).context("prune backup failed")?;
        check_inputs()?;
        let before = tx.total_changes();
        let removed_alerts = tx.execute("DELETE FROM alert_events WHERE mailbox_id = ?1", [target])?;
        let removed_health = tx.execute("DELETE FROM target_health WHERE mailbox_id = ?1", [target])?;
        ensure!(
            (removed_health as i64, removed_alerts as i64) == (health, alerts)
                && tx.total_changes() - before == (health + alerts) as u64,
            "unexpected prune changes; rolling back"
        );
        check_inputs()?;
        backup_path = Some(saved);
    }
    tx.commit()?;
    Ok(serde_json::json!({
        "target": target, "dry_run": !apply, "target_health": health, "alert_events": alerts, "backup_path": backup_path,
    }))
}
