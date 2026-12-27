//! Courier registration, control-socket calls, and target removal via `courier-core` library APIs.
//!
//! No subprocesses are spawned and no duplicate 5-second socket client is kept:
//! `register`, `check-config`, `baseline`, `adopt`, and `reload` call `courier-core` directly,
//! waiting up to `effective_held_control_timeout()` (`95s` default) behind an in-flight round and
//! never reporting a timed-out, closed, or permission-denied daemon socket as "no daemon".

use crate::model::{cannot, now_rfc3339, since_epoch, write_with};
use courier_core::{
    acquire_config_write_lock, capture_baseline_with_snapshot, effective_held_control_timeout,
    register_target_in_config, send_control_request_detailed, ControlRequest, ControlResponse,
    ControlSocketOutcome, CourierConfig, RegisterTargetRequest,
};
use std::fs;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;
use tokio::runtime::{Builder, Handle, RuntimeFlavor};

pub fn state_dir_for_home(config: &Path, home: &Path) -> PathBuf {
    if config == home.join(".config/agent-courier/config.toml") {
        home.join(".local/state/agent-courier")
    } else {
        parent_of(config).join("state")
    }
}

fn parent_of(path: &Path) -> &Path {
    path.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or(Path::new("."))
}

/// An error with its whole chain of causes.
pub(crate) fn full(err: impl std::fmt::Display) -> String {
    format!("{err:#}")
}

/// Direct in-process implementation of `CourierClient` backed by `courier-core`.
#[derive(Debug, Default, Clone, Copy)]
pub struct LibraryCourier;

impl crate::ops::CourierClient for LibraryCourier {
    fn register(&mut self, config: &Path, target: RegisterTargetRequest) -> Result<(), String> {
        register_target_in_config(config, target).map_err(full)?;
        Ok(())
    }

    fn baseline(&mut self, config: &Path, target: &str) -> Result<(), String> {
        capture_baseline_with_snapshot(config, target, None).map_err(full)?;
        Ok(())
    }

    fn adopt(&mut self, socket: &Path, target: &str) -> Result<bool, String> {
        adopt_daemon(socket, target)
    }

    fn check_config(&mut self, config: &Path) -> Result<(), String> {
        CourierConfig::load_from_path(config).map_err(full)?;
        Ok(())
    }

    /// Timeouts, permission denials, or empty closes return `Err` so `close` keeps
    /// `reloaded = false` for retry. No daemon at all is fine.
    fn reload(&mut self, socket: &Path) -> Result<(), String> {
        match ask_daemon(socket, ControlRequest::Reload)? {
            None | Some(ControlResponse::Reloaded { .. }) => Ok(()),
            Some(other) => Err(format!("unexpected daemon reload reply: {other:?}")),
        }
    }
}

/// `Ok(None)` strictly when no daemon listens on `socket` (`ENOENT`/`ECONNREFUSED`).
/// Timeouts, permission denials, empty closes, or daemon `Error` replies return `Err`.
fn ask_daemon(socket: &Path, request: ControlRequest) -> Result<Option<ControlResponse>, String> {
    let ask = send_control_request_detailed(socket, &request, effective_held_control_timeout());
    let outcome = match Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| handle.block_on(ask))
        }
        _ => Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|err| format!("cannot start control-socket runtime: {err}"))?
            .block_on(ask),
    };
    match outcome.map_err(full)? {
        ControlSocketOutcome::NotListening => Ok(None),
        ControlSocketOutcome::Replied(ControlResponse::Error { message }) => Err(message),
        ControlSocketOutcome::Replied(reply) => Ok(Some(reply)),
    }
}

/// `Ok(false)` strictly when no daemon listens, so that a caller falls back to an offline
/// `baseline` in that case only.
pub fn adopt_daemon(socket: &Path, target: &str) -> Result<bool, String> {
    let request = ControlRequest::Adopt { target: target.into() };
    match ask_daemon(socket, request)? {
        None => Ok(false),
        Some(ControlResponse::Adopted { target: got, .. }) if got == target => Ok(true),
        Some(ControlResponse::Adopted { target: got, .. }) => {
            Err(format!("adopt reply target {got:?} != {target}"))
        }
        Some(other) => Err(format!("unexpected daemon adopt reply: {other:?}")),
    }
}

pub fn control_socket_for_path(config: &Path) -> Result<PathBuf, String> {
    #[derive(serde::Deserialize)]
    struct Header {
        state_dir: Option<PathBuf>,
        socket_path: Option<PathBuf>,
    }
    let text = fs::read_to_string(config).map_err(cannot("read", config))?;
    let header: Header = toml::from_str(&text).map_err(not_toml)?;
    header
        .socket_path
        .or_else(|| Some(header.state_dir?.join("daemon.sock")))
        .ok_or_else(|| "courier config has neither socket_path nor state_dir".into())
}

fn not_toml(err: toml::de::Error) -> String {
    format!("courier config is not TOML ({err})")
}

/// Remove `id` from a courier config. Other targets are kept byte for byte
/// when they were written as `[[targets]]` blocks (what `register` writes).
fn remove_target_text(text: &str, id: &str) -> Result<String, String> {
    let lines: Vec<_> = text.split_inclusive('\n').collect();
    let ends_block = |line: &&str| {
        let line = line.trim();
        line.starts_with('[') && !line.starts_with("[targets.") && !line.starts_with("[targets]")
    };
    let starts = (0..lines.len()).filter(|&i| lines[i].trim() == "[[targets]]");
    for start in starts {
        let rest = &lines[start + 1..];
        let len = rest.iter().position(ends_block).unwrap_or(rest.len());
        let (block, after) = rest.split_at(len);
        if block.iter().find_map(|line| id_in(line)).as_deref() == Some(id) {
            return Ok([&lines[..start], after].concat().concat());
        }
    }
    let mut doc: toml::Table = toml::from_str(text).map_err(not_toml)?;
    let targets = doc.get_mut("targets").and_then(|v| v.as_array_mut());
    let is_other = |item: &toml::Value| item.get("id").and_then(|v| v.as_str()) != Some(id);
    match targets {
        Some(targets) if !targets.iter().all(is_other) => targets.retain(is_other),
        _ => return Ok(text.to_owned()),
    }
    toml::to_string_pretty(&doc).map_err(|err| format!("cannot rewrite courier config: {err}"))
}

/// The value of a line `id = "…"`.
fn id_in(line: &str) -> Option<String> {
    let line: toml::Table = toml::from_str(line).ok()?;
    line.get("id")?.as_str().map(String::from)
}

/// Back up, check the candidate, then replace the live file under the shared config write lock.
/// Returns the backup, or `None` when `id` was not in the config.
pub fn install_without_target(
    config: &Path,
    id: &str,
    home: &Path,
    check: &mut dyn FnMut(&Path) -> Result<(), String>,
) -> Result<Option<PathBuf>, String> {
    let _guard = acquire_config_write_lock(config).map_err(full)?;
    let shown = config.display();
    if !config.exists() {
        return Err(format!("courier config does not exist: {shown}"));
    }
    if config.is_symlink() {
        return Err(format!("refusing to edit a symlinked courier config: {shown}"));
    }
    let original = fs::read_to_string(config).map_err(cannot("read", config))?;
    let rewritten = remove_target_text(&original, id)?;
    if rewritten == original {
        return Ok(None);
    }
    let mut private = fs::OpenOptions::new();
    private.write(true).create_new(true).mode(0o600);
    let backup = backup_path(config, home)?;
    write_with(&private, &backup, original.as_bytes())
        .and_then(|file| file.sync_all())
        .map_err(|err| format!("cannot back up courier config: {err}"))?;
    prune_old_backups(parent_of(&backup))?;
    let mode = fs::metadata(config).map_or(0o600, |m| m.permissions().mode() & 0o777);
    let keep_mode = |path: &Path| fs::set_permissions(path, fs::Permissions::from_mode(mode)).ok();
    keep_mode(&backup);
    let candidate = parent_of(config).join(format!(
        ".{}.candidate.{}.{}",
        file_name(config),
        std::process::id(),
        since_epoch().as_nanos()
    ));
    write_with(&private, &candidate, rewritten.as_bytes())
        .map_err(|err| format!("cannot write candidate config: {err}"))?
        .sync_all()
        .ok();
    let installed = check(&candidate).and_then(|()| {
        fs::rename(&candidate, config).map_err(|err| format!("cannot install courier config: {err}"))
    });
    if installed.is_err() {
        let _ = fs::remove_file(&candidate);
    }
    installed?;
    keep_mode(config);
    Ok(Some(backup))
}

fn file_name(path: &Path) -> &str {
    path.file_name().and_then(|s| s.to_str()).unwrap_or("config.toml")
}

fn backup_dir(home: &Path) -> PathBuf {
    let date = &now_rfc3339()[..10];
    home.join(format!(".local/state/agent-courier/backups/{date}-courier-config"))
}

fn backup_path(config: &Path, home: &Path) -> Result<PathBuf, String> {
    let dir = backup_dir(home);
    fs::create_dir_all(&dir).map_err(|err| format!("cannot create backup dir: {err}"))?;
    let resolve =
        |path: &Path| path.canonicalize().map_err(|err| format!("cannot resolve backup or config parent: {err}"));
    let dir = resolve(&dir)?;
    if dir == resolve(parent_of(config))? {
        return Err("refusing to back up beside courier config".into());
    }
    let (secs, pid) = (since_epoch().as_secs(), std::process::id());
    let name = format!("{}.courier-worker-bak-{secs}-{pid}", file_name(config));
    let mut path = dir.join(&name);
    let mut n = 0;
    while path.exists() {
        n += 1;
        path = dir.join(format!("{name}-{n}"));
    }
    Ok(path)
}

/// Keeps the newest three.
fn prune_old_backups(dir: &Path) -> Result<(), String> {
    let list = |err| format!("cannot list backups: {err}");
    let mut files = Vec::new();
    for entry in fs::read_dir(dir).map_err(list)? {
        let entry = entry.map_err(list)?;
        if entry.file_name().to_string_lossy().contains(".courier-worker-bak-") {
            let modified = entry.metadata().and_then(|m| m.modified());
            files.push((modified.unwrap_or(UNIX_EPOCH), entry.path()));
        }
    }
    files.sort_by(|a, b| b.cmp(a));
    for (_, path) in files.into_iter().skip(3) {
        fs::remove_file(path).map_err(|err| format!("cannot prune old backup: {err}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
