//! Inbox directory scanner enforcing Invariants (1), (2), and (3).

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use crate::downloads::DatalessFile;
use crate::fs_sec::{
    hash_and_preview_nofollow, metadata_passes_fd_security, platform_file_flags, FileFingerprint,
    MACOS_SF_DATALESS,
};
use crate::{PermissionPolicy, ScanOutcome, ScannedFile, SkippedPrivateMeta};
use anyhow::{bail, Result};
use std::os::unix::fs::{MetadataExt, PermissionsExt};

const HEADER_PREVIEW_CAP: usize = 512;

/// A file changed less than this long before it was read is read again next time: two writes
/// within one step of the filesystem clock would carry the same change time.
const SETTLED_NS: i128 = 2_000_000_000;

/// Contents already read in earlier scans of one inbox, so that an unchanged file is not read and
/// hashed again on every tick. An entry holds only while the whole [`FileFingerprint`] (device,
/// inode, size, modification and change time, mode, owner, links) is the same. All security gates
/// still run on fresh metadata before an entry is used.
#[derive(Debug, Default)]
pub struct ScanCache {
    files: HashMap<String, (FileFingerprint, ScannedFile)>,
    /// Files opened and hashed since this cache was made.
    pub files_read: u64,
    /// Files the last scan found listed but not downloaded; they are never opened.
    pub dataless: Vec<DatalessFile>,
}

/// Returns `true` if a filename represents a hidden file, cloud placeholder, editor swap,
/// backup, or incomplete temporary download that must never trigger delivery.
pub(crate) fn is_ignored_temp_or_cloud_name(name: &str) -> bool {
    if name.is_empty() || name.starts_with('.') || name.ends_with('~') {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    const SUFFIXES: [&str; 6] = [".icloud", ".tmp", ".part", ".swp", ".crdownload", ".download"];
    SUFFIXES.iter().any(|suffix| lower.ends_with(suffix)) || lower.contains(".tmp.") || lower.contains(".bak")
}

/// Checks whether POSIX mode bits satisfy the configured permission gate.
pub(crate) fn mode_passes_policy(mode: u32, policy: PermissionPolicy) -> bool {
    let perm = mode & 0o777;
    match policy {
        PermissionPolicy::RequirePublicOrGroupRead => (perm & 0o400) != 0 && (perm & 0o044) != 0,
        PermissionPolicy::AllowOwnerRead => (perm & 0o400) != 0,
    }
}

/// Scan an inbox directory using OS metadata flags (`SF_DATALESS` on macOS).
pub fn scan_inbox(dir: &Path, policy: PermissionPolicy) -> ScanOutcome {
    scan_inbox_with_flags_hook(dir, policy, |_path, _meta| 0)
}

/// Like [`scan_inbox`], but reads only files that are new or changed since the last scan with `cache`.
pub fn scan_inbox_cached(dir: &Path, policy: PermissionPolicy, cache: &mut ScanCache) -> ScanOutcome {
    scan(dir, policy, |_path, _meta| 0, Some(cache))
}

/// Scan an inbox directory with an injectable flags hook (used for deterministic cross-platform
/// testing of `SF_DATALESS` `0x40000000` cloud placeholder filtering).
pub fn scan_inbox_with_flags_hook(
    dir: &Path,
    policy: PermissionPolicy,
    extra_flags_fn: impl Fn(&Path, &fs::Metadata) -> u32,
) -> ScanOutcome {
    scan(dir, policy, extra_flags_fn, None)
}

/// The files of an inbox that is to be pinned; refuses while anything in it cannot be read.
pub(crate) fn scan_for_baseline(
    dir: &Path,
    policy: PermissionPolicy,
    mailbox_id: &str,
) -> Result<Vec<ScannedFile>> {
    match scan_inbox(dir, policy) {
        ScanOutcome::Available {
            files, skipped_dataless, skipped_unstable, skipped_cloud_placeholders, ..
        } => {
            let unhydrated = skipped_dataless + skipped_cloud_placeholders;
            if unhydrated + skipped_unstable > 0 {
                bail!(
                    "cannot capture baseline: {unhydrated} unhydrated and {skipped_unstable} unstable files; stabilize the inbox and retry"
                );
            }
            Ok(files)
        }
        ScanOutcome::Unavailable { reason, .. } => {
            bail!("cannot capture baseline for {mailbox_id}: {reason}")
        }
    }
}

fn scan(
    dir: &Path,
    policy: PermissionPolicy,
    extra_flags_fn: impl Fn(&Path, &fs::Metadata) -> u32,
    mut cache: Option<&mut ScanCache>,
) -> ScanOutcome {
    // Only what this scan sees is kept, so files that left the inbox leave the cache too.
    let mut kept = HashMap::new();
    let mut dataless = Vec::new();
    let unavailable = |err: std::io::Error, what: String| ScanOutcome::Unavailable {
        errno: err.raw_os_error(),
        reason: format!("{what}: {err}"),
    };
    let read_dir = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(err) => return unavailable(err, format!("read_dir failed for {}", dir.display())),
    };
    let mut files = Vec::new();
    let mut skipped_private_mode = 0u64;
    let mut skipped_private_items = Vec::new();
    let mut skipped_symlink_or_special = 0u64;
    let mut skipped_temp_or_cloud = 0u64;
    let mut skipped_dataless = 0u64;
    let mut skipped_empty = 0u64;
    let mut skipped_unstable = 0u64;
    let mut skipped_cloud_placeholders = 0u64;
    for entry_res in read_dir {
        let entry = match entry_res {
            Ok(e) => e,
            Err(err) => {
                let what = format!("directory iteration failed in {}", dir.display());
                return unavailable(err, what);
            }
        };
        let raw_name = entry.file_name();
        let Some(name_str) = raw_name.to_str() else {
            skipped_symlink_or_special += 1;
            continue;
        };
        let name = name_str.to_string();
        if is_ignored_temp_or_cloud_name(&name) {
            skipped_temp_or_cloud += 1;
            if name.to_ascii_lowercase().ends_with(".icloud") {
                skipped_cloud_placeholders += 1;
            }
            continue;
        }
        let full_path = entry.path();
        let lstat = match fs::symlink_metadata(&full_path) {
            Ok(m) => m,
            Err(err) if matches!(err.raw_os_error(), Some(libc::EIO | libc::ESTALE)) => {
                return unavailable(err, format!("I/O error stating {}", full_path.display()));
            }
            Err(_) => {
                skipped_unstable += 1;
                continue;
            }
        };
        if lstat.file_type().is_symlink() || !lstat.file_type().is_file() {
            skipped_symlink_or_special += 1;
            continue;
        }
        let flags = platform_file_flags(&lstat) | extra_flags_fn(&full_path, &lstat);
        if (flags & MACOS_SF_DATALESS) != 0 {
            skipped_dataless += 1;
            dataless.push(DatalessFile {
                name,
                path: full_path,
                size: lstat.len(),
                mtime_ms: lstat
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_millis() as i64),
            });
            continue;
        }
        if lstat.len() == 0 {
            skipped_empty += 1;
            continue;
        }

        let mode = lstat.permissions().mode() & 0o777;
        let seconds = lstat.mtime().saturating_mul(1_000_000_000);
        let mtime_ns = seconds.saturating_add(lstat.mtime_nsec());
        // Enforce 0600/0400 permission gate, UID ownership, and nlink == 1 hardlink check BEFORE open()!
        if !metadata_passes_fd_security(&lstat, policy) {
            skipped_private_mode += 1;
            skipped_private_items.push(SkippedPrivateMeta { name, mode, size: lstat.len(), mtime_ns });
            continue;
        }
        let fingerprint = FileFingerprint::from_metadata(&lstat);
        if let Some((known, file)) = cache.as_deref_mut().and_then(|c| c.files.remove(&name)) {
            if known == fingerprint && file.path == full_path {
                files.push(file.clone());
                kept.insert(name, (known, file));
                continue;
            }
        }
        match hash_and_preview_nofollow(&full_path, &lstat, policy, HEADER_PREVIEW_CAP) {
            Ok((sha256, header_preview, verified_mode)) => {
                let file = ScannedFile {
                    name: name.clone(),
                    path: full_path,
                    size: lstat.len(),
                    mtime_ns,
                    mode: verified_mode,
                    sha256,
                    header_preview,
                };
                if let Some(c) = cache.as_deref_mut() {
                    c.files_read += 1;
                    let changed = fingerprint.mtime_ns.max(fingerprint.ctime_ns);
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_nanos() as i128);
                    if now.saturating_sub(changed) >= SETTLED_NS {
                        kept.insert(name, (fingerprint, file.clone()));
                    }
                }
                files.push(file);
            }
            Err(_) => {
                // Mutated mid-read or failed post-open fstat permission/hardlink verification.
                skipped_unstable += 1;
            }
        }
    }

    if let Some(c) = cache {
        c.files = kept;
        c.dataless = dataless;
    }

    files.sort_by(|a, b| b.mtime_ns.cmp(&a.mtime_ns).then_with(|| a.name.cmp(&b.name)));
    ScanOutcome::Available {
        files,
        skipped_private_mode,
        skipped_private_items,
        skipped_symlink_or_special,
        skipped_temp_or_cloud,
        skipped_dataless,
        skipped_empty,
        skipped_unstable,
        skipped_cloud_placeholders,
    }
}
