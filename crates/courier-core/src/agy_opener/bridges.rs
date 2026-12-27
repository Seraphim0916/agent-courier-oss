//! Answer files, worker-table inspection, and supervised sidecar bridges.
use super::*;

pub(super) fn write_answer_atomic(answer_path: &Path, answer: &OpenAnswer, token: &RedactedToken) -> Result<()> {
    let mut safe = answer.clone();
    safe.error = safe.error.map(|err| token.redact(&err));
    let mut bytes = serde_json::to_vec_pretty(&safe)?;
    bytes.push(b'\n');
    let parent = answer_path.parent().ok_or_else(|| anyhow!("answer path has no parent directory"))?;
    let fname = answer_path.file_name().and_then(|n| n.to_str()).unwrap_or("answer.json");
    let tmp_path = parent.join(format!(".{fname}.tmp.{}", std::process::id()));
    fs::write(&tmp_path, &bytes)?;
    fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o644))?;
    fs::rename(&tmp_path, answer_path)?;
    Ok(())
}

impl OpenerConfig {
    pub(super) fn report(&self, message: impl fmt::Display) {
        let message = self.csrf_token.redact(&message.to_string());
        eprintln!("agent-courier[agy-opener]: {message}");
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DesiredBridgeSpec {
    target_id: String,
    session_id: String,
    socket_path: Option<PathBuf>,
}

/// Whether the newest row of a worker shows an open Antigravity worker; `None` without a row.
fn listed_as_antigravity(tsv_path: &Path, worker_name: &str, session_id: &str) -> Option<bool> {
    let raw = fs::read_to_string(tsv_path).ok()?;
    let mut lines = raw.lines().filter(|l| !l.trim().is_empty());
    let header: Vec<String> =
        lines.next()?.split('\t').map(|c| c.trim().to_ascii_lowercase().replace(' ', "_")).collect();
    let column = |names: &[&str]| header.iter().position(|c| names.contains(&c.as_str()));
    let name = column(&["name"]).unwrap_or(0);
    let vendor = column(&["vendor"]).unwrap_or(1);
    let session = column(&["session_id", "session"]).unwrap_or(5);
    let state = column(&["state"]);
    let cell = |line: &str, column| line.split('\t').nth(column).unwrap_or("").trim().to_string();
    let row = lines.rfind(|line| {
        cell(line, name) == worker_name || (!session_id.is_empty() && cell(line, session) == session_id)
    })?;
    let closed = state.is_some_and(|state| cell(row, state).eq_ignore_ascii_case("closed"));
    let vendor = cell(row, vendor).to_ascii_lowercase();
    Some(!closed && matches!(vendor.as_str(), "antigravity" | "agy"))
}

/// The worker name of a `<project>.<name>` target.
fn project_worker_name(id: &str) -> Option<&str> {
    let (project, name) = id.split_once('.')?;
    let is_worker =
        !project.is_empty() && !name.is_empty() && !name.contains('.') && !name.eq_ignore_ascii_case("controller");
    is_worker.then_some(name)
}

pub(super) fn desired_bridges(
    cfg: &OpenerConfig,
    known_agy_sessions: &BTreeSet<String>,
) -> Result<(BTreeMap<String, DesiredBridgeSpec>, Vec<PathBuf>)> {
    let mut desired = BTreeMap::new();
    let mut project_dirs_to_watch = Vec::new();
    // Reuse courier-core's single authoritative TOML configuration parser.
    let parsed = CourierConfig::load_unvalidated_from_path(&cfg.courier_config)?;
    let host_socket = cfg.host_bridge_socket.as_deref();
    let host_socket = host_socket.map(crate::config::resolve_with_canonical_ancestor);
    for target in parsed.targets {
        let socket = crate::config::effective_local_bridge_socket(&parsed.state_dir, &target);
        if cfg.host_target_id.as_ref() == Some(&target.id) || (host_socket.is_some() && socket == host_socket) {
            continue;
        }
        let Some(worker_name) = project_worker_name(&target.id) else {
            continue;
        };
        let AdapterConfig::LocalBridge { socket_path, .. } = target.adapter else {
            continue;
        };
        let mail_dir = target.inbox_dir.parent();
        if let Some(dir) = mail_dir {
            if !project_dirs_to_watch.iter().any(|known| known == dir) {
                project_dirs_to_watch.push(dir.to_path_buf());
            }
        }
        let listed = mail_dir
            .and_then(|dir| listed_as_antigravity(&dir.join("WORKERS.tsv"), worker_name, &target.session_id));
        let is_agy = listed.unwrap_or_else(|| {
            let sid = target.session_id.trim();
            !sid.is_empty()
                && !sid.contains('/')
                && (known_agy_sessions.contains(sid)
                    || cfg.transcript_root.join(sid).exists()
                    || cfg.conversations_dir.join(format!("{sid}.db")).exists())
        });
        if is_agy {
            desired.insert(
                target.id.clone(),
                DesiredBridgeSpec { target_id: target.id, session_id: target.session_id, socket_path },
            );
        }
    }

    Ok((desired, project_dirs_to_watch))
}

pub(super) struct RunningBridge {
    pub(super) spec: DesiredBridgeSpec,
    pub(super) child: Child,
    pub(super) stdin_lifeline: Option<tokio::process::ChildStdin>,
}

pub(super) async fn stop_bridge(mut bridge: RunningBridge) {
    drop(bridge.stdin_lifeline.take());
    let pid = bridge.child.id();
    if let Some(pid) = pid.and_then(|pid| rustix::process::Pid::from_raw(pid as i32)) {
        let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
    }
    let exited = tokio::time::timeout(BRIDGE_STOP_TIMEOUT, bridge.child.wait());
    if exited.await.is_err() {
        let _ = bridge.child.kill().await;
        let _ = bridge.child.wait().await;
    }
}

pub(super) fn spawn_bridge(cfg: &OpenerConfig, spec: &DesiredBridgeSpec) -> Result<RunningBridge> {
    let courier_exe = match &cfg.courier_bin {
        Some(bin) => bin.clone(),
        None => {
            std::env::current_exe().context("cannot resolve current_exe() for spawning agent-courier bridge")?
        }
    };
    let mut cmd = Command::new(&courier_exe);
    cmd.args(["bridge", "--config"]).arg(&cfg.courier_config).args([
        "--target",
        &spec.target_id,
        "--exit-on-stdin-eof",
    ]);
    if let Some(sock) = &spec.socket_path {
        cmd.arg("--bridge-socket").arg(sock);
    }
    cmd.args(["agy-sidecar", "--transcript-root"])
        .arg(&cfg.transcript_root)
        .args(["--agentapi-bin", &cfg.agentapi_bin])
        .args(["--confirm-wait-ms", "5000", "--exec-timeout-ms", "15000"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = cmd.spawn().with_context(|| {
        let id = &spec.target_id;
        format!("failed to spawn agent-courier bridge for '{id}'")
    })?;
    let stdin_lifeline = child.stdin.take();
    Ok(RunningBridge { spec: spec.clone(), child, stdin_lifeline })
}

pub(super) fn seed_known_sessions_from_answers(requests_dir: &Path) -> BTreeSet<String> {
    let entries = fs::read_dir(requests_dir).into_iter().flatten().flatten();
    entries
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".answer.json"))
        .filter_map(|entry| fs::read_to_string(entry.path()).ok())
        .filter_map(|raw| serde_json::from_str::<OpenAnswer>(&raw).ok())
        .filter(|ans| ans.ok && ans.action.as_deref() != Some("archive"))
        .filter_map(|ans| ans.conversation_id)
        .collect()
}

pub(super) fn orphan_claim_answer(req: Option<&OpenRequest>, claim_path: &Path) -> OpenAnswer {
    let claim = fs::read_to_string(claim_path).unwrap_or_default();
    let claim: Value = serde_json::from_str(&claim).unwrap_or_default();
    let claimed = |key: &str| claim[key].as_str().map(str::to_string);
    let asked = |text: &str| trimmed(Some(text)).map(str::to_string);
    let project = req.and_then(|r| asked(&r.project)).or_else(|| claimed("project"));
    let name = req.and_then(|r| asked(&r.name)).or_else(|| claimed("name"));
    let title = claimed("title")
        .filter(|title| !title.is_empty())
        .or_else(|| {
            let r = req.filter(|r| asked(&r.project).is_some() && asked(&r.name).is_some())?;
            resolve_conversation_title(&r.project, &r.name, r.title.as_deref()).ok()
        })
        .or_else(|| {
            let (project, name) = (project.as_ref()?, name.as_ref()?);
            Some(format_conversation_title(project, name))
        });
    let shown_title = title.as_deref().unwrap_or("<unknown title>");
    let error = format!(
        "request was already claimed without an answer: a conversation may already exist under title '{shown_title}' and must be looked up before opening another"
    );
    OpenAnswer {
        request_id: req.and_then(|r| r.request_id.clone()).or_else(|| claimed("request_id")),
        project,
        name,
        title,
        project_id: claimed("project_id"),
        model: req.and_then(|r| trimmed(r.model.as_deref()).map(str::to_string)),
        error: Some(error),
        ..OpenAnswer::default()
    }
}
