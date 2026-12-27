//! Watch request folders and keep per-worker sidecar bridges running.
use super::bridges::*;
use super::open::*;
use super::rpc::*;
use super::*;
use crate::fs_sec::NodeIdentity;
use crate::watcher::SelfHealingWatcher;
use tokio::signal::unix::{signal, SignalKind};

// Project paths may be symlinks. Track the actual directory, not the link.
fn project_directory(dir: &Path) -> Option<NodeIdentity> {
    let meta = fs::metadata(dir).ok()?;
    meta.is_dir().then(|| NodeIdentity { dev: meta.dev(), ino: meta.ino() })
}

struct Supervisor {
    cfg: OpenerConfig,
    watches: SelfHealingWatcher,
    known_agy_sessions: BTreeSet<String>,
    retried_partial: BTreeSet<PathBuf>,
    running: BTreeMap<String, RunningBridge>,
    /// Failed starts in a row and when to try again.
    backoff: BTreeMap<String, (u32, Instant)>,
    project_dirs: Vec<PathBuf>,
}

fn earlier(a: Option<Instant>, b: Option<Instant>) -> Option<Instant> {
    a.into_iter().chain(b).min()
}

impl Supervisor {
    /// Answer the waiting requests, then bring bridges and watches in line. Gives the time of the
    /// next needed round.
    async fn round(&mut self) -> Option<Instant> {
        let (known, retried) = (&mut self.known_agy_sessions, &mut self.retried_partial);
        let partial = process_pending_requests(&self.cfg, known, retried).await;
        let retry_at = partial.then(|| Instant::now() + PARTIAL_JSON_RETRY_DELAY);
        earlier(retry_at, self.reconcile().await)
    }

    fn back_off(&mut self, id: String, now: Instant) -> Instant {
        let failures = self.backoff.get(&id).map_or(1, |(n, _)| n.saturating_add(1));
        let until = now + Duration::from_secs(1 << (failures.min(5) - 1));
        self.backoff.insert(id, (failures, until));
        until
    }

    async fn reconcile(&mut self) -> Option<Instant> {
        let cfg = &self.cfg;
        let mut watch_dirs = vec![cfg.requests_dir.clone()];
        watch_dirs.extend(cfg.courier_config.parent().map(Path::to_path_buf));
        for dir in [&cfg.transcript_root, &cfg.conversations_dir] {
            if dir.is_dir() {
                watch_dirs.push(dir.clone());
            }
        }
        let desired = desired_bridges(cfg, &self.known_agy_sessions).map(|(desired, dirs)| {
            self.project_dirs = dirs;
            desired
        });
        for dir in &self.project_dirs {
            if !watch_dirs.contains(dir) {
                watch_dirs.push(dir.clone());
            }
        }
        self.watches.reconcile_with(&watch_dirs, project_directory);
        let desired = match desired {
            Ok(desired) => desired,
            Err(err) => {
                cfg.report(format_args!(
                    "courier config '{}' error ({err:#}); keeping {} running bridge(s)",
                    cfg.courier_config.display(),
                    self.running.len()
                ));
                return None;
            }
        };
        // Stop bridges whose target is gone or whose session/socket changed.
        let outdated =
            |(id, bridge): (&String, &RunningBridge)| (desired.get(id) != Some(&bridge.spec)).then(|| id.clone());
        let to_stop: Vec<String> = self.running.iter().filter_map(outdated).collect();
        for id in to_stop {
            if let Some(bridge) = self.running.remove(&id) {
                stop_bridge(bridge).await;
            }
            self.backoff.remove(&id);
        }
        self.backoff.retain(|id, _| desired.contains_key(id));
        // Reap any exited children and arm exponential backoff.
        let now = Instant::now();
        let mut exited = Vec::new();
        for (id, bridge) in &mut self.running {
            if !matches!(bridge.child.try_wait(), Ok(None)) {
                exited.push(id.clone());
            }
        }
        for id in exited {
            self.running.remove(&id);
            self.back_off(id, now);
        }

        // Start desired bridges that are not running and not in backoff.
        let mut earliest_retry = None;
        for (id, spec) in desired {
            if self.running.contains_key(&id) {
                continue;
            }
            let waits = self.backoff.get(&id).map(|(_, until)| *until);
            let retry = match waits.filter(|until| *until > now) {
                Some(until) => until,
                None => match spawn_bridge(&self.cfg, &spec) {
                    Ok(bridge) => {
                        self.running.insert(id, bridge);
                        continue;
                    }
                    Err(err) => {
                        self.cfg.report(err);
                        self.back_off(id, now)
                    }
                },
            };
            earliest_retry = earlier(earliest_retry, Some(retry));
        }
        earliest_retry
    }
}

/// Spawn an isolated, panic-contained opener supervisor task inside `bridge ... agy-sidecar`.
/// Any startup or runtime fault in the opener logs a redacted message and never stops or delays
/// controller wake delivery on the host bridge socket.
pub fn spawn_embedded_opener(spec: EmbeddedOpenerSpec) -> EmbeddedOpenerHandle {
    use futures_util::FutureExt;
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let join = tokio::spawn(async move {
        let label = spec.host_target_id.clone();
        let outcome = std::panic::AssertUnwindSafe(run_embedded(spec, shutdown_rx)).catch_unwind();
        let why = match outcome.await {
            Ok(Ok(())) => return,
            Ok(Err(why)) => why,
            Err(_) => "embedded agy-opener task panicked".to_string(),
        };
        eprintln!("[agent-courier:{label}] {why}; controller bridge continues unaffected");
    });
    EmbeddedOpenerHandle { shutdown_tx, join }
}

async fn run_embedded(
    spec: EmbeddedOpenerSpec,
    shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> Result<(), String> {
    let csrf_token = RedactedToken::from_env().map_err(|err| format!("embedded agy-opener inactive ({err})"))?;
    let ls_address = std::env::var("ANTIGRAVITY_LS_ADDRESS")
        .ok()
        .filter(|address| !address.trim().is_empty())
        .ok_or("embedded agy-opener inactive (missing ANTIGRAVITY_LS_ADDRESS)")?;
    let token = csrf_token.clone();
    let cfg = OpenerConfig {
        requests_dir: spec.requests_dir,
        projects_dir: spec.projects_dir,
        courier_config: spec.courier_config,
        courier_bin: spec.courier_bin,
        transcript_root: spec.transcript_root,
        conversations_dir: spec.conversations_dir,
        agentapi_bin: spec.agentapi_bin,
        ls_address,
        csrf_token,
        host_target_id: Some(spec.host_target_id),
        host_bridge_socket: Some(spec.host_bridge_socket),
    };
    run_opener_until_shutdown(cfg, shutdown_rx).await.map_err(|err| {
        let err = token.redact(&format!("{err:#}"));
        format!("embedded agy-opener stopped ({err})")
    })
}

/// Run the resident event-driven opener and `agent-courier bridge` supervisor until `SIGTERM`/`SIGINT`.
pub async fn run_opener(cfg: OpenerConfig) -> Result<()> {
    let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    run_opener_until_shutdown(cfg, shutdown_rx).await
}

/// Run the event-driven opener and worker bridge supervisor until `SIGTERM`, `SIGINT`, or `shutdown_rx`.
pub async fn run_opener_until_shutdown(
    cfg: OpenerConfig,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    if *shutdown_rx.borrow() {
        return Ok(());
    }
    validate_loopback_ls_address(&cfg.ls_address)?;
    fs::create_dir_all(&cfg.requests_dir).with_context(|| {
        let dir = cfg.requests_dir.display();
        format!("cannot create --requests directory '{dir}'")
    })?;
    let (fs_tx, mut fs_rx) = mpsc::channel(512);
    let mut supervisor = Supervisor {
        watches: SelfHealingWatcher::new(fs_tx)?,
        known_agy_sessions: seed_known_sessions_from_answers(&cfg.requests_dir),
        cfg,
        retried_partial: BTreeSet::new(),
        running: BTreeMap::new(),
        backoff: BTreeMap::new(),
        project_dirs: Vec::new(),
    };
    // Register watches BEFORE initial sweep so zero filesystem events can slip between.
    let first = supervisor.reconcile().await;
    let mut next_timer = earlier(first, supervisor.round().await);

    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;
    let mut sigchld = signal(SignalKind::child())?;
    let mut debounce_deadline: Option<Instant> = None;
    loop {
        let wake_at = earlier(debounce_deadline, next_timer);
        let sleep_fut = crate::daemon::sleep_until_some(wake_at);
        tokio::select! {
            _ = sigterm.recv() => break,
            _ = sigint.recv() => break,
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() { break; }
            }
            Some(_ev) = fs_rx.recv() => {
                while fs_rx.try_recv().is_ok() {}
                debounce_deadline.get_or_insert_with(|| Instant::now() + EVENT_DEBOUNCE);
            }
            _ = sigchld.recv() => {
                debounce_deadline
                    .get_or_insert_with(|| Instant::now() + Duration::from_millis(20));
            }
            () = sleep_fut => {
                debounce_deadline = None;
                next_timer = supervisor.round().await;
            }
        }
    }

    // Graceful shutdown of all managed bridge subprocesses.
    for br in supervisor.running.into_values() {
        stop_bridge(br).await;
    }
    Ok(())
}
