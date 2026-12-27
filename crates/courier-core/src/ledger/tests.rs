use super::*;

/// The folder of a ledger with these mailboxes, after `sql` was run on it.
fn ledger_with(mailboxes: &[&str], sql: &str) -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    let mut ledger = CourierLedger::open(&state).unwrap();
    for id in mailboxes {
        ledger.ensure_target_row(id, 1).unwrap();
    }
    ledger.conn.execute_batch(sql).unwrap();
    (tmp, state)
}

#[test]
fn t20r5_opens_r3_ledger_with_parked_session_column() {
    // Existing rows stay NULL until a later park records the session.
    let (_tmp, state) = ledger_with(
        &["parked", "legacy"],
        "ALTER TABLE target_health ADD COLUMN parked_session_id TEXT;
         UPDATE target_health
           SET halted = 1, session_state = 'archived', consecutive_failures = 2;
         UPDATE target_health SET parked_session_id = 'session-r3' WHERE mailbox_id = 'parked';",
    );
    let mut ledger = CourierLedger::open(&state).unwrap();
    for (id, expected) in [("parked", Some("session-r3")), ("legacy", None)] {
        ledger.ensure_target_row(id, 2).unwrap();
        let inputs = ledger.alert_inputs(id).unwrap();
        assert!(inputs.halted);
        assert_eq!(inputs.session_state, "archived");
        assert_eq!(inputs.consecutive_failures, 2);
        let sql = "SELECT parked_session_id FROM target_health WHERE mailbox_id = ?1";
        let session: Option<String> = ledger.conn.query_row(sql, [id], |row| row.get(0)).unwrap();
        assert_eq!(session.as_deref(), expected);
    }
}

#[test]
fn t20_ledger_from_older_build_gains_new_health_columns() {
    // The other tables as they are now, `target_health` as an older build made it.
    let (_tmp, state) = ledger_with(
        &[],
        "DROP TABLE cutover_baselines;
         DROP TABLE target_health;
         CREATE TABLE target_health (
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
         INSERT INTO target_health (mailbox_id, consecutive_uncertain, halted)
         VALUES ('legacy', 2, 1);",
    );
    let sentinel = state.join("ledger-initialized");
    std::fs::rename(&sentinel, state.join("away")).unwrap();
    let mut ledger = CourierLedger::open(&state).unwrap();
    assert!(sentinel.is_file());
    let inputs = ledger.alert_inputs("legacy").unwrap();
    assert_eq!(inputs.session_state, "unknown");
    assert_eq!(inputs.consecutive_failures, 0);
    assert!(inputs.halted, "existing health rows are preserved");
    let failures = ledger.record_delivery_failure("legacy", "proven_not_sent", "x", 1);
    assert_eq!(failures.unwrap(), 1);
    // Re-opening an already migrated ledger is a no-op.
    drop(ledger);
    let inputs = CourierLedger::open(&state).unwrap().alert_inputs("legacy");
    assert_eq!(inputs.unwrap().consecutive_failures, 1);
}

#[test]
fn t20r2_downgrade_unhalt_lifts_a_session_park_consistently() {
    // What an older build's `unhalt` leaves behind: halted cleared, park state kept.
    let sql = "UPDATE target_health SET halted = 0, session_state = 'archived'";
    let (_tmp, state) = ledger_with(&["t"], sql);
    let ledger = CourierLedger::open(&state).unwrap();
    let inputs = ledger.alert_inputs("t").unwrap();
    assert!(!inputs.halted);
    assert_eq!(inputs.session_state, "unknown");
}

#[test]
fn t20r2_snapshot_from_older_daemon_deserializes() {
    let old = serde_json::json!({
        "mailbox_id": "t", "consecutive_uncertain": 0, "halted": false,
        "halted_at_ms": null, "halt_reason": null, "rate_used_in_window": 0,
        "rate_max_in_window": 20, "rate_limited": false, "skipped_private_total": 0,
        "skipped_ack_total": 0, "unavailable_scan_total": 0, "baseline_file_count": 0,
        "queued_batches": 0, "pending_confirm_batches": 0, "last_scan_status": "ok",
        "last_progress_marker": null, "updated_at_ms": 0
    });
    let snap: TargetHealthSnapshot = serde_json::from_value(old).unwrap();
    assert_eq!(snap.consecutive_failures, 0);
    assert_eq!(snap.session_state, "unknown");
}

#[test]
fn review_dropped_batch_blocks_baseline_capture_as_unsettled() -> Result<()> {
    let (tmp, state) = ledger_with(&["box"], "");
    let inbox = tmp.path().canonicalize()?.join("mail");
    fs::create_dir(&inbox)?;
    let file = BatchFileEntry {
        name: "REPORT-old.md".into(),
        path: inbox.join("REPORT-old.md"),
        sha256: "a".repeat(64),
        sha256_prefix: "a".repeat(16),
        size: 1,
        mtime_ns: 0,
        kind: crate::FileChangeKind::New,
    };
    let plan = crate::freeze_batch(&state, "box", &inbox, vec![file], 1)?;
    let mut ledger = CourierLedger::open_existing(&state)?;
    assert!(ledger.enqueue_frozen_batch(&plan, 1_000)?);
    let blocked = |ledger: &mut CourierLedger, at| -> Result<()> {
        let err = ledger
            .capture_baseline_for_directory("box", &inbox, &[], at, true)
            .unwrap_err();
        assert!(err.to_string().contains("unsettled batches"), "{err}");
        assert_eq!(ledger.pinned_baseline_directory("box")?, None);
        Ok(())
    };
    blocked(&mut ledger, 2_000)?;

    // Reopen the persisted state left by the retired drop_queued_batches command.
    let dropped = ledger.conn.execute(
        "UPDATE batches SET stage='dropped', updated_at_ms=3000
         WHERE batch_id=?1 AND stage='queued'",
        [&plan.batch_id],
    )?;
    assert_eq!(dropped, 1);
    drop(ledger);
    blocked(&mut CourierLedger::open_existing(&state)?, 4_000)
}
