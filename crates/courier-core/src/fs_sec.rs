//! Low-level POSIX/cross-platform filesystem safety primitives (`O_NOFOLLOW`, `fstat` re-check,
//! full nanosecond fingerprints, identifier whitelists, atomic write, `flock`, private UDS bind).

use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::scanner::mode_passes_policy;
use crate::PermissionPolicy;
use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};

/// macOS `SF_DATALESS` file flag (`0x40000000`) indicating a cloud placeholder not materialized on disk.
pub const MACOS_SF_DATALESS: u32 = 0x4000_0000;

static UMASK_BIND_LOCK: Mutex<()> = Mutex::new(());

/// Unique `(dev, ino)` identity of a directory or file on Unix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodeIdentity {
    pub dev: u64,
    pub ino: u64,
}

/// Complete metadata fingerprint including full integer-second + subsecond nanosecond timestamps,
/// permission mode bits, UID, and hardlink count to defeat TOCTOU swaps and `0600` races.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileFingerprint {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_ns: i128,
    pub ctime_ns: i128,
    pub mode: u32,
    pub uid: u32,
    pub nlink: u64,
}

impl FileFingerprint {
    pub fn from_metadata(meta: &Metadata) -> Self {
        let nanoseconds = |seconds: i64, rest: i64| seconds as i128 * 1_000_000_000 + rest as i128;
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            size: meta.len(),
            mtime_ns: nanoseconds(meta.mtime(), meta.mtime_nsec()),
            ctime_ns: nanoseconds(meta.ctime(), meta.ctime_nsec()),
            mode: meta.permissions().mode() & 0o7777,
            uid: meta.uid(),
            nlink: meta.nlink(),
        }
    }
}

/// Validate a safe mailbox or target identifier: `^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$`.
/// Forbids leading `-` or `.`, path separators, `..`, whitespace, and control characters.
pub fn validate_safe_id(id: &str) -> Result<()> {
    if id.is_empty() || id.len() > 64 || id.contains("..") {
        bail!("invalid identifier '{id}': length must be 1..=64 without '..'");
    }
    if !id.starts_with(|c: char| c.is_ascii_alphanumeric()) {
        bail!("invalid identifier '{id}': must start with an ASCII letter or digit");
    }
    if !id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')) {
        bail!("invalid identifier '{id}': contains disallowed characters");
    }
    Ok(())
}

/// Validate a session/thread/conversation identifier: `^[A-Za-z0-9][A-Za-z0-9._:-]{0,127}$`.
/// Prevents CLI flag injection (leading `-`), path traversal (`/`, `\`, `..`), and whitespace/control injection.
pub fn validate_safe_session_id(id: &str) -> Result<()> {
    if id.is_empty() || id.len() > 128 || id.contains("..") {
        bail!("invalid session_id '{id}': length must be 1..=128 without '..'");
    }
    if !id.starts_with(|c: char| c.is_ascii_alphanumeric()) {
        bail!(
            "invalid session_id '{id}': must start with an ASCII alphanumeric character (leading '-' forbidden)"
        );
    }
    if !id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-')) {
        bail!("invalid session_id '{id}': contains disallowed characters");
    }
    Ok(())
}

/// Validate a Claude transcript session identifier: `^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$`.
pub fn validate_claude_session_id(id: &str) -> Result<()> {
    if id.is_empty() || id.len() > 64 {
        bail!("invalid Claude session_id");
    }
    if !id.starts_with(|c: char| c.is_ascii_alphanumeric()) {
        bail!("invalid Claude session_id: must start with alphanumeric");
    }
    if !id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-')) {
        bail!("invalid Claude session_id: disallowed characters");
    }
    Ok(())
}

/// Validate a model slug to prevent flag or newline injection when passed to CLI adapters.
pub fn validate_safe_model_slug(model: &str) -> Result<()> {
    if model.is_empty() || model.len() > 128 {
        bail!("invalid model name length");
    }
    if model.starts_with('-') || model.chars().any(|c| c.is_control()) {
        bail!("invalid model name '{model}': leading '-' and control characters are forbidden");
    }
    Ok(())
}

/// Validate that a WebSocket URL uses `ws://` and targets a strict loopback host (`127.0.0.1`, `localhost`, `::1`).
pub fn validate_loopback_ws_url(raw: &str) -> Result<()> {
    let parsed = url::Url::parse(raw).with_context(|| format!("invalid WebSocket URL '{raw}'"))?;
    if parsed.scheme() != "ws" {
        bail!("WebSocket URL must use ws:// scheme, got '{}'", parsed.scheme());
    }
    if parsed.port().is_none() {
        bail!("WebSocket URL must specify an explicit port: '{raw}'");
    }
    match parsed.host_str() {
        Some("127.0.0.1") | Some("localhost") | Some("[::1]") | Some("::1") => Ok(()),
        other => bail!(
            "WebSocket endpoint restricted to loopback addresses (127.0.0.1 / localhost / ::1), got {other:?}"
        ),
    }
}

/// Safe prefix slice bounded by character boundaries (never panics on short or multibyte strings).
pub fn short_id_prefix(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => &s[..byte_idx],
        None => s,
    }
}

/// Obtain `(dev, ino)` of a directory without following symlinks on the final component.
pub fn node_identity(path: &Path) -> io::Result<NodeIdentity> {
    let meta = fs::symlink_metadata(path)?;
    Ok(NodeIdentity { dev: meta.dev(), ino: meta.ino() })
}

/// Extract OS-specific file flags (`st_flags` on macOS, `0` on Linux/others).
pub fn platform_file_flags(meta: &Metadata) -> u32 {
    #[cfg(target_os = "macos")]
    {
        use std::os::macos::fs::MetadataExt as MacMetadataExt;
        MacMetadataExt::st_flags(meta)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = meta;
        0
    }
}

/// Open a regular file read-only with `O_NOFOLLOW`, rejecting symlinks and non-regular files.
pub fn open_regular_nofollow_ro(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    Ok(file)
}

pub fn metadata_passes_fd_security(meta: &Metadata, policy: PermissionPolicy) -> bool {
    if !meta.file_type().is_file() {
        return false;
    }
    let mode = meta.permissions().mode() & 0o777;
    if !mode_passes_policy(mode, policy) {
        return false;
    }
    policy != PermissionPolicy::RequirePublicOrGroupRead
        || (meta.nlink() == 1 && meta.uid() == rustix::process::geteuid().as_raw())
}

/// Stream-hash a regular file with `O_NOFOLLOW` while double-checking `fstat` permissions,
/// ownership, hardlink count (`nlink == 1`), and full nanosecond fingerprint stability before
/// and after reading. Returns `(sha256_hex, header_preview, verified_mode)`.
pub fn hash_and_preview_nofollow(
    path: &Path,
    lstat_before: &Metadata,
    policy: PermissionPolicy,
    preview_cap: usize,
) -> Result<(String, Vec<u8>, u32)> {
    if !metadata_passes_fd_security(lstat_before, policy) {
        bail!("lstat failed security policy gate");
    }
    let fp_lstat_before = FileFingerprint::from_metadata(lstat_before);
    let mut file =
        open_regular_nofollow_ro(path).with_context(|| format!("open_nofollow failed for {}", path.display()))?;
    let fstat_before = file.metadata()?;
    if !metadata_passes_fd_security(&fstat_before, policy) {
        bail!("opened descriptor fstat failed permission/hardlink security gate");
    }
    if FileFingerprint::from_metadata(&fstat_before) != fp_lstat_before {
        bail!("file mutated or swapped between lstat and open");
    }

    let mut hasher = Sha256::new();
    let mut preview = Vec::with_capacity(preview_cap.min(512));
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        if preview.len() < preview_cap {
            let need = preview_cap - preview.len();
            preview.extend_from_slice(&buf[..n.min(need)]);
        }
    }

    let fstat_after = file.metadata()?;
    if !metadata_passes_fd_security(&fstat_after, policy) {
        bail!("descriptor fstat after read violated security policy");
    }
    let lstat_after = fs::symlink_metadata(path)?;
    let fp_after = FileFingerprint::from_metadata(&fstat_after);
    if fp_after != fp_lstat_before || FileFingerprint::from_metadata(&lstat_after) != fp_lstat_before {
        bail!("file mutated during read");
    }

    Ok((hex::encode(hasher.finalize()), preview, fp_after.mode & 0o777))
}

/// Ensure an owned state directory exists with `0700` permissions and is not a symlink.
pub fn ensure_private_dir(path: &Path) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            bail!("refusing symlinked state directory: {}", path.display());
        }
        if !meta.is_dir() {
            bail!("state path exists and is not a directory: {}", path.display());
        }
    } else {
        fs::create_dir_all(path)
            .with_context(|| format!("failed to create state directory {}", path.display()))?;
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

/// Safely bind a `0600` Unix Domain Socket without ever running `chmod 0700` on shared system
/// directories such as `/tmp`, and without removing non-socket files or symlinks.
pub fn bind_private_unix_socket(sock_path: &Path, owned_state_root: &Path) -> Result<tokio::net::UnixListener> {
    if let Some(parent) = sock_path.parent() {
        if parent.starts_with(owned_state_root) {
            ensure_private_dir(parent)?;
        } else if !parent.is_dir() {
            bail!("parent directory for socket does not exist: {}", parent.display());
        }
    }

    if let Ok(meta) = fs::symlink_metadata(sock_path) {
        if !meta.file_type().is_socket() {
            bail!("refusing to unlink non-socket path at {}", sock_path.display());
        }
        fs::remove_file(sock_path)
            .with_context(|| format!("failed removing stale socket {}", sock_path.display()))?;
    }

    let listener = {
        let _guard = UMASK_BIND_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_umask = rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o077));
        let bind_res = tokio::net::UnixListener::bind(sock_path);
        rustix::process::umask(prev_umask);
        bind_res.with_context(|| format!("failed binding socket {}", sock_path.display()))?
    };
    fs::set_permissions(sock_path, fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// Atomically write bytes to `target` using an exclusive `O_NOFOLLOW` `0600` temp file + `fsync` + `rename`.
/// Never alters permissions on an unowned parent directory if `chmod_parent` is `false`.
pub fn atomic_write_private(target: &Path, contents: &[u8], final_mode: u32) -> Result<()> {
    atomic_write_with_parent_policy(target, contents, final_mode, true)
}

/// Atomically write into a directory that must already exist. Unlike the other writers it
/// never creates (or chmods) the parent, removes its own temp file when a step fails, and
/// reports a failed directory fsync instead of ignoring it.
pub fn atomic_write_into_existing_dir(target: &Path, contents: &[u8], final_mode: u32) -> Result<()> {
    let parent = target.parent().context("atomic write requires a parent directory")?;
    let parent_meta =
        fs::symlink_metadata(parent).with_context(|| format!("target directory missing: {}", parent.display()))?;
    if !parent_meta.is_dir() {
        bail!("target parent is not a directory: {}", parent.display());
    }
    refuse_symlink(target)?;
    let tmp_path = temp_path(parent, target);
    if let Err(err) = write_and_rename(&tmp_path, target, contents, final_mode) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    File::open(parent)
        .and_then(|d| d.sync_all())
        .with_context(|| format!("failed syncing directory {}", parent.display()))?;
    Ok(())
}

pub fn atomic_write_file_only(target: &Path, contents: &[u8], final_mode: u32) -> Result<()> {
    atomic_write_with_parent_policy(target, contents, final_mode, false)
}

fn atomic_write_with_parent_policy(
    target: &Path,
    contents: &[u8],
    final_mode: u32,
    chmod_parent: bool,
) -> Result<()> {
    let parent = target.parent().context("atomic write requires a parent directory")?;
    if chmod_parent {
        ensure_private_dir(parent)?;
    } else if !parent.exists() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed creating parent directory {}", parent.display()))?;
    }

    refuse_symlink(target)?;
    write_and_rename(&temp_path(parent, target), target, contents, final_mode)?;
    if let Ok(dir_file) = File::open(parent) {
        let _ = dir_file.sync_all();
    }
    Ok(())
}

fn refuse_symlink(target: &Path) -> Result<()> {
    if fs::symlink_metadata(target).is_ok_and(|meta| meta.file_type().is_symlink()) {
        bail!("refusing to overwrite symlink destination: {}", target.display());
    }
    Ok(())
}

fn temp_path(parent: &Path, target: &Path) -> PathBuf {
    let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
    let file_name = target.file_name().and_then(|n| n.to_str()).unwrap_or("state");
    parent.join(format!(".{file_name}.tmp.{}.{nonce}", std::process::id()))
}

fn write_and_rename(tmp_path: &Path, target: &Path, contents: &[u8], mode: u32) -> Result<()> {
    let mut tmp_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .custom_flags(libc::O_NOFOLLOW)
        .open(tmp_path)
        .with_context(|| format!("failed creating temp file {}", tmp_path.display()))?;
    fs::set_permissions(tmp_path, fs::Permissions::from_mode(mode))?;
    tmp_file.write_all(contents)?;
    tmp_file.sync_all()?;
    drop(tmp_file);
    fs::rename(tmp_path, target).with_context(|| format!("failed atomic rename to {}", target.display()))
}

/// Exclusive advisory process lock held via `flock(LOCK_EX | LOCK_NB)`.
#[derive(Debug)]
pub struct ExclusiveFileLock {
    _file: File,
}

impl ExclusiveFileLock {
    pub fn try_acquire(lock_path: &Path) -> Result<Option<Self>> {
        if let Some(parent) = lock_path.parent() {
            ensure_private_dir(parent)?;
        }
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(lock_path)
            .with_context(|| format!("failed opening lock file {}", lock_path.display()))?;
        match rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {}
            // The same number as `EAGAIN` on macOS and Linux.
            Err(rustix::io::Errno::WOULDBLOCK) => return Ok(None),
            Err(err) => return Err(io::Error::from(err)).context("flock failed"),
        }
        file.set_len(0)?;
        let _ = writeln!(file, "{{\"pid\":{}}}", std::process::id());
        file.sync_all()?;
        Ok(Some(Self { _file: file }))
    }
}
