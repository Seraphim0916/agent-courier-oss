//! Offline schedules over the real SQLite journal. A "step" is one frozen batch.
use courier_core::{
    freeze_batch, scan_inbox, scan_inbox_with_flags_hook, BatchFileEntry, CourierLedger, FileChangeKind,
    PermissionPolicy, ScanOutcome,
};
use std::{collections::HashSet, fs, os::unix::fs::PermissionsExt};
use tempfile::tempdir;

#[test]
fn clouddocs_empty_then_materialized() {
    let tmp = tempdir().unwrap();
    let inbox = tmp.path().join("CloudDocs");
    fs::create_dir(&inbox).unwrap();
    let file = inbox.join("TASK-01.md");
    fs::write(&file, []).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    let policy = PermissionPolicy::default();
    assert!(
        matches!(scan_inbox(&inbox,policy), ScanOutcome::Available{skipped_empty:1, files,..} if files.is_empty())
    );
    fs::write(&file, "mock").unwrap();
    assert!(matches!(scan_inbox_with_flags_hook(&inbox,policy,|_,_|0x40000000),
        ScanOutcome::Available{skipped_dataless:1,files,..} if files.is_empty()));
    let moved = tmp.path().join("moved");
    fs::rename(&inbox, &moved).unwrap();
    assert!(matches!(scan_inbox(&inbox, policy), ScanOutcome::Unavailable { .. }));
    assert!(matches!(scan_inbox(&moved,policy), ScanOutcome::Available{files,..} if files.len()==1));
}

#[test]
fn recovery_first() -> anyhow::Result<()> {
    schedules(0..86)
}

#[test]
fn recovery_second() -> anyhow::Result<()> {
    schedules(86..171)
}

#[test]
fn recovery_third() -> anyhow::Result<()> {
    schedules(171..256)
}

fn schedules(seeds: std::ops::Range<u64>) -> anyhow::Result<()> {
    for seed in seeds {
        let mut x = seed + 1;
        let mut draw = |n: usize| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as usize % n
        };
        let tmp = tempdir()?;
        let dir = tmp.path().join("state");
        let mut db = CourierLedger::open(&dir)?;
        db.ensure_target_row("mock", 1)?;
        let mut plans = Vec::new();
        for i in 0..(3 + draw(5)) {
            let name = format!("TASK-{i}.md");
            let entry = BatchFileEntry {
                path: tmp.path().join(&name),
                name,
                sha256: format!("{i:064x}"),
                sha256_prefix: format!("{i:064x}")[..16].into(),
                size: 1,
                mtime_ns: i as i64,
                kind: FileChangeKind::New,
            };
            plans.push(freeze_batch(&dir, "mock", tmp.path(), vec![entry], 15)?);
        }
        let mut effects = HashSet::new();
        // Interleave first receipt and retries, then lose the process before ACK.
        let mut receipts: Vec<_> = (0..plans.len()).collect();
        for _ in 0..12 {
            let pos = draw(receipts.len() + 1);
            receipts.insert(pos, draw(plans.len()));
        }
        let crash = draw(receipts.len());
        for (index, i) in receipts.into_iter().enumerate() {
            let plan = &plans[i];
            if db.enqueue_frozen_batch(plan, 2)? {
                assert!(effects.insert(plan.batch_id.clone()), "duplicate seed={seed} step={i}");
            }
            if index == crash {
                drop(db);
                db = CourierLedger::open_existing(&dir)?;
                assert!(!db.enqueue_frozen_batch(plan, 3)?, "redelivery seed={seed}");
            }
        }
        assert_eq!(effects.len(), plans.len(), "seed={seed}");
        let old = &plans[0].batch_id;
        let new = &plans[1].batch_id;
        db.mark_transport_accepted(old, Some("round-n"), "mock", 4)?;
        db.mark_delivery_uncertain(old, "timeout", 3, 5)?;
        db.mark_transport_accepted(new, Some("round-next"), "mock", 6)?;
        for _ in 0..1 + draw(4) {
            let late = db.mark_verified_started(old, Some("round-n"), "late", 7).unwrap_err();
            assert_eq!(late.to_string(), format!("cannot settle batch {old} from delivery_uncertain"));
            let waiting = db.pending_confirm_batches("mock")?;
            assert_eq!(waiting.len(), 1, "seed={seed}");
            assert_eq!(&waiting[0].batch_id, new, "stale ACK seed={seed}");
        }
        db.mark_verified_started(new, Some("round-next"), "current", 8)?;
        let mut pending: Vec<_> = plans[2..].iter().map(|p| p.batch_id.clone()).collect();
        // Kill/reopen at every partial boundary. Compare the *entire* queue
        // with the reference set before choosing the next ready step.
        loop {
            drop(db);
            db = CourierLedger::open_existing(&dir)?;
            let ready = db.next_ready_batches("mock", 100)?;
            assert_eq!(ready.len(), pending.len(), "seed={seed}");
            assert_eq!(
                ready.iter().map(|r| &r.batch_id).collect::<HashSet<_>>(),
                pending.iter().collect::<HashSet<_>>(),
                "resume seed={seed}"
            );
            if pending.is_empty() {
                break;
            }
            let id = pending.swap_remove(draw(pending.len()));
            db.mark_verified_started(&id, None, "step", 9)?;
            assert!(!db.enqueue_frozen_batch(&plans[draw(plans.len())], 10)?, "seed={seed}");
        }
    }
    Ok(())
}
