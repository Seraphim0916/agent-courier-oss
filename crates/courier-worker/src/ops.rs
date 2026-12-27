//! Open, add, close, send, list. A failed step is named; the next run continues.

use crate::codex::{CodexOpened, IntroJob, OpenJob, TitleContext};
use crate::courier::{control_socket_for_path, full, state_dir_for_home};
use crate::model::{
    load_progress, load_projects, progress_path, project_dir, read_roster, require_on, save_progress, shell_quote,
    target_id, upsert_row, validate_effort, validate_label, validate_model, validate_session, validate_ws_url,
    workers_path, write_workers, Env, Progress,
};
use courier_core::{acquire_config_write_lock, AdapterConfig, RegisterTargetRequest};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub struct StepError {
    pub step: &'static str,
    pub message: String,
}

impl std::fmt::Display for StepError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "step {} failed: {}", self.step, self.message)
    }
}

pub struct CodexFail {
    pub step: &'static str,
    pub session_id: Option<String>,
    pub reported_model: Option<String>,
    pub resolved_title: Option<String>,
    pub message: String,
}

impl From<CodexFail> for StepError {
    fn from(err: CodexFail) -> Self {
        fail(err.step, err.message)
    }
}

pub trait CodexClient {
    fn open_and_name(&mut self, job: &OpenJob) -> Result<CodexOpened, CodexFail>;
    fn set_name(&mut self, thread_id: &str, title: &str) -> Result<(), CodexFail>;
    fn introduce(&mut self, job: &IntroJob) -> Result<(), CodexFail>;
    fn archive(&mut self, thread_id: &str) -> Result<(), CodexFail>;
    fn read_running(&mut self, thread_id: &str) -> Result<bool, CodexFail>;
}

pub trait GrokClient {
    fn post(&mut self, method: &str, body: &Value) -> Result<Value, String>;
}

pub trait CourierClient {
    fn register(&mut self, config: &Path, target: RegisterTargetRequest) -> Result<(), String>;
    fn baseline(&mut self, config: &Path, target: &str) -> Result<(), String>;
    /// Pin the empty mailbox through a running daemon. `false` means that none listens and the
    /// caller may run `baseline`. Any error, including `unknown variant`, must
    /// not fall back and must not stop the daemon.
    fn adopt(&mut self, socket: &Path, target: &str) -> Result<bool, String>;
    fn check_config(&mut self, config: &Path) -> Result<(), String>;
    fn reload(&mut self, socket: &Path) -> Result<(), String>;
}

fn fail(step: &'static str, message: impl Into<String>) -> StepError {
    StepError { step, message: message.into() }
}

/// Names the step in which a plain error happened.
trait InStep<T> {
    fn step(self, step: &'static str) -> Result<T, StepError>;
}

impl<T> InStep<T> for Result<T, String> {
    fn step(self, step: &'static str) -> Result<T, StepError> {
        self.map_err(|err| fail(step, err))
    }
}

fn save(env: &Env, progress: &Progress) -> Result<(), StepError> {
    let path = progress_path(&env.mail_root, &progress.project, &progress.name);
    save_progress(&path, progress).step("row")
}

fn persist(env: &Env, progress: &Progress) -> Result<(), StepError> {
    save(env, progress)?;
    let workers = workers_path(&env.mail_root, &progress.project);
    let _guard = acquire_config_write_lock(&workers).map_err(full).step("row")?;
    let mut rows = read_roster(&env.mail_root, &progress.project).step("row")?;
    upsert_row(&mut rows, progress.to_row());
    write_workers(&workers, &rows).step("row")
}

fn ensure_dir(path: &Path) -> Result<(), String> {
    if path.is_symlink() {
        return Err(format!("refusing symlink {}", path.display()));
    }
    fs::create_dir_all(path).map_err(crate::model::cannot("create", path))
}

/// The project's mail directory, the one Codex `writable_roots` entry.
/// Only the canonical realpath: Codex 0.179 refuses every shell command of a turn when any writable
/// root contains a symlink component (such as `~/.local/share/agent-courier/mail`). The sandbox
/// judges a write by its real path, so writing through the logical path still works.
fn writable_root(env: &Env, project: &str) -> PathBuf {
    let dir = project_dir(&env.mail_root, project);
    dir.canonicalize().unwrap_or(dir)
}

fn fill(slot: &mut String, value: &str) {
    if slot.is_empty() {
        *slot = value.to_string();
    }
}

fn given(value: &str) -> Option<String> {
    (!value.is_empty()).then(|| value.to_string())
}

fn validate_open(name: &str, job: &str, model: Option<&str>, effort: Option<&str>) -> Result<(), StepError> {
    if name == "controller" {
        return Err(fail(
            "name",
            "open does not start the controller; add --name controller for that conversation",
        ));
    }
    validate_label("name", name).step("name")?;
    courier_core::validate_worker_title_job(job).step("job")?;
    model.map_or(Ok(()), validate_model).step("model")?;
    effort.map_or(Ok(()), validate_effort).step("effort")
}

/// What the titles of this project are made of, and the project folder.
fn open_project(env: &Env, project: &str, job: &str) -> Result<(TitleContext, String), StepError> {
    let settings =
        courier_core::load_worker_settings_from_path(&env.courier_config).map_err(full).step("config")?;
    let projects = load_projects(&env.projects_file).step("project")?;
    let found = require_on(&projects, project).step("project")?;
    let titles =
        TitleContext { project_label: found.display_label().to_string(), job: job.trim().to_string(), settings };
    let folder = found.folder(env).step("folder")?;
    Ok((titles, folder.display().to_string()))
}

/// The progress of `worker open`, new or from an earlier try, whose job text wins. The first turn
/// is still to come: an introduced worker is `already-open`.
fn begin_open(
    env: &Env,
    project: &str,
    name: &str,
    vendor: &str,
    titles: &mut TitleContext,
    folder: String,
) -> Result<Progress, StepError> {
    let mut progress = begin(env, project, name, vendor, "open")?;
    fill(&mut progress.job, &titles.job);
    titles.job = progress.job.clone();
    progress.folder = folder;
    Ok(progress)
}

fn fill_title(titles: &TitleContext, progress: &mut Progress) -> Result<(), StepError> {
    if progress.title.is_empty() && !progress.model.is_empty() {
        progress.title = titles.title(&progress.model).step("title")?;
    }
    Ok(())
}

fn prepare_mailbox(env: &Env, progress: &mut Progress) -> Result<(), StepError> {
    if !progress.mailbox_ready {
        ensure_dir(Path::new(&progress.mailbox)).step("mailbox")?;
        ensure_dir(Path::new(&progress.reports)).step("mailbox")?;
        progress.mailbox_ready = true;
        persist(env, progress)?;
    }
    Ok(())
}

fn bind_session(progress: &mut Progress, session: &str) -> Result<(), StepError> {
    fill(&mut progress.session_id, session);
    if progress.session_id != session {
        let (name, bound) = (&progress.name, &progress.session_id);
        let message = format!("worker {name} already has session {bound}; not switching it");
        return Err(fail("session", message));
    }
    Ok(())
}

fn intro_text(vendor: &str, progress: &Progress) -> String {
    let Progress { project, name, mailbox, reports, .. } = progress;
    let folder = progress.folder.trim_end_matches('/');
    format!(
        "You are {name}, a {vendor} worker of project {project} (courier target {project}.{name}).\n\
         You work only on this project.\n\
         Your mailbox is {mailbox}.\n\
         The project's GOAL.md is {folder}/GOAL.md.\n\
         When a letter arrives, write reports as files into {reports}. A report names the letter it answers (the letter's file name in the report's file name or text).\n\
         You open no further workers.\n\
         In this introduction turn: write nothing, look at nothing (call no tools and read no files or folders), answer with one word and end the turn; the first letter brings the work.\n"
    )
}

#[allow(clippy::too_many_arguments)]
pub fn cmd_open(
    env: &Env,
    project: &str,
    name: &str,
    job_text: &str,
    model: Option<&str>,
    effort: Option<&str>,
    codex: &mut dyn CodexClient,
    courier: &mut dyn CourierClient,
) -> Result<String, StepError> {
    validate_open(name, job_text, model, effort)?;
    validate_ws_url(&env.ws_url).step("thread")?;
    let (mut titles, folder) = open_project(env, project, job_text)?;
    let mut progress = begin_open(env, project, name, "codex", &mut titles, folder)?;
    fill(&mut progress.model, model.unwrap_or(""));
    fill(&mut progress.effort, effort.unwrap_or(""));
    fill_title(&titles, &mut progress)?;
    prepare_mailbox(env, &mut progress)?;
    let writable_root = writable_root(env, project).display().to_string();
    if !progress.thread_open {
        let job = OpenJob {
            cwd: progress.folder.clone(),
            title: progress.title.clone(),
            model: given(&progress.model),
            title_context: titles.clone(),
            writable_root: writable_root.clone(),
        };
        // A thread that exists is kept, also when a later step of opening it failed.
        let (opened, failed) = match codex.open_and_name(&job) {
            Ok(opened) => (opened, None),
            Err(CodexFail { step, session_id: Some(session_id), reported_model, resolved_title, message }) => {
                let model = reported_model.unwrap_or_default();
                let title = resolved_title.unwrap_or_default();
                let opened = CodexOpened { session_id, model, title };
                (opened, Some(fail(step, message)))
            }
            Err(err) => return Err(err.into()),
        };
        progress.session_id = opened.session_id;
        if !opened.model.is_empty() {
            progress.model = opened.model;
        }
        if !opened.title.is_empty() {
            progress.title = opened.title;
        }
        progress.thread_open = true;
        progress.named = failed.is_none();
        let saved = persist(env, &progress);
        if let Some(failed) = failed {
            return Err(failed);
        }
        saved?;
    }
    if !progress.named {
        if progress.title.is_empty() && progress.model.is_empty() {
            return Err(fail(
                "model",
                "Codex thread was opened without a reported model; close and retry with --model",
            ));
        }
        fill_title(&titles, &mut progress)?;
        codex.set_name(&progress.session_id, &progress.title)?;
        progress.named = true;
        persist(env, &progress)?;
    }
    finish_registration(env, &mut progress, courier)?;
    codex.introduce(&IntroJob {
        thread_id: progress.session_id.clone(),
        text: intro_text("Codex", &progress),
        effort: given(&progress.effort),
        writable_root,
    })?;
    progress.introduced = true;
    persist(env, &progress)?;
    Ok(progress.session_id)
}

pub fn cmd_add(
    env: &Env,
    project: &str,
    vendor: &str,
    name: &str,
    session: &str,
    courier: &mut dyn CourierClient,
) -> Result<AddOutcome, StepError> {
    validate_label("name", name).step("name")?;
    validate_session(session).step("session")?;
    if vendor == "claude" && session.to_ascii_lowercase().starts_with("local_") {
        return Err(fail(
            "session",
            "Claude desktop 'local_' session IDs do not match transcript files; pass $CLAUDE_CODE_SESSION_ID instead.",
        ));
    }
    if let AdapterConfig::CodexWs { ws_url, .. } = adapter_for(env, project, vendor)? {
        validate_ws_url(&ws_url).step("register")?;
    }
    let projects = load_projects(&env.projects_file).step("project")?;
    let found = require_on(&projects, project).step("project")?;
    found.folder(env).step("folder")?;
    let session_id = match begin(env, project, name, vendor, "add") {
        Err(err) if err.step == "already-open" => err.message,
        Err(err) => return Err(err),
        Ok(mut progress) => {
            bind_session(&mut progress, session)?;
            prepare_mailbox(env, &mut progress)?;
            finish_registration(env, &mut progress, courier)?;
            progress.session_id
        }
    };
    Ok(AddOutcome { session_id, bridge: bridge_for(env, vendor, &target_id(project, name)) })
}

#[derive(Debug)]
pub struct AddOutcome {
    pub session_id: String,
    pub bridge: Option<String>,
}

fn adapter_for(env: &Env, project: &str, vendor: &str) -> Result<AdapterConfig, StepError> {
    Ok(match vendor {
        "codex" => AdapterConfig::CodexWs {
            ws_url: env.ws_url.clone(),
            timeout_ms: 8_000,
            writable_roots: vec![writable_root(env, project)],
        },
        "claude" | "antigravity" => AdapterConfig::LocalBridge { socket_path: None, timeout_ms: 25_000 },
        "grok" => AdapterConfig::GrokAgentHost { socket_path: Some(env.grok_socket.clone()), timeout_ms: 30_000 },
        other => {
            let message = format!("vendor {other:?} is not claude, antigravity, codex, or grok");
            return Err(fail("vendor", message));
        }
    })
}

pub fn bridge_for(env: &Env, vendor: &str, target: &str) -> Option<String> {
    let quote = |path: &Path| shell_quote(&path.display().to_string());
    let bridge = |backend: &str| {
        let (bin, config) = (quote(&env.courier_bin), quote(&env.courier_config));
        let target = shell_quote(target);
        format!("{bin} --config {config} bridge --target {target} {backend}")
    };
    match vendor {
        "claude" => {
            let transcripts = quote(&env.home.join(".claude/projects"));
            let backend = format!("claude-socket --transcript-dir {transcripts}");
            Some(bridge(&backend))
        }
        "antigravity" => Some(bridge("agy-sidecar")),
        _ => None,
    }
}

fn begin(env: &Env, project: &str, name: &str, vendor: &str, kind: &str) -> Result<Progress, StepError> {
    let progress = load_progress(&progress_path(&env.mail_root, project, name))
        .step("row")?
        .unwrap_or_else(|| Progress::fresh(env, project, name, vendor, kind));
    let refuse = |step, why: &str| Err(fail(step, format!("worker {name} {why}")));
    if progress.closed {
        return refuse("name", "is closed; files were kept, pick another name");
    }
    if progress.closing {
        return refuse("name", "is closing; run close to finish the undo");
    }
    if progress.kind != kind {
        let was = &progress.kind;
        return refuse("name", &format!("was started with {was}, not {kind}"));
    }
    if progress.vendor != vendor {
        return refuse("vendor", &format!("is {}, not {vendor}", progress.vendor));
    }
    if progress.row_state() == "open" {
        return Err(fail("already-open", progress.session_id));
    }
    Ok(progress)
}

fn finish_registration(
    env: &Env,
    progress: &mut Progress,
    courier: &mut dyn CourierClient,
) -> Result<(), StepError> {
    let id = target_id(&progress.project, &progress.name);
    let config = &env.courier_config;
    if !progress.registered {
        let target = RegisterTargetRequest {
            id: id.clone(),
            inbox: PathBuf::from(&progress.mailbox),
            session: progress.session_id.clone(),
            adapter: adapter_for(env, &progress.project, &progress.vendor)?,
            state_dir: Some(state_dir_for_home(config, &env.home)),
            role: Some(id.clone()),
            controller: Some(target_id(&progress.project, "controller")),
        };
        courier.register(config, target).step("register")?;
        progress.registered = true;
        persist(env, progress)?;
    }
    if !progress.baselined {
        // Only when nothing listens: an error, including an older daemon's `unknown variant`,
        // ends the step.
        let adopted = config.is_file() && {
            let socket = control_socket_for_path(config).step("baseline")?;
            courier.adopt(&socket, &id).step("baseline")?
        };
        if !adopted {
            courier.baseline(config, &id).step("baseline")?;
        }
        progress.baselined = true;
        persist(env, progress)?;
    }
    Ok(())
}

/// The session when the worker was already open, which is no failure.
pub fn list_session_if_open(err: &StepError) -> Option<&str> {
    (err.step == "already-open").then_some(err.message.as_str())
}

mod agy_open;
mod close;
mod grok_open;
mod letters;
pub use agy_open::cmd_open_agy_from;
pub use close::{cmd_close, CloseOutcome};
pub use grok_open::cmd_open_grok;
pub use letters::{cmd_list, cmd_send_with_grok};

#[cfg(test)]
mod tests;
