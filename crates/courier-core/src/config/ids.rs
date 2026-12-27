//! Session, model, and role checks used by config validation.
use super::{AdapterConfig, CourierConfig, TargetConfig};
use crate::fs_sec::validate_safe_session_id;
use anyhow::{bail, Result};
use std::fs;
use std::path::{Component, Path, PathBuf};

pub const MAX_ROLE_LABEL_CHARS: usize = 64;
/// Official Codex `app-server` v2 `ReasoningEffort` allowlist.
pub const ALLOWED_CODEX_EFFORTS: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh"];
/// Upper bound on age cutoffs in seconds (~292 years) so nanosecond conversions never overflow `i64`.
pub const MAX_AGE_SECS: u64 = (i64::MAX as u64) / 1_000_000_000;

/// Conversations strictly forbidden as courier targets across every adapter and mode
/// (with or without `model`). The reserved example conversation must never be targeted.
pub const FORBIDDEN_CONVERSATION_SESSIONS: &[&str] = &["abcdefab-0123-4def-8abc-000000000001"];

pub fn is_forbidden_conversation_session(session_id: &str) -> bool {
    FORBIDDEN_CONVERSATION_SESSIONS.iter().any(|forbidden| forbidden.eq_ignore_ascii_case(session_id))
}

/// Check canonical 36-character hyphenated UUID (`8-4-4-4-12` ASCII hex), matching Antigravity
/// conversation directories under `~/.gemini/antigravity/brain/<uuid>/`.
pub fn is_canonical_hyphenated_uuid(raw: &str) -> bool {
    if raw.len() != 36 {
        return false;
    }
    raw.bytes().enumerate().all(|(idx, b)| match idx {
        8 | 13 | 18 | 23 => b == b'-',
        _ => b.is_ascii_hexdigit(),
    })
}

/// Strict ASCII model slug syntax for `agentapi send-message --as-user --model=<slug>`:
/// `^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$` (no leading `-`, whitespace, `=`, `/`, or quotes).
pub fn is_strict_agy_model_slug(model: &str) -> bool {
    model.len() <= 128
        && model.starts_with(|c: char| c.is_ascii_alphanumeric())
        && model.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

pub(super) fn default_bridge_socket(state_dir: &Path, target_id: &str) -> PathBuf {
    state_dir.join("bridges").join(format!("{target_id}.sock"))
}

pub fn effective_local_bridge_socket(state_dir: &Path, target: &TargetConfig) -> Option<PathBuf> {
    let AdapterConfig::LocalBridge { socket_path, .. } = &target.adapter else {
        return None;
    };
    let raw = socket_path.clone();
    let raw = raw.unwrap_or_else(|| default_bridge_socket(state_dir, &target.id));
    // An absolute path replaces the folder it is joined to.
    Some(resolve_with_canonical_ancestor(&state_dir.join(raw)))
}

/// Validate that a `local_bridge` target with `model` satisfies every production Antigravity seat
/// safety invariant. Shared by `CourierConfig::validate()` and `SidecarModelBindings` so config
/// validation and resident sidecar enforcement cannot drift even when sidecars load unvalidated TOML.
pub fn validate_agy_local_bridge_model_target(
    config: &CourierConfig,
    target: &TargetConfig,
) -> std::result::Result<(), String> {
    let AdapterConfig::LocalBridge { socket_path, .. } = &target.adapter else {
        return Err("adapter must be local_bridge".to_string());
    };
    if target.effort.is_some() {
        return Err("target effort is forbidden on local_bridge targets".to_string());
    }
    let Some(model) = target.model.as_deref() else {
        return Err("target model is absent".to_string());
    };
    if !is_strict_agy_model_slug(model) {
        return Err(format!("invalid Antigravity model identifier '{model}'"));
    }
    let has_claude_prefix = |s: &str| {
        let lower = s.to_ascii_lowercase();
        lower.starts_with("cue") || lower.starts_with("claude")
    };
    let socket_name = socket_path.as_deref().and_then(Path::file_name);
    let claude_socket = socket_name.and_then(|name| name.to_str()).is_some_and(has_claude_prefix);
    if has_claude_prefix(&target.id) || target.role.as_deref().is_some_and(has_claude_prefix) || claude_socket {
        return Err(format!(
            "target '{}' is a Claude local_bridge seat; per-target model on local_bridge is supported only on Antigravity sidecar seats",
            target.id
        ));
    }
    if validate_safe_session_id(&target.session_id).is_err() || !is_canonical_hyphenated_uuid(&target.session_id) {
        return Err(format!(
            "Antigravity model target session_id '{}' must be a canonical 36-character UUID",
            target.session_id
        ));
    }
    if is_forbidden_conversation_session(&target.session_id) {
        return Err(format!("session_id '{}' is forbidden as an Antigravity model target", target.session_id));
    }
    if !config.state_dir.is_absolute() {
        return Err("state_dir must be an absolute path".to_string());
    }
    if !target.inbox_dir.is_absolute() {
        return Err("inbox_dir must be an absolute path".to_string());
    }
    if let Some(p) = socket_path {
        if !p.is_absolute() {
            return Err(format!("local_bridge socket_path must be an absolute path: {}", p.display()));
        }
    }

    let abs_sock = socket_path.clone().unwrap_or_else(|| default_bridge_socket(&config.state_dir, &target.id));
    if fs::symlink_metadata(&abs_sock).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(format!("local_bridge socket path must not be a symlink: {}", abs_sock.display()));
    }
    if fs::symlink_metadata(&target.inbox_dir).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(format!("inbox_dir must not be a symlink: {}", target.inbox_dir.display()));
    }

    let inbox = Place::of(&target.inbox_dir);
    if Place::of(&config.state_dir).overlaps(&inbox) {
        return Err("state_dir must not overlap inbox_dir".to_string());
    }

    if config.targets.iter().filter(|t| t.id == target.id).count() != 1 {
        return Err("target id must be unique in config".to_string());
    }
    let shares_session = |t: &&TargetConfig| t.session_id.eq_ignore_ascii_case(&target.session_id);
    if config.targets.iter().filter(shares_session).count() != 1 {
        return Err("Antigravity model target session_id must not be shared with any other target".to_string());
    }
    for other in config.targets.iter().filter(|t| t.id != target.id) {
        if Place::of(&other.inbox_dir).overlaps(&inbox) {
            return Err(format!("inbox_dir must not overlap target '{}' inbox_dir", other.id));
        }
    }

    Ok(())
}

/// Role labels end up inside a prompt line, so they must be one short token: Unicode
/// alphanumerics plus `-_.:@`, no leading `-`, no whitespace, brackets or control characters.
pub fn validate_role_label(raw: &str) -> Result<()> {
    if raw.is_empty() || raw.chars().count() > MAX_ROLE_LABEL_CHARS {
        bail!("role label must be 1..={MAX_ROLE_LABEL_CHARS} characters");
    }
    if raw.starts_with('-') {
        bail!("role label must not start with '-'");
    }
    if !raw.chars().all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '@')) {
        bail!("role label contains forbidden characters: {raw:?}");
    }
    Ok(())
}

pub(crate) fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Resolve symlinks across every existing or dangling symlink component (up to 32 hops),
/// canonicalizing existing prefixes so symlinked or dangling-symlinked overlaps are always caught.
pub fn resolve_with_canonical_ancestor(path: &Path) -> PathBuf {
    let mut current = normalize_lexical(path);
    for _ in 0..32 {
        if let Ok(canon) = fs::canonicalize(&current) {
            return canon;
        }
        // Walk components from root to find the first symlink (including dangling symlinks!).
        let comps: Vec<Component<'_>> = current.components().collect();
        let expanded = (1..=comps.len()).find_map(|n| {
            let prefix: PathBuf = comps[..n].iter().collect();
            let target = fs::read_link(&prefix).ok()?;
            let mut next = prefix.parent().map(Path::to_path_buf).unwrap_or_default();
            // An absolute target replaces what is there.
            next.push(target);
            next.extend(&comps[n..]);
            Some(normalize_lexical(&next))
        });
        let Some(next) = expanded else {
            // No more symlinks on disk; canonicalize the deepest existing ancestor (e.g. /var -> /private/var on macOS).
            let resolved = current.ancestors().skip(1).find_map(|dir| {
                let rest = current.strip_prefix(dir).ok()?;
                Some(fs::canonicalize(dir).ok()?.join(rest))
            });
            return resolved.unwrap_or(current);
        };
        current = next;
    }
    current
}

/// A folder as written and with its links resolved.
pub(super) struct Place {
    lexical: PathBuf,
    canonical: PathBuf,
}

impl Place {
    pub(super) fn of(path: &Path) -> Self {
        Self { lexical: normalize_lexical(path), canonical: resolve_with_canonical_ancestor(path) }
    }

    pub(super) fn overlaps(&self, other: &Self) -> bool {
        paths_overlap(&self.lexical, &other.lexical) || paths_overlap(&self.canonical, &other.canonical)
    }
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}
