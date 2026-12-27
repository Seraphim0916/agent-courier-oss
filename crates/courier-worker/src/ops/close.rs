//! Close a worker: refuse unread mail or a running turn, then archive and unregister.

use super::*;
use crate::agy;
use crate::courier::install_without_target;
use crate::grok;
use crate::mail::unreported;
use serde_json::json;
use std::time::Duration;

#[derive(Debug)]
pub struct CloseOutcome {
    pub session_id: String,
    pub vendor: String,
    pub backup: Option<PathBuf>,
}

impl CloseOutcome {
    pub fn output_line(&self) -> String {
        let note = match self.vendor.as_str() {
            "antigravity" => " (antigravity close does not know whether a turn is running)",
            _ => "",
        };
        format!("closed {}{note}", self.session_id)
    }
}

pub fn cmd_close(
    env: &Env,
    project: &str,
    name: &str,
    force: bool,
    codex: &mut dyn CodexClient,
    grok: &mut dyn GrokClient,
    courier: &mut dyn CourierClient,
) -> Result<CloseOutcome, StepError> {
    validate_label("project", project).step("project")?;
    validate_label("name", name).step("name")?;
    let projects = load_projects(&env.projects_file).step("project")?;
    require_on(&projects, project).step("project")?;
    let mut progress = load_progress(&progress_path(&env.mail_root, project, name))
        .step("row")?
        .ok_or_else(|| fail("name", format!("no worker {project}.{name}")))?;
    let mut backup = None;
    if !progress.closed {
        backup = close_open(env, &mut progress, force, codex, grok, courier)?;
    }
    Ok(CloseOutcome { session_id: progress.session_id, vendor: progress.vendor, backup })
}

/// Returns the backup of the courier config when the target was removed from it.
fn close_open(
    env: &Env,
    progress: &mut Progress,
    force: bool,
    codex: &mut dyn CodexClient,
    grok: &mut dyn GrokClient,
    courier: &mut dyn CourierClient,
) -> Result<Option<PathBuf>, StepError> {
    let is_worker = progress.name != "controller";
    let vendor = progress.vendor.clone();
    let session = progress.session_id.clone();
    let owns_conversation = progress.kind == "open"
        && is_worker
        && !session.is_empty()
        && (progress.thread_open || vendor == "antigravity");
    if !force && is_worker {
        let missing = unreported(Path::new(&progress.mailbox), Path::new(&progress.reports)).step("unreported")?;
        if !missing.is_empty() {
            let (letters, reports) = (missing.join(", "), &progress.reports);
            let message = format!("no report names {letters}; write one into {reports} or pass --force");
            return Err(fail("unreported", message));
        }
    }
    if !force && owns_conversation {
        let running = match vendor.as_str() {
            "codex" => codex.read_running(&session)?,
            "grok" => grok_turn_running(grok, &session).step("turn")?,
            _ => false,
        };
        if running {
            let name = &progress.name;
            return Err(fail(
                "turn",
                format!("worker {name} is in the middle of a turn; pass --force to close anyway"),
            ));
        }
    }
    progress.closing = true;
    persist(env, progress)?;
    if owns_conversation && !progress.archived {
        match vendor.as_str() {
            "codex" => codex.archive(&session)?,
            "grok" => grok_archive(grok, &session).step("archive")?,
            _ => agy_archive(env, progress).step("archive")?,
        }
        progress.archived = true;
        persist(env, progress)?;
    }
    let config = &env.courier_config;
    let mut backup = None;
    if config.exists() {
        if !progress.config_changed {
            let id = target_id(&progress.project, &progress.name);
            let mut check = |candidate: &Path| courier.check_config(candidate);
            backup = install_without_target(config, &id, &env.home, &mut check).map_err(|err| {
                let in_backup = err.contains("back up");
                fail(if in_backup { "backup" } else { "check-config" }, err)
            })?;
            progress.config_changed = true;
            persist(env, progress)?;
        }
        if !progress.reloaded {
            let socket = control_socket_for_path(config).step("reload")?;
            courier.reload(&socket).step("reload")?;
        }
    }
    progress.closed = true;
    progress.reloaded = true;
    persist(env, progress)?;
    Ok(backup)
}

fn grok_turn_running(grok: &mut dyn GrokClient, session_id: &str) -> Result<bool, String> {
    let list = grok.post("ListSessions", &grok::list_sessions_body(false))?;
    let session = grok::our_session(&list, session_id)?;
    grok::session_status(session).map(grok::status_is_running)
}

fn grok_archive(grok: &mut dyn GrokClient, session_id: &str) -> Result<(), String> {
    grok.post("SetSessionArchived", &grok::archive_body(session_id))?;
    let list = grok.post("ListSessions", &grok::list_sessions_body(true))?;
    grok::archived_at_ms(grok::our_session(&list, session_id)?)?;
    Ok(())
}

fn agy_archive(env: &Env, progress: &Progress) -> Result<(), String> {
    let (project, name, session) = (&progress.project, &progress.name, &progress.session_id);
    let (request_id, stem) = agy::new_request("archive", project, name);
    let mut body = json!({
        "request_id": request_id, "action": "archive", "project": project, "name": name,
        "conversation_id": session,
    });
    if !progress.title.is_empty() {
        body["title"] = json!(progress.title);
    }
    agy::write_request(&env.agy_requests, &stem, &body)?;
    let file = agy::answer_path(&env.agy_requests, &stem);
    let answer = agy::wait_answer(&file, Duration::from_secs(env.agy_wait_secs))?;
    answer.verify_match(Some(&request_id), project, name, Some(session))?;
    if answer.ok && answer.archived == Some(true) {
        return Ok(());
    }
    Err(format!("antigravity archive was not confirmed: {}", answer.error_text()))
}
