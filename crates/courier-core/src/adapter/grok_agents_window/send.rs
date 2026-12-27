//! Host lock, cua-driver calls, and the send session for the Agents Window.
use super::assess::refuse;
use super::session::compact_detail;
use super::*;
use crate::adapter::{apply_clean_agent_env, collect_output};
use anyhow::Result;
use async_trait::async_trait;
use serde_json::{json, Value};
use std::path::Path;
use std::process::{Output, Stdio};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

#[derive(Debug, Clone)]
pub struct AgentsWindowPath {
    pub title: String,
    pub cua_driver_bin: PathBuf,
    pub lock_path: PathBuf,
    pub timing: WindowTiming,
    pub preserve_env: Vec<String>,
    /// Injectable for tests; production uses `OPEN_BIN`, `PGREP_BIN`, `IOREG_BIN` and
    /// `APP_EXECUTABLE`.
    pub open_bin: PathBuf,
    pub pgrep_bin: PathBuf,
    pub ioreg_bin: PathBuf,
    pub app_executable: String,
}

/// Holds an `flock(LOCK_EX)` on the lock file until dropped.
pub(super) struct HostLock {
    _file: std::fs::File,
}

fn try_flock(file: &std::fs::File) -> bool {
    rustix::fs::flock(file, rustix::fs::FlockOperation::NonBlockingLockExclusive).is_ok()
}

pub(super) async fn acquire_lock(path: &Path, wait_ms: u64, poll_ms: u64) -> Result<Option<HostLock>> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    if let Some(dir) = path.parent() {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let deadline = Instant::now() + Duration::from_millis(wait_ms);
    loop {
        if try_flock(&file) {
            return Ok(Some(HostLock { _file: file }));
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        tokio::time::sleep(Duration::from_millis(poll_ms.max(10))).await;
    }
}

#[async_trait]
pub(super) trait WindowOps: Send + Sync {
    async fn find_window(&self, sess: &str) -> Result<(Option<BetaWindow>, usize)>;
    async fn read_state(&self, sess: &str, w: &BetaWindow, query: &str) -> Result<WindowSnapshot>;
    async fn set_value(&self, sess: &str, w: &BetaWindow, token: &str, value: &str) -> Result<Value>;
    async fn click(&self, sess: &str, w: &BetaWindow, token: &str) -> Result<Value>;
    async fn app_running(&self) -> Result<bool>;
    async fn open_deeplink(&self, thread_id: &str) -> Result<()>;
    async fn hid_idle_ms(&self) -> Result<Option<u64>>;
    async fn capture_frontmost_app(&self, sess: &str, beta_pid: Option<i64>) -> Option<PriorFrontApp>;
    async fn restore_frontmost_app(&self, sess: &str, app: &PriorFrontApp) -> Result<()>;
}

impl AgentsWindowPath {
    pub fn new(title: String, cua_driver_bin: Option<PathBuf>, preserve_env: Vec<String>) -> Result<Self> {
        let cua_driver_bin = match cua_driver_bin {
            Some(p) => p,
            None => default_cua_driver_bin()?,
        };
        Ok(Self {
            title,
            cua_driver_bin,
            lock_path: default_lock_path()?,
            timing: WindowTiming::default(),
            preserve_env,
            open_bin: PathBuf::from(OPEN_BIN),
            pgrep_bin: PathBuf::from(PGREP_BIN),
            ioreg_bin: PathBuf::from(IOREG_BIN),
            app_executable: APP_EXECUTABLE.to_string(),
        })
    }

    /// Override the `ioreg` executable path (primarily for tests).
    pub fn with_ioreg_bin(mut self, path: impl Into<PathBuf>) -> Self {
        self.ioreg_bin = path.into();
        self
    }

    pub(super) async fn cua_call(&self, sess: &str, tool: &str, args: &Value) -> Result<Value> {
        // Snapshots belong to the session that read them; a one-shot call without a label
        // ends its session on exit, so every call of one run carries the same label.
        let mut args = args.clone();
        args["session"] = json!(sess);
        let mut cmd = Command::new(&self.cua_driver_bin);
        cmd.args(["call", tool])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        apply_clean_agent_env(&mut cmd, &[], &self.preserve_env);
        let mut child = cmd.spawn()?;
        let limit = Duration::from_millis(self.timing.call_timeout_ms);
        // The stdin write sits inside the timeout too: a stalled cua-driver must not hold the
        // host lock forever (kill_on_drop reaps the child when the future is dropped).
        let waited = tokio::time::timeout(limit, async {
            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(args.to_string().as_bytes()).await?;
                stdin.shutdown().await?;
            }
            collect_output(child, MAX_CUA_OUTPUT_BYTES, limit).await
        });
        let run = waited.await.unwrap_or(Ok(None))?;
        let Some((code, stdout, stderr)) = run else {
            bail!("cua-driver {tool} timed out after {}ms", limit.as_millis());
        };
        if code != Some(0) {
            let detail = if stderr.trim().is_empty() { stdout } else { stderr };
            let detail = compact_detail(&detail);
            bail!("cua-driver {tool} exited {code:?}: {detail}");
        }
        serde_json::from_str(stdout.trim()).map_err(|e| anyhow!("cua-driver {tool} output is not JSON: {e}"))
    }

    /// Run a system tool without input, bounded by the call timeout.
    async fn run_tool(&self, mut cmd: Command, what: &str) -> Result<Output> {
        cmd.stdin(Stdio::null()).kill_on_drop(true);
        let limit = Duration::from_millis(self.timing.call_timeout_ms);
        let waited = tokio::time::timeout(limit, cmd.output()).await;
        Ok(waited.map_err(|_| anyhow!("{what} timed out"))??)
    }
}

#[async_trait]
impl WindowOps for AgentsWindowPath {
    /// The Beta window, if any, and how many Grok Build windows are listed in total.
    async fn find_window(&self, sess: &str) -> Result<(Option<BetaWindow>, usize)> {
        let windows = self.cua_call(sess, "list_windows", &json!({"app": APP_NAME})).await?;
        Ok((pick_beta_window(&windows), count_app_windows(&windows)))
    }

    async fn read_state(&self, sess: &str, w: &BetaWindow, query: &str) -> Result<WindowSnapshot> {
        let query = json!({
            "pid": w.pid, "window_id": w.window_id, "query": query, "include_screenshot": false,
            "max_elements": READ_MAX_ELEMENTS, "timeout_ms": READ_TIMEOUT_MS, "tree_format": "elements",
        });
        let raw = self.cua_call(sess, "get_window_state", &query).await?;
        parse_snapshot(&raw)
    }

    async fn set_value(&self, sess: &str, w: &BetaWindow, token: &str, value: &str) -> Result<Value> {
        let args = json!({
            "pid": w.pid, "window_id": w.window_id, "element_token": token, "value": value,
        });
        self.cua_call(sess, "set_value", &args).await
    }

    async fn click(&self, sess: &str, w: &BetaWindow, token: &str) -> Result<Value> {
        let args = json!({"pid": w.pid, "window_id": w.window_id, "element_token": token});
        self.cua_call(sess, "click", &args).await
    }

    /// Whether the Grok Build main process is running (`pgrep -f` on its executable path).
    async fn app_running(&self) -> Result<bool> {
        let pattern = format!("^{}( |$)", regex::escape(&self.app_executable));
        let mut cmd = Command::new(&self.pgrep_bin);
        cmd.args(["-f", "--", &pattern]);
        match self.run_tool(cmd, "pgrep").await?.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            other => bail!("pgrep exited {other:?}"),
        }
    }

    async fn open_deeplink(&self, thread_id: &str) -> Result<()> {
        let mut cmd = Command::new(&self.open_bin);
        cmd.args(["-g", &deeplink_url(thread_id)]);
        apply_clean_agent_env(&mut cmd, &[], &self.preserve_env);
        let out = self.run_tool(cmd, "open -g").await?;
        if !out.status.success() {
            bail!("open -g exited {:?}: {}", out.status.code(), String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    }

    /// Query macOS hardware HID idle milliseconds via `ioreg -c IOHIDSystem`.
    async fn hid_idle_ms(&self) -> Result<Option<u64>> {
        let mut cmd = Command::new(&self.ioreg_bin);
        cmd.args(["-c", "IOHIDSystem"]);
        let out = self.run_tool(cmd, "ioreg").await?;
        let idle_ns = parse_hid_idle_ns(&String::from_utf8_lossy(&out.stdout));
        Ok(idle_ns.filter(|_| out.status.success()).map(|ns| ns / 1_000_000))
    }

    /// Best-effort read of the currently active GUI application prior to `open_deeplink`.
    async fn capture_frontmost_app(&self, sess: &str, beta_pid: Option<i64>) -> Option<PriorFrontApp> {
        let apps = self.cua_call(sess, "list_apps", &json!({})).await.ok()?;
        pick_prior_frontmost_app(&apps, beta_pid)
    }

    /// Restore focus to a previously captured frontmost GUI application without activating Grok
    /// Build or modifying any target window position.
    async fn restore_frontmost_app(&self, sess: &str, app: &PriorFrontApp) -> Result<()> {
        let args = json!({"pid": app.pid});
        self.cua_call(sess, "bring_to_front", &args).await?;
        Ok(())
    }
}

impl AgentsWindowPath {
    /// Wait briefly for macOS HID idle time before calling fallback `open_deeplink`.
    pub(super) async fn wait_for_hid_idle(&self, ops: &dyn WindowOps) -> Result<(), Refusal> {
        let (min_ms, wait_ms) = (self.timing.hid_idle_min_ms, self.timing.hid_idle_wait_ms);
        if min_ms == 0 {
            return Ok(());
        }
        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        // Do not deadlock delivery if HID idle telemetry is unavailable on this host.
        while let Ok(Some(idle_ms)) = ops.hid_idle_ms().await {
            if !should_defer_for_hid_idle(Some(idle_ms), min_ms) {
                break;
            }
            if Instant::now() >= deadline {
                let evidence = format!(
                    "user input active (HID idle {idle_ms}ms < {min_ms}ms after waiting {wait_ms}ms); put off so as not to get in the way, nothing written"
                );
                return Err(refuse(AdapterOutcomeKind::SessionBusy, evidence));
            }
            tokio::time::sleep(Duration::from_millis(self.timing.poll_ms.max(10))).await;
        }
        Ok(())
    }

    pub(super) async fn maybe_restore_frontmost(
        &self,
        ops: &dyn WindowOps,
        sess: &str,
        prior: Option<&PriorFrontApp>,
    ) -> String {
        let Some(app) = prior else {
            return String::new();
        };
        match ops.restore_frontmost_app(sess, app).await {
            Ok(()) => format!("restored prior frontmost app '{}'; ", app.name),
            Err(e) => format!("focus restore for '{}' failed ({e}); ", app.name),
        }
    }

    /// Restore the composer to empty with a token from a snapshot that showed our chat and our
    /// write; re-read to confirm. Returns a short note for the evidence.
    pub(super) async fn restore(
        &self,
        ops: &dyn WindowOps,
        sess: &str,
        w: &BetaWindow,
        prompt_token: &str,
    ) -> String {
        if let Err(e) = ops.set_value(sess, w, prompt_token, "").await {
            return format!("restore failed: {e}");
        }
        match ops.read_state(sess, w, WINDOW_QUERY).await {
            Ok(snap) => match find_prompt(&snap) {
                Some(p) if composer_is_empty(p) => "composer restored to empty".to_string(),
                Some(_) => "restore not confirmed: composer still holds text".to_string(),
                None => "restore not confirmed: composer not visible".to_string(),
            },
            Err(e) => format!("restore not confirmed: {e}"),
        }
    }

    /// After an abort: re-read and clear the composer only if our chat is shown and the composer
    /// holds exactly our text. Returns a short note for the evidence.
    pub(super) async fn clear_own_text(
        &self,
        ops: &dyn WindowOps,
        sess: &str,
        w: &BetaWindow,
        text: &str,
        query: &str,
    ) -> String {
        let snap = match ops.read_state(sess, w, query).await {
            Ok(s) => s,
            Err(e) => return format!("composer not checked: {e}"),
        };
        if snap.truncated {
            return "composer not cleared: read truncated".to_string();
        }
        if !heading_matches(&snap, &self.title) {
            let shown = current_heading(&snap);
            return format!("composer not cleared: window shows '{shown}'");
        }
        match find_prompt(&snap) {
            None => "composer not visible".to_string(),
            Some(p) if composer_is_empty(p) => "composer empty".to_string(),
            Some(p) if composer_holds_text(p, text) => self.restore(ops, sess, w, &snap.token(p)).await,
            Some(_) => "composer holds other text; left alone".to_string(),
        }
    }

    /// The heading says only the title, and another chat may have the same.
    pub(super) fn title_exists_twice(&self, count: usize) -> Refusal {
        let evidence = format!(
            "ambiguous sidebar thread match: {count} sidebar buttons match '{}'; refusing to misclick or open deep link",
            self.title
        );
        refuse(AdapterOutcomeKind::ProvenNotSent, evidence)
    }

    /// Grok Build is in front, or it cannot be told what is: input may be going into its window.
    pub(super) async fn may_be_typed_in(&self, ops: &dyn WindowOps, sess: &str, w: &BetaWindow) -> bool {
        self.timing.hid_idle_min_ms > 0 && ops.capture_frontmost_app(sess, Some(w.pid)).await.is_none()
    }

    pub(super) async fn wait_while_typed_in(
        &self,
        ops: &dyn WindowOps,
        sess: &str,
        w: &BetaWindow,
    ) -> Result<(), Refusal> {
        if self.may_be_typed_in(ops, sess, w).await {
            self.wait_for_hid_idle(ops).await?;
        }
        Ok(())
    }
}
