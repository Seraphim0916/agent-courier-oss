//! A trial machine with scripted vendors and a scripted courier.

use super::*;
use crate::model::{read_workers, WorkerRow};
use crate::testing;
use serde_json::json;
use tempfile::TempDir;

const JOB: &str = "check job";
pub const STATE_DIR: &str = "state_dir = \"/tmp/state\"\n";
pub const WITH_TARGET: &str =
    "state_dir = \"/tmp/state\"\n\n[[targets]]\nid = \"alpha.w1\"\ninbox_dir = \"/mail\"\n\n";

pub struct Trial {
    pub tmp: TempDir,
    pub env: Env,
    pub codex: FakeCodex,
    pub grok: FakeGrok,
    pub courier: FakeCourier,
}

impl Trial {
    /// `config` empty: no courier config file.
    pub fn new(config: &str) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let env = testing::env(tmp.path());
        if !config.is_empty() {
            fs::write(&env.courier_config, config).unwrap();
        }
        fs::write(&env.grok_socket, "").unwrap();
        let folder = tmp.path().join("alpha").display().to_string();
        let trial = Self {
            tmp,
            env,
            codex: FakeCodex::default(),
            grok: FakeGrok { folder: folder.clone(), status: "IDLE", ..Default::default() },
            courier: FakeCourier::default(),
        };
        trial.sidebar(&folder);
        trial
    }

    pub fn sidebar(&self, folder: &str) {
        let state = json!({"workspaces": [{"path": folder}]}).to_string();
        fs::write(&self.env.grok_sidebar, state).unwrap();
    }

    pub fn open(&mut self, effort: Option<&str>) -> Result<String, StepError> {
        self.open_in("alpha", effort)
    }

    pub fn open_in(&mut self, project: &str, effort: Option<&str>) -> Result<String, StepError> {
        let (codex, courier) = (&mut self.codex, &mut self.courier);
        cmd_open(&self.env, project, "w1", JOB, None, effort, codex, courier)
    }

    pub fn open_grok(&mut self, effort: Option<&str>) -> Result<String, StepError> {
        let (grok, courier) = (&mut self.grok, &mut self.courier);
        cmd_open_grok(&self.env, "alpha", "w1", JOB, None, effort, grok, courier)
    }

    pub fn open_agy(&mut self, model: Option<&str>) -> Result<String, StepError> {
        let courier = &mut self.courier;
        cmd_open_agy_from(&self.env, "alpha", "w1", JOB, model, None, courier)
    }

    pub fn add_claude(&mut self, session: &str) -> Result<AddOutcome, StepError> {
        let courier = &mut self.courier;
        cmd_add(&self.env, "alpha", "claude", "w1", session, courier)
    }

    pub fn close(&mut self, force: bool) -> Result<CloseOutcome, StepError> {
        let (codex, grok, courier) = (&mut self.codex, &mut self.grok, &mut self.courier);
        cmd_close(&self.env, "alpha", "w1", force, codex, grok, courier)
    }

    pub fn send(&mut self, file: &Path) -> Result<PathBuf, StepError> {
        cmd_send_with_grok(&self.env, "alpha", "alpha.w1", file, &mut self.grok)
    }

    pub fn progress(&self) -> Progress {
        let path = progress_path(&self.env.mail_root, "alpha", "w1");
        load_progress(&path).unwrap().unwrap()
    }

    pub fn table(&self) -> PathBuf {
        workers_path(&self.env.mail_root, "alpha")
    }

    pub fn row(&self) -> WorkerRow {
        read_workers(&self.table()).unwrap()[0].clone()
    }
}

#[derive(Default)]
pub struct FakeCodex {
    pub opens: u32,
    pub intros: u32,
    pub archives: u32,
    pub running: bool,
    pub reads: u32,
    pub fail_archive: bool,
}

impl CodexClient for FakeCodex {
    fn open_and_name(&mut self, job: &OpenJob) -> Result<CodexOpened, CodexFail> {
        self.opens += 1;
        let model = job.model.clone().unwrap_or_else(|| "gpt-5.4".into());
        let title = match job.title.as_str() {
            "" => job.title_context.title(&model).unwrap(),
            title => title.into(),
        };
        assert!(title.contains('｜'), "{title}");
        Ok(CodexOpened { session_id: "th-1".into(), model, title })
    }

    fn set_name(&mut self, thread_id: &str, title: &str) -> Result<(), CodexFail> {
        assert_eq!(thread_id, "th-1");
        assert!(title.contains('｜'), "{title}");
        Ok(())
    }

    fn introduce(&mut self, job: &IntroJob) -> Result<(), CodexFail> {
        self.intros += 1;
        assert_eq!(job.thread_id, "th-1");
        for part in [
            "work only on this project",
            "/mail/project-alpha/mailbox-w1.",
            "/alpha/GOAL.md",
            "/mail/project-alpha/mailbox-controller.",
            "open no further workers",
        ] {
            assert!(job.text.contains(part), "{part}: {}", job.text);
        }
        Ok(())
    }

    fn archive(&mut self, thread_id: &str) -> Result<(), CodexFail> {
        self.archives += 1;
        assert_eq!(thread_id, "th-1");
        if !self.fail_archive {
            return Ok(());
        }
        Err(CodexFail {
            step: "archive",
            session_id: Some(thread_id.into()),
            reported_model: None,
            resolved_title: None,
            message: "archive refused".into(),
        })
    }

    fn read_running(&mut self, thread_id: &str) -> Result<bool, CodexFail> {
        self.reads += 1;
        assert_eq!(thread_id, "th-1");
        Ok(self.running)
    }
}

#[derive(Default)]
pub struct FakeGrok {
    pub calls: Vec<(String, Value)>,
    pub session_id: String,
    pub title: String,
    pub status: &'static str,
    pub archived: bool,
    pub folder: String,
    /// The app lists no models, and tells only of the session which one it runs.
    pub reports_only: Option<&'static str>,
}

impl FakeGrok {
    pub fn methods(&self) -> Vec<&str> {
        let calls = self.calls.iter();
        calls.map(|(method, _)| method.as_str()).collect()
    }
}

impl GrokClient for FakeGrok {
    fn post(&mut self, method: &str, body: &Value) -> Result<Value, String> {
        self.calls.push((method.into(), body.clone()));
        let has_owner = body["clientInstanceId"] == "test-window-owner-id";
        Ok(match method {
            "ListModels" if self.reports_only.is_some() => json!({"models": []}),
            "ListModels" => json!({
                "defaultModelId": "grok-4.7",
                "models": [{"modelId": "grok-4.7", "parameters": [
                    {"id": "context", "options": [{"value": "256k"}]},
                    {"id": "reasoning_effort", "options": [{"value": "high"}]},
                    {"id": "fast", "options": [{"value": "false"}]}
                ]}]
            }),
            "CreateSession" => {
                assert!(has_owner, "CreateSession must carry clientInstanceId");
                self.session_id = body["sessionId"].as_str().unwrap().into();
                json!({})
            }
            "PushAgentHostSessionPermissions" => {
                assert!(has_owner, "{method} must carry clientInstanceId");
                json!({"accepted": true})
            }
            "SetSessionTitle" => {
                self.title = body["title"].as_str().unwrap().into();
                json!({})
            }
            "SendMessage" => json!({"turnId": "turn-1", "deliveredAs": "text"}),
            "ListSessions" => {
                let mut session = json!({
                    "sessionId": self.session_id, "title": self.title, "status": self.status,
                    "workspace": {"workspacePaths": [self.folder]},
                });
                match self.reports_only {
                    Some(model) => session["modelId"] = json!(model),
                    None => session["requestedModel"] = json!({"modelId": "grok-4.7"}),
                }
                if self.archived {
                    session["marks"] = json!({"archivedAtMs": 42});
                }
                json!({"sessions": [{"sessionId": "other", "title": "SECRET OTHER"}, session]})
            }
            "SetSessionArchived" => {
                assert_eq!(body["archived"], true);
                self.archived = true;
                json!({})
            }
            other => return Err(format!("{other} HTTP 500: unexpected")),
        })
    }
}

#[derive(Default)]
pub struct FakeCourier {
    pub fail_register: bool,
    pub registers: u32,
    pub baselines: u32,
    pub checks: u32,
    pub listening: bool,
    pub adopt_error: Option<&'static str>,
    pub adopts: u32,
    pub reloads: u32,
}

impl CourierClient for FakeCourier {
    fn register(&mut self, _: &Path, target: RegisterTargetRequest) -> Result<(), String> {
        self.registers += 1;
        assert_eq!(target.role.as_deref(), Some("alpha.w1"));
        assert_eq!(target.controller.as_deref(), Some("alpha.controller"));
        if std::mem::take(&mut self.fail_register) {
            return Err("register exploded".into());
        }
        Ok(())
    }

    fn baseline(&mut self, _: &Path, target: &str) -> Result<(), String> {
        self.baselines += 1;
        assert_eq!(target, "alpha.w1");
        Ok(())
    }

    fn adopt(&mut self, _: &Path, target: &str) -> Result<bool, String> {
        self.adopts += 1;
        assert_eq!(target, "alpha.w1");
        self.adopt_error.map_or(Ok(self.listening), |err| Err(err.into()))
    }

    fn check_config(&mut self, _: &Path) -> Result<(), String> {
        self.checks += 1;
        Ok(())
    }

    fn reload(&mut self, _: &Path) -> Result<(), String> {
        self.reloads += 1;
        Ok(())
    }
}
