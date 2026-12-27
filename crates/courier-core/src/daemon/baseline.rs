//! Pin inbox baselines and fast-forward seen files.
use super::*;
use crate::config::CourierConfig;
use crate::fs_sec::open_regular_nofollow_ro;
use crate::ledger::CourierLedger;
use crate::scanner::scan_for_baseline;
use crate::{scan_inbox, ScanOutcome, ScannedFile};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;

/// Pin all currently eligible inbox versions. This path never constructs a transport.
pub fn capture_baseline(config_path: &Path, mailbox_id: &str) -> Result<usize> {
    capture_baseline_with_snapshot(config_path, mailbox_id, None)
}

/// An occupied inbox requires the version set already verified by the outgoing sender.
pub fn capture_baseline_with_snapshot(
    config_path: &Path,
    mailbox_id: &str,
    snapshot_path: Option<&Path>,
) -> Result<usize> {
    let config = CourierConfig::load_from_path(config_path)?;
    let target = config.target(mailbox_id)?;
    ensure_private_dir(&config.state_dir)?;
    // Another baseline holds this lock for a moment, a running daemon for good: wait a little.
    let lock_path = config.lock_file_path();
    let mut lock = ExclusiveFileLock::try_acquire(&lock_path)?;
    for _ in 0..40 {
        if lock.is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        lock = ExclusiveFileLock::try_acquire(&lock_path)?;
    }
    let Some(_instance_lock) = lock else {
        bail!("stop the running agent-courier daemon before capturing a baseline");
    };
    let inbox_dir = target.canonical_inbox()?;
    let expected = snapshot_path.map(read_baseline_snapshot).transpose()?;
    let files = scan_for_baseline(&inbox_dir, config.permission_policy, mailbox_id)?;
    match &expected {
        Some(expected) => compare_baseline_snapshot(expected, &files)?,
        None if !files.is_empty() || fs::read_dir(&inbox_dir)?.next().is_some() => {
            bail!("non-empty inbox requires baseline --snapshot with the verified filename and SHA-256 set");
        }
        None => {}
    }
    let mut ledger = CourierLedger::open(&config.state_dir)?;
    ledger.capture_baseline_for_directory(
        mailbox_id,
        &inbox_dir,
        &files,
        current_epoch_ms(),
        expected.is_some(),
    )?;
    Ok(files.len())
}

/// Per-mailbox summary for `fast-forward-seen`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FastForwardTargetCount {
    pub mailbox_id: String,
    pub total_scanned: usize,
    pub marked: usize,
    pub already_seen: usize,
}

/// Overall result of `fast_forward_seen`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FastForwardOutcome {
    pub dry_run: bool,
    pub targets: Vec<FastForwardTargetCount>,
}

/// Acquire the exclusive ledger lock and mark all currently present eligible inbox files as
/// seen/suppressed (`fast_forward_seen`) without sending any notifications.
pub fn fast_forward_seen(
    config_path: &Path,
    mailbox_id: Option<&str>,
    dry_run: bool,
) -> Result<FastForwardOutcome> {
    let config = CourierConfig::load_from_path(config_path)?;
    let selected: Vec<&TargetConfig> = match mailbox_id {
        Some(id) => vec![config.target(id)?],
        None => config.targets.iter().collect(),
    };
    if dry_run && (!config.state_dir.is_dir() || !config.ledger_db_path().is_file()) {
        bail!(
            "cannot dry-run fast-forward-seen: state directory or ledger.db does not exist at {}",
            config.state_dir.display()
        );
    }

    // Pre-validate and scan ALL selected target directories before modifying any target in the ledger
    // so a missing or unreadable directory on target #2 never partially commits target #1.
    let mut pre_scanned = Vec::with_capacity(selected.len());
    for target in selected {
        let inbox_dir = target.canonical_inbox()?;
        let files = match scan_inbox(&inbox_dir, config.permission_policy) {
            ScanOutcome::Available { files, .. } => files,
            ScanOutcome::Unavailable { reason, .. } => {
                bail!("cannot scan inbox for {}: {reason}", target.id);
            }
        };
        pre_scanned.push((target, files));
    }

    ensure_private_dir(&config.state_dir)?;
    let Some(_instance_lock) = ExclusiveFileLock::try_acquire(&config.lock_file_path())? else {
        bail!("stop the running agent-courier daemon before running fast-forward-seen");
    };
    let mut ledger = CourierLedger::open_existing(&config.state_dir)?;
    let now_ms = current_epoch_ms();
    let mut results = Vec::with_capacity(pre_scanned.len());
    for (target, files) in pre_scanned {
        let (marked, already_seen) =
            ledger.fast_forward_seen_for_directory(&target.id, &files, dry_run, now_ms)?;
        results.push(FastForwardTargetCount {
            mailbox_id: target.id.clone(),
            total_scanned: files.len(),
            marked,
            already_seen,
        });
    }

    Ok(FastForwardOutcome { dry_run, targets: results })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotFile {
    filename: String,
    sha256: String,
}

fn read_baseline_snapshot(path: &Path) -> Result<BTreeMap<String, String>> {
    const MAX_SNAPSHOT_BYTES: u64 = 16 * 1024 * 1024;
    let mut data = Vec::new();
    open_regular_nofollow_ro(path)
        .with_context(|| format!("cannot open baseline snapshot {}", path.display()))?
        .take(MAX_SNAPSHOT_BYTES + 1)
        .read_to_end(&mut data)?;
    if data.len() as u64 > MAX_SNAPSHOT_BYTES {
        bail!("baseline snapshot exceeds {MAX_SNAPSHOT_BYTES} bytes");
    }
    let versions: Vec<SnapshotFile> =
        serde_json::from_slice(&data).with_context(|| format!("invalid baseline snapshot {}", path.display()))?;
    let mut expected = BTreeMap::new();
    for SnapshotFile { filename, sha256 } in versions {
        if Path::new(&filename).file_name() != Some(std::ffi::OsStr::new(&filename))
            || filename.chars().any(char::is_control)
            || sha256.len() != 64
            || !sha256.bytes().all(|b| b.is_ascii_hexdigit())
        {
            bail!("invalid filename or SHA-256 in baseline snapshot: {filename:?}");
        }
        let hash = sha256.to_ascii_lowercase();
        if expected.insert(filename.clone(), hash).is_some() {
            bail!("duplicate filename in baseline snapshot: {filename:?}");
        }
    }
    Ok(expected)
}

fn compare_baseline_snapshot(expected: &BTreeMap<String, String>, files: &[ScannedFile]) -> Result<()> {
    let mut missing = expected.clone();
    let mut differences = Vec::new();
    for file in files {
        match missing.remove(&file.name) {
            None => differences.push(format!("added {:?}", file.name)),
            Some(hash) if hash != file.sha256 => {
                differences.push(format!("revised {:?}: expected {hash}, observed {}", file.name, file.sha256))
            }
            Some(_) => {}
        }
    }
    differences.extend(missing.keys().map(|name| format!("missing {name:?}")));
    differences.sort();
    if !differences.is_empty() {
        bail!("baseline snapshot mismatch: {}", differences.join("; "));
    }
    Ok(())
}
