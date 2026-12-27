//! Debounced batch freezing and zero-content pointer rendering enforcing Invariant (9).

use crate::fs_sec::{atomic_write_private, short_id_prefix, validate_safe_id};
use crate::{BatchFileEntry, FileChangeKind};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

pub const DEFAULT_MAX_LISTED_FILES: usize = 15;
pub const MAX_CLEAN_FILENAME_CHARS: usize = 120;

/// Frozen batch manifest stored on local disk (`0600`) outside watched inboxes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrozenBatchManifest {
    pub version: u32,
    pub mailbox_id: String,
    pub batch_id: String,
    pub inbox_dir: PathBuf,
    pub total_files: usize,
    pub new_count: usize,
    pub revised_count: usize,
    pub files: Vec<BatchFileEntry>,
}

/// Assembled and frozen batch ready for persistence in the SQLite ledger.
#[derive(Debug, Clone)]
pub struct FrozenBatchPlan {
    pub batch_id: String,
    pub mailbox_id: String,
    pub inbox_dir: PathBuf,
    pub files: Vec<BatchFileEntry>,
    pub manifest_path: PathBuf,
    pub pointer_text: String,
}

/// Sanitize an untrusted filename so control characters, line separators, or bracket delimiters
/// can never inject prompt control framing.
pub(crate) fn sanitize_filename_for_pointer(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len().min(MAX_CLEAN_FILENAME_CHARS + 4));
    for ch in raw.chars() {
        if ch.is_control() || ch == '\u{2028}' || ch == '\u{2029}' {
            continue;
        }
        match ch {
            '【' => cleaned.push('['),
            '】' => cleaned.push(']'),
            '"' => cleaned.push('\''),
            _ => cleaned.push(ch),
        }
    }
    let char_count = cleaned.chars().count();
    if char_count > MAX_CLEAN_FILENAME_CHARS {
        let truncated: String = cleaned.chars().take(MAX_CLEAN_FILENAME_CHARS - 1).collect();
        format!("{truncated}…")
    } else if cleaned.is_empty() {
        "(unprintable-name)".to_string()
    } else {
        cleaned
    }
}

/// Compute a deterministic SHA-256 batch identifier over `(mailbox_id, [(name, sha256, kind)])`.
/// Never incorporates file contents.
pub(crate) fn compute_batch_id(mailbox_id: &str, entries: &[BatchFileEntry]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"agent-courier-batch-v1:");
    hasher.update(mailbox_id.as_bytes());
    hasher.update(b"\n");
    for item in entries {
        hasher.update(item.name.as_bytes());
        hasher.update(b"\t");
        hasher.update(item.sha256.as_bytes());
        hasher.update(b"\t");
        let kind_tag: &[u8] = match item.kind {
            FileChangeKind::New => b"new\n",
            FileChangeKind::Revised => b"revised\n",
        };
        hasher.update(kind_tag);
    }
    hex::encode(hasher.finalize())
}

/// Freeze a set of eligible file entries into a manifest file under `<state_dir>/manifests/<mailbox_id>/`
/// and render a strictly content-free pointer notification string (paths + SHA-256 16-hex prefixes only).
pub fn freeze_batch(
    state_dir: &Path,
    mailbox_id: &str,
    inbox_dir: &Path,
    mut entries: Vec<BatchFileEntry>,
    max_listed: usize,
) -> Result<FrozenBatchPlan> {
    validate_safe_id(mailbox_id)?;
    entries.sort_by(|a, b| b.mtime_ns.cmp(&a.mtime_ns).then_with(|| a.name.cmp(&b.name)));
    let batch_id = compute_batch_id(mailbox_id, &entries);
    freeze_in_order(state_dir, mailbox_id, inbox_dir, batch_id, entries, max_listed)
}

/// Freeze entries in the order given, under a batch ID the caller has chosen.
pub(crate) fn freeze_in_order(
    state_dir: &Path,
    mailbox_id: &str,
    inbox_dir: &Path,
    batch_id: String,
    entries: Vec<BatchFileEntry>,
    max_listed: usize,
) -> Result<FrozenBatchPlan> {
    let is_new = |e: &&BatchFileEntry| e.kind == FileChangeKind::New;
    let new_count = entries.iter().filter(is_new).count();
    let revised_count = entries.len() - new_count;
    let manifest = FrozenBatchManifest {
        version: 1,
        mailbox_id: mailbox_id.to_string(),
        batch_id,
        inbox_dir: inbox_dir.to_path_buf(),
        total_files: entries.len(),
        new_count,
        revised_count,
        files: entries,
    };
    let manifest_path = state_dir.join("manifests").join(mailbox_id).join(format!("{}.json", manifest.batch_id));
    let mut encoded = serde_json::to_vec_pretty(&manifest)?;
    encoded.push(b'\n');
    atomic_write_private(&manifest_path, &encoded, 0o600)?;
    let FrozenBatchManifest { batch_id, files, .. } = manifest;
    let describe = |item: &BatchFileEntry| {
        let tag = match item.kind {
            FileChangeKind::New => "new",
            FileChangeKind::Revised => "revised",
        };
        let path = inbox_dir.join(sanitize_filename_for_pointer(&item.name));
        format!("{tag}: {} (sha256:{})", path.display(), item.sha256_prefix)
    };
    let shown: Vec<_> = files.iter().take(max_listed.max(1)).map(describe).collect();
    let hidden = files.len() - shown.len();
    let tail = if hidden > 0 {
        format!(" (+{hidden} more in manifest {})", manifest_path.display())
    } else {
        format!(" (manifest: {})", manifest_path.display())
    };
    let pointer_text = format!(
        "[agent-courier|{mailbox_id}] Inbox batch {} ({new_count} new, {revised_count} revised): {}{tail}",
        short_id_prefix(&batch_id, 16),
        shown.join(", ")
    );
    Ok(FrozenBatchPlan {
        batch_id,
        mailbox_id: mailbox_id.to_string(),
        inbox_dir: inbox_dir.to_path_buf(),
        files,
        manifest_path,
        pointer_text,
    })
}
