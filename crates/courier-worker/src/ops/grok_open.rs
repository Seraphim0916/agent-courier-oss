//! Open a Grok Build worker and introduce the job.

use super::*;
use crate::grok::{self, OwnerRow};
use crate::model::{progress_files, read_workers};
use serde_json::json;
use std::collections::BTreeSet;

#[allow(clippy::too_many_arguments)]
pub fn cmd_open_grok(
    env: &Env,
    project: &str,
    name: &str,
    job_text: &str,
    model: Option<&str>,
    effort: Option<&str>,
    client: &mut dyn GrokClient,
    courier: &mut dyn CourierClient,
) -> Result<String, StepError> {
    validate_open(name, job_text, model, effort)?;
    let (mut titles, folder) = open_project(env, project, job_text)?;
    let mut progress = begin_open(env, project, name, "grok", &mut titles, folder)?;
    if !progress.thread_open {
        grok::folder_known(&env.grok_sidebar, Path::new(&progress.folder)).step("sidebar")?;
    }
    grok::require_socket(&env.grok_socket).step("socket")?;
    let owners = grok::read_exec_config_owners(&env.grok_db).step("permissions")?;
    let mut host = Host { env, client, owners };

    let models = host.client.post("ListModels", &json!({}));
    let kept = |kept: &str, asked: Option<&str>| given(kept).or(asked.map(String::from));
    let (model, effort) = (kept(&progress.model, model), kept(&progress.effort, effort));
    let chosen = models
        .and_then(|list| grok::choose_model(&list, model.as_deref(), effort.as_deref()))
        .map_err(|err| host.refusal("model", &err))?;
    if let Some(chosen) = &chosen {
        fill(&mut progress.model, &chosen.model_id);
        fill(&mut progress.effort, &chosen.effort);
    }
    let sessions = host.client.post("ListSessions", &grok::list_sessions_body(false));
    let by_tool = tool_opened_sessions(&env.mail_root);
    let owner = grok::pick_active_window_owner(&host.owners, sessions.ok().as_ref(), &by_tool)
        .map_err(|err| host.refusal("permissions", &err))?;
    fill_title(&titles, &mut progress)?;
    prepare_mailbox(env, &mut progress)?;
    if progress.session_id.is_empty() {
        progress.session_id = grok::new_session_id().step("thread")?;
        persist(env, &progress)?;
    }

    if !progress.thread_open {
        let body = grok::create_body_with_owner(&progress.session_id, &owner, &progress.folder);
        host.post(&progress, "thread", "CreateSession", &body)?;
        progress.thread_open = true;
        persist(env, &progress)?;
    }
    if !progress.grok_permissions_pushed {
        let body = grok::full_permissions_body(&progress.session_id, &owner);
        let method = "PushAgentHostSessionPermissions";
        let answer = host.post(&progress, "permissions", method, &body)?;
        if !grok::permissions_accepted(&answer) {
            let message = "Grok Build did not accept full session permissions; conversation closed";
            return Err(host.abandon(&progress, fail("permissions", message)));
        }
        progress.grok_permissions_pushed = true;
        persist(env, &progress)?;
    }
    if !progress.named && !progress.title.is_empty() {
        host.name_session(&mut progress)?;
    }
    let text = intro_text("Grok", &progress);
    let body = grok::send_body(&progress.session_id, &text, chosen.as_ref());
    let sent = host.post(&progress, "introduce", "SendMessage", &body)?;
    grok::require_turn_id(&sent).map_err(|err| host.abandon(&progress, host.refusal("introduce", &err)))?;
    loop {
        let body = grok::list_sessions_body(false);
        let list = host.post(&progress, "verify", "ListSessions", &body)?;
        read_back(&list, &titles, &mut progress)
            .map_err(|err| host.abandon(&progress, host.refusal(err.step, &err.message)))?;
        if progress.named {
            break;
        }
        // The model was not known before; the new title is read back in the next round.
        host.name_session(&mut progress)?;
    }
    progress.introduced = true;
    persist(env, &progress)?;
    finish_registration(env, &mut progress, courier)?;
    Ok(progress.session_id)
}

/// Compares our session with what was asked, or learns its model and title when no model was.
fn read_back(list: &Value, titles: &TitleContext, progress: &mut Progress) -> Result<(), StepError> {
    let session = grok::our_session(list, &progress.session_id).step("verify")?;
    if grok::session_turn_failed(session) {
        return Err(fail("introduce", "Grok first turn failed (possible window sign-out); conversation closed"));
    }
    if progress.model.is_empty() {
        let model = grok::reported_session_model(session)
            .ok_or_else(|| fail("model", "Grok ListSessions reported no model for the opened session"))?;
        progress.model = model.to_string();
    }
    if progress.named {
        grok::require_match(session, &progress.folder, &progress.title, &progress.model).step("verify")?;
    }
    fill_title(titles, progress)
}

/// The agent host while a session is opened. A refusal closes the conversation again.
struct Host<'a> {
    env: &'a Env,
    client: &'a mut dyn GrokClient,
    owners: Vec<OwnerRow>,
}

impl Host<'_> {
    fn refusal(&self, step: &'static str, message: &str) -> StepError {
        fail(step, grok::redact_owner_ids(&self.owners, message))
    }

    fn post(
        &mut self,
        progress: &Progress,
        step: &'static str,
        method: &str,
        body: &Value,
    ) -> Result<Value, StepError> {
        self.client.post(method, body).map_err(|err| self.abandon(progress, self.refusal(step, &err)))
    }

    fn name_session(&mut self, progress: &mut Progress) -> Result<(), StepError> {
        let body = json!({"sessionId": progress.session_id, "title": progress.title});
        self.post(progress, "title", "SetSessionTitle", &body)?;
        progress.named = true;
        persist(self.env, progress)
    }

    /// Archives the conversation and forgets a worker that is not registered yet.
    fn abandon(&mut self, progress: &Progress, refusal: StepError) -> StepError {
        if progress.thread_open {
            let body = grok::archive_body(&progress.session_id);
            let _ = self.client.post("SetSessionArchived", &body);
        }
        if !progress.registered {
            let mail_root = &self.env.mail_root;
            let _ = fs::remove_file(progress_path(mail_root, &progress.project, &progress.name));
            let _ = forget_row(&workers_path(mail_root, &progress.project), progress);
        }
        refusal
    }
}

fn forget_row(table: &Path, progress: &Progress) -> Result<(), String> {
    if !table.exists() {
        return Ok(());
    }
    let _guard = acquire_config_write_lock(table).map_err(full)?;
    let mut rows = read_workers(table)?;
    let before = rows.len();
    rows.retain(|row| row.name != progress.name || row.session_id != progress.session_id);
    if rows.len() != before {
        write_workers(table, &rows)?;
    }
    Ok(())
}

pub(super) fn tool_opened_sessions(mail_root: &Path) -> BTreeSet<String> {
    let projects = fs::read_dir(mail_root).into_iter().flatten().flatten();
    projects
        .flat_map(|project| progress_files(&project.path()))
        .filter(|p| p.vendor == "grok" && p.kind == "open" && !p.session_id.is_empty())
        .map(|p| p.session_id)
        .collect()
}
