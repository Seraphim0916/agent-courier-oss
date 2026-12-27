use crate::cli::{WorkerCli, WorkerCommand};
use courier_core::agy_opener::default_opener_requests_dir;
use courier_worker::{
    codex::{self, CodexDialog},
    courier::LibraryCourier,
    ops::{self, CodexFail},
};
use std::path::PathBuf;

pub(crate) struct WsCodexClient {
    url: String,
}

impl WsCodexClient {
    fn drive(
        &self,
        dialog: &mut CodexDialog,
        seconds: u64,
        step: &'static str,
        thread: String,
    ) -> Result<(), CodexFail> {
        codex::drive_socket(&self.url, dialog, std::time::Duration::from_secs(seconds)).map_err(|message| {
            CodexFail { step, session_id: Some(thread), reported_model: None, resolved_title: None, message }
        })
    }
}

impl ops::CodexClient for WsCodexClient {
    fn open_and_name(&mut self, job: &codex::OpenJob) -> Result<codex::CodexOpened, CodexFail> {
        let mut dialog = CodexDialog::open_and_name(job.clone());
        match codex::drive_socket(&self.url, &mut dialog, std::time::Duration::from_secs(60)) {
            Ok(()) => {
                let Some(session_id) = dialog.session_id().map(|s| s.to_string()) else {
                    return Err(CodexFail {
                        step: "thread",
                        session_id: None,
                        reported_model: None,
                        resolved_title: None,
                        message: "Codex returned no thread id".into(),
                    });
                };
                Ok(codex::CodexOpened {
                    session_id,
                    model: dialog.reported_model().unwrap_or("").to_string(),
                    title: dialog.resolved_title().unwrap_or("").to_string(),
                })
            }
            Err(message) => Err(CodexFail {
                step: dialog.step(),
                session_id: dialog.session_id().map(|s| s.to_string()),
                reported_model: dialog.reported_model().map(|s| s.to_string()),
                resolved_title: dialog.resolved_title().map(|s| s.to_string()),
                message,
            }),
        }
    }

    fn set_name(&mut self, thread_id: &str, title: &str) -> Result<(), CodexFail> {
        let mut dialog = CodexDialog::set_name(thread_id, title);
        self.drive(&mut dialog, 60, "title", thread_id.to_string())
    }

    fn introduce(&mut self, job: &codex::IntroJob) -> Result<(), CodexFail> {
        let mut dialog = CodexDialog::introduce(job.clone());
        self.drive(&mut dialog, 120, "introduce", job.thread_id.clone())
    }

    fn archive(&mut self, thread_id: &str) -> Result<(), CodexFail> {
        let mut dialog = CodexDialog::archive(thread_id);
        self.drive(&mut dialog, 60, "archive", thread_id.to_string())
    }

    fn read_running(&mut self, thread_id: &str) -> Result<bool, CodexFail> {
        let mut dialog = CodexDialog::read_thread(thread_id);
        self.drive(&mut dialog, 60, "turn", thread_id.to_string())?;
        dialog.is_running().ok_or_else(|| CodexFail {
            step: "turn",
            session_id: Some(thread_id.to_string()),
            reported_model: None,
            resolved_title: None,
            message: "thread/read returned no status".into(),
        })
    }
}

pub(crate) struct LiveGrokClient {
    socket: PathBuf,
}

impl ops::GrokClient for LiveGrokClient {
    fn post(&mut self, method: &str, body: &serde_json::Value) -> Result<serde_json::Value, String> {
        courier_worker::grok::curl_post(&self.socket, method, body)
    }
}

pub(crate) fn run_worker_cli(cli: WorkerCli, explicit_cfg: Option<PathBuf>) -> i32 {
    let env = match build_worker_env(&cli, explicit_cfg) {
        Ok(env) => env,
        Err(err) => {
            eprintln!("step env failed: {err}");
            return 1;
        }
    };
    let mut courier = LibraryCourier;
    let mut codex = WsCodexClient { url: env.ws_url.clone() };
    let mut grok = LiveGrokClient { socket: env.grok_socket.clone() };
    let result = match &cli.command {
        WorkerCommand::Open { project, vendor, name, job, model, effort, fork_from } => {
            if let Some(hint) = courier_core::load_worker_settings_from_path(&env.courier_config)
                .ok()
                .and_then(|w| w.open_hint)
                .filter(|h| !h.trim().is_empty())
            {
                eprintln!("{}", hint.trim());
            }
            if fork_from.is_some() && vendor != "antigravity" {
                eprintln!("step vendor failed: --fork-from works for antigravity only");
                return 1;
            }
            match vendor.as_str() {
                "codex" => ops::cmd_open(
                    &env,
                    project,
                    name,
                    job,
                    model.as_deref(),
                    effort.as_deref(),
                    &mut codex,
                    &mut courier,
                ),
                "grok" => ops::cmd_open_grok(
                    &env,
                    project,
                    name,
                    job,
                    model.as_deref(),
                    effort.as_deref(),
                    &mut grok,
                    &mut courier,
                ),
                "antigravity" => ops::cmd_open_agy_from(
                    &env,
                    project,
                    name,
                    job,
                    model.as_deref(),
                    fork_from.as_deref(),
                    &mut courier,
                )
                .map(|session| {
                    match ops::bridge_for(&env, "antigravity", &courier_worker::model::target_id(project, name)) {
                        Some(line) => format!("{session}\n{line}"),
                        None => session,
                    }
                }),
                other => {
                    eprintln!(
                        "step vendor failed: open supports codex, grok, and antigravity (use add for {other})"
                    );
                    return 1;
                }
            }
        }
        WorkerCommand::Add { project, vendor, name, session } => {
            ops::cmd_add(&env, project, vendor.as_str(), name, session, &mut courier).map(
                |ops::AddOutcome { session_id, bridge }| match bridge {
                    Some(line) => format!("{session_id}\n{line}"),
                    None => session_id,
                },
            )
        }
        WorkerCommand::Send { from, to, file } => {
            ops::cmd_send_with_grok(&env, from, to, file, &mut grok).map(|path| path.display().to_string())
        }
        WorkerCommand::Close { project, name, force } => {
            ops::cmd_close(&env, project, name, *force, &mut codex, &mut grok, &mut courier).map(|outcome| {
                if let Some(backup) = &outcome.backup {
                    eprintln!("backup: {}", backup.display());
                }
                outcome.output_line()
            })
        }
        WorkerCommand::List { project } => ops::cmd_list(&env, project.as_deref()),
    };
    match result {
        Ok(text) => {
            println!("{text}");
            0
        }
        Err(err) => {
            if let Some(session) = ops::list_session_if_open(&err) {
                eprintln!("already open");
                if let WorkerCommand::Open { project, vendor, name, .. } = &cli.command {
                    if vendor == "antigravity" {
                        if let Some(line) =
                            ops::bridge_for(&env, "antigravity", &courier_worker::model::target_id(project, name))
                        {
                            println!("{session}\n{line}");
                            return 0;
                        }
                    }
                }
                println!("{session}");
                return 0;
            }
            eprintln!("{err}");
            1
        }
    }
}

pub(crate) fn build_worker_env(
    cli: &WorkerCli,
    explicit_cfg: Option<PathBuf>,
) -> Result<courier_worker::model::Env, String> {
    let home = cli
        .home
        .clone()
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
        .ok_or_else(|| "HOME is unset; pass --home".to_string())?;
    let detected_hostname = detect_local_hostname();
    let host = cli.host.clone().filter(|h| !h.trim().is_empty()).unwrap_or_else(|| detected_hostname.clone());
    let resolve =
        |path: Option<PathBuf>, default: &str| abs_worker_path(path.unwrap_or_else(|| home.join(default)));
    let projects = resolve(cli.projects.clone(), ".config/agent-courier/PROJECTS.tsv");
    let mail_root = resolve(cli.mail_root.clone(), ".local/share/agent-courier/mail");
    let courier_config = resolve(cli.courier_config.clone().or(explicit_cfg), ".config/agent-courier/config.toml");
    let courier_bin = cli
        .courier
        .clone()
        .or_else(|| std::env::current_exe().ok())
        .unwrap_or_else(|| PathBuf::from("agent-courier"));
    let grok_socket = resolve(cli.grok_socket.clone(), ".grok/agent-host-daemon/daemon.sock");
    let grok_sidebar =
        resolve(cli.grok_sidebar.clone(), "Library/Application Support/Cursor/molten/sidebar-state.json");
    let grok_db = resolve(cli.grok_db.clone(), ".grok/agent-host-daemon/data.sqlite");
    let agy_requests =
        abs_worker_path(cli.agy_requests.clone().unwrap_or_else(|| default_opener_requests_dir(&home)));
    Ok(courier_worker::model::Env {
        projects_file: projects,
        mail_root,
        ws_url: cli.ws_url.clone().unwrap_or_else(|| "ws://127.0.0.1:18796".into()),
        courier_config,
        courier_bin,
        host,
        home,
        hostname: detected_hostname,
        now: courier_worker::model::now_rfc3339(),
        grok_socket,
        grok_sidebar,
        grok_db,
        agy_requests,
        agy_wait_secs: std::env::var("PROJECT_WORKER_AGY_WAIT_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&n| n >= 1)
            .unwrap_or(60),
    })
}

pub(crate) fn abs_worker_path(path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        path
    } else {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")).join(path)
    }
}

pub(crate) fn detect_local_hostname() -> String {
    std::process::Command::new("hostname")
        .output()
        .ok()
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".into())
}
