use clap::{Parser, Subcommand, ValueEnum};
use courier_core::adapter::agy_sidecar::DEFAULT_AGY_CONFIRM_WAIT_MS;
use courier_core::adapter::claude_socket::DEFAULT_CLAUDE_CONFIRM_WAIT_MS;
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(
    name = "agent-courier",
    version,
    about = "Cross-platform filesystem inbox courier & non-intrusive wake daemon for local AI coding agents"
)]
pub(crate) struct Cli {
    /// Path to the TOML configuration file.
    #[arg(long, global = true, env = "AGENT_COURIER_CONFIG")]
    pub(crate) config: Option<PathBuf>,

    #[command(subcommand)]
    pub(crate) command: Commands,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Commands {
    /// Run the single resident inbox watcher and delivery daemon.
    Daemon {
        /// Run a single scan-and-dispatch sweep and exit cleanly.
        #[arg(long)]
        once: bool,
    },
    /// Pin currently eligible inbox versions in SQLite without sending any notification.
    Baseline {
        /// Target mailbox identifier (`[[targets]].id`).
        #[arg(long)]
        target: String,
        /// Verified JSON array of filename and SHA-256 pairs; required for a non-empty inbox.
        #[arg(long)]
        snapshot: Option<PathBuf>,
        /// Ask the running daemon over its control socket to adopt a new empty mailbox and reload configuration.
        #[arg(long, conflicts_with = "snapshot")]
        live: bool,
    },
    /// Mark all currently present inbox files as seen/suppressed in SQLite without notifying.
    FastForwardSeen {
        /// Optional target mailbox identifier (`[[targets]].id`); defaults to all targets.
        #[arg(long)]
        mailbox: Option<String>,
        /// Preview exact counts without modifying the ledger.
        #[arg(long)]
        dry_run: bool,
    },
    /// Run a lightweight per-session resident bridge inside a Claude Desktop/TUI descendant tree
    /// or Antigravity sidecar environment, binding `<state_dir>/bridges/<target>.sock` (`0600`),
    /// or supervise per-project Antigravity workers (`bridge agy-opener`).
    Bridge {
        /// Target mailbox identifier matching `[[targets]].id` in the central daemon config
        /// (required for `claude-socket` and `agy-sidecar`; forbidden on `agy-opener`).
        #[arg(long)]
        target: Option<String>,
        /// Optional explicit state directory if config file is not yet created.
        #[arg(long)]
        state_dir: Option<PathBuf>,
        /// Optional explicit bridge socket path override.
        #[arg(long)]
        bridge_socket: Option<PathBuf>,
        /// Internal supervisor lifeline: exit cleanly when stdin pipe reaches EOF.
        #[arg(long, hide = true)]
        exit_on_stdin_eof: bool,
        #[command(subcommand)]
        kind: BridgeSubcommand,
    },
    /// Inspect health, circuit-breaker state, rolling rate usage, and security skip counters.
    Status {
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Preview removal of health and alerts for a retired mailbox with zero batch history.
    PruneRetired {
        /// Exact mailbox ID, absent from the supplied configuration.
        #[arg(long)]
        target: String,
        /// Explicit preview (the default).
        #[arg(long, conflicts_with = "apply")]
        dry_run: bool,
        /// Back up SQLite and remove eligible rows while the daemon is offline.
        #[arg(long)]
        apply: bool,
    },
    /// Reset a halted circuit breaker for a target mailbox (creates an automatic state backup).
    Unhalt {
        /// Target mailbox identifier (`[[targets]].id`).
        target: String,
        /// Preview the unhalt operation without mutating state.
        #[arg(long)]
        dry_run: bool,
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Register or update a mailbox target in the configuration file (and live-reload daemon if active).
    Register(RegisterArgs),
    /// Diagnose configuration, SQLite WAL ledger, watched inboxes, and adapter executables.
    Doctor {
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Validate configuration syntax and static security invariants without starting the daemon.
    CheckConfig {
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Built-in single-shot NDJSON shims for external execution.
    /// Note: Token CLI flags are intentionally absent to prevent `ps` argv leakage!
    Shim {
        #[command(subcommand)]
        kind: ShimOrBridgeBackend,
    },
    /// Send one message to a Grok Build seat through the Beta Agents Window (deep link +
    /// accessibility). Text comes from `--text-file` or stdin, never argv. Prints one JSON line.
    ///
    /// Exit codes: 0 sent (or dry run passed), 1 error (bad input, unreadable text file, HOME
    /// unset), 2 usage error (clap), 3 busy, 4 foreign draft in the composer, 5 chat not loaded
    /// (no window, app not running, heading never matched), 6 proven not sent, 7 delivery
    /// uncertain, 8 already present (the transcript already shows this exact text; nothing sent;
    /// use --allow-duplicate to send it again).
    ///
    /// Every run, `--dry-run` included, opens the deep link (so the window switches to that chat)
    /// and creates `$HOME/.local/state/agent-courier/locks/grok-agents-window.lock`. Thread titles
    /// must be unique among open threads: the `Chat: <title>` heading is the only on-screen
    /// confirmation. A composer that already holds exactly this text is treated as this tool's
    /// own leftover and sent; any other composer text is a draft and is left alone. On a host whose
    /// Grok Build windows are all non-Beta (Default Agents Window type) it defers with
    /// `not_loaded` and never opens the deep link.
    GrokSend {
        /// Thread UUID (the `agent?id=` deep-link id).
        #[arg(long)]
        thread: String,
        /// Exact thread title; the heading must read `Chat: <title>`.
        #[arg(long)]
        title: String,
        /// Read the message text from this file instead of stdin.
        #[arg(long)]
        text_file: Option<PathBuf>,
        /// Run every check up to, but excluding, the first write (still opens the deep link).
        #[arg(long)]
        dry_run: bool,
        /// Send even if the transcript already shows this exact text.
        #[arg(long)]
        allow_duplicate: bool,
        /// `cua-driver` path (default `$HOME/.local/bin/cua-driver`).
        #[arg(long)]
        cua_driver_bin: Option<PathBuf>,
    },
    /// Open, register, message, close, and list per-project workers (`open|add|send|close|list`).
    Worker(WorkerCli),
}

#[derive(Debug, clap::Args)]
pub(crate) struct WorkerCli {
    /// PROJECTS.tsv (project, state, folder_<host> columns).
    #[arg(long, global = true, env = "PROJECT_WORKER_PROJECTS")]
    pub(crate) projects: Option<PathBuf>,
    /// Parent of project-<name>/ mailboxes.
    #[arg(long, global = true, env = "PROJECT_WORKER_MAIL_ROOT")]
    pub(crate) mail_root: Option<PathBuf>,
    /// Codex desktop app-server socket. Loopback only.
    #[arg(long, global = true, env = "PROJECT_WORKER_WS_URL")]
    pub(crate) ws_url: Option<String>,
    /// agent-courier config.toml. Tests must not point this at the live file.
    #[arg(long, global = true, env = "PROJECT_WORKER_COURIER_CONFIG")]
    pub(crate) courier_config: Option<PathBuf>,
    /// agent-courier program.
    #[arg(long, global = true, env = "PROJECT_WORKER_COURIER")]
    pub(crate) courier: Option<PathBuf>,
    /// Which folder_<host> column of PROJECTS.tsv to use.
    #[arg(long, global = true, env = "PROJECT_WORKER_HOST")]
    pub(crate) host: Option<String>,
    /// Home used to expand `~/` in PROJECTS.tsv.
    #[arg(long, global = true, env = "PROJECT_WORKER_HOME")]
    pub(crate) home: Option<PathBuf>,
    /// Grok Build agent-host socket. HTTP/2 prior knowledge. Not the live file in a trial.
    #[arg(long, global = true, env = "PROJECT_WORKER_GROK_SOCKET")]
    pub(crate) grok_socket: Option<PathBuf>,
    /// Grok Build sidebar. Read only. Not the live file in a trial.
    #[arg(long, global = true, env = "PROJECT_WORKER_GROK_SIDEBAR")]
    pub(crate) grok_sidebar: Option<PathBuf>,
    /// Grok Build agent-host SQLite DB (`data.sqlite`). Read only. Not the live file in a trial.
    #[arg(long, global = true, env = "PROJECT_WORKER_GROK_DB")]
    pub(crate) grok_db: Option<PathBuf>,
    /// Directory the Antigravity opener watches for request files.
    #[arg(long, global = true, env = "PROJECT_WORKER_AGY_REQUESTS")]
    pub(crate) agy_requests: Option<PathBuf>,

    #[command(subcommand)]
    pub(crate) command: WorkerCommand,
}

#[derive(Debug, Subcommand)]
pub(crate) enum WorkerCommand {
    /// Open a Codex, Grok Build, or Antigravity conversation for this project.
    Open {
        #[arg(long)]
        project: String,
        #[arg(long)]
        vendor: String,
        #[arg(long)]
        name: String,
        /// Short task description placed in the conversation title (`<label>｜<job>｜<model>`).
        #[arg(long)]
        job: String,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        effort: Option<String>,
        /// Antigravity only: start as a fork of this conversation (id, or worker name of the
        /// project), so the new worker already knows what was said there. Keeps its model.
        #[arg(long)]
        fork_from: Option<String>,
    },
    /// Register a conversation somebody else already opened.
    Add {
        #[arg(long)]
        project: String,
        #[arg(long, value_enum)]
        vendor: WorkerVendor,
        #[arg(long)]
        name: String,
        #[arg(long)]
        session: String,
    },
    /// Copy a file into a mailbox. Across projects this is a request, not an approval.
    Send {
        #[arg(long)]
        from: String,
        #[arg(long)]
        to: String,
        file: PathBuf,
    },
    /// Archive a worker conversation, drop the courier target, and mark the row closed.
    Close {
        #[arg(long)]
        project: String,
        #[arg(long)]
        name: String,
        /// Close even if a letter has no report naming it or a turn is running.
        #[arg(long)]
        force: bool,
    },
    /// Print WORKERS.tsv rows for one project, or every project that is on.
    List {
        #[arg(long)]
        project: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum WorkerVendor {
    Claude,
    Antigravity,
    Codex,
    Grok,
}

impl WorkerVendor {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Antigravity => "antigravity",
            Self::Codex => "codex",
            Self::Grok => "grok",
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum RegisterAdapterKind {
    CodexWs,
    CodexCli,
    ClaudeCli,
    AgyCli,
    GrokCli,
    GrokAgentHost,
    LocalBridge,
    NdjsonExec,
}

#[derive(Debug, Subcommand)]
pub(crate) enum BridgeSubcommand {
    /// Speak `CLAUDE_CODE_MESSAGING_SOCKET` and verify transcript enqueue / `selfSent` records.
    /// Token is read strictly from `CLAUDE_CODE_MESSAGING_TOKEN` (popped immediately) or `--token-fd`.
    ClaudeSocket(ClaudeArgs),
    /// Invoke Antigravity sidecar `agentapi send-message` and verify transcript delivery (`SYSTEM_MESSAGE` or `--as-user` `USER_INPUT`).
    AgySidecar {
        #[command(flatten)]
        sidecar: SidecarArgs,
        /// Optional request directory watched in-process to open/archive per-project Antigravity
        /// workers and supervise their bridges without a second sidecar.
        #[arg(long)]
        opener_requests: Option<PathBuf>,
    },
    /// Event-driven Antigravity sidecar opener/archiver and per-project `agy-sidecar` bridge supervisor.
    AgyOpener {
        /// Request directory watched event-driven for `<request>.json` files
        /// (defaults to `$HOME/.local/state/project-worker/agy-requests`).
        #[arg(long, env = "PROJECT_AGY_OPENER_REQUESTS")]
        requests: Option<PathBuf>,
        /// Read-only Antigravity projects JSON directory (`~/.gemini/config/projects`).
        #[arg(long, env = "PROJECT_AGY_OPENER_PROJECTS_DIR")]
        projects_dir: Option<PathBuf>,
        /// Optional path to `agent-courier` `config.toml` (defaults to global `--config` / `AGENT_COURIER_CONFIG`).
        #[arg(long)]
        courier_config: Option<PathBuf>,
        /// Optional `agent-courier` executable override (defaults to `std::env::current_exe()`).
        #[arg(long, env = "PROJECT_AGY_OPENER_COURIER_BIN")]
        courier_bin: Option<PathBuf>,
        /// Antigravity `brain` transcript root directory (`~/.gemini/antigravity/brain`).
        #[arg(long, env = "PROJECT_AGY_OPENER_TRANSCRIPT_ROOT")]
        transcript_root: Option<PathBuf>,
        /// Antigravity `conversations` DB directory (`~/.gemini/antigravity/conversations`).
        #[arg(long, env = "PROJECT_AGY_OPENER_CONVERSATIONS_DIR")]
        conversations_dir: Option<PathBuf>,
        /// `agentapi` binary name or path forwarded to `bridge ... agy-sidecar`.
        #[arg(long, default_value = "agentapi", env = "PROJECT_AGY_OPENER_AGENTAPI_BIN")]
        agentapi_bin: String,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum ShimOrBridgeBackend {
    /// Speak `CLAUDE_CODE_MESSAGING_SOCKET` and verify transcript enqueue / `selfSent` records.
    /// Token is read strictly from `CLAUDE_CODE_MESSAGING_TOKEN` (popped immediately) or `--token-fd`.
    ClaudeSocket(ClaudeArgs),
    /// Invoke Antigravity sidecar `agentapi send-message` and verify transcript delivery (`SYSTEM_MESSAGE` or `--as-user` `USER_INPUT`).
    AgySidecar(SidecarArgs),
}

#[derive(Debug, clap::Args)]
pub(crate) struct RegisterArgs {
    /// Unique mailbox identifier (`^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$`).
    #[arg(long)]
    pub(crate) id: String,
    /// Absolute path to the watched inbox directory.
    #[arg(long)]
    pub(crate) inbox: PathBuf,
    /// Target conversation / thread / session identifier.
    #[arg(long)]
    pub(crate) session: String,
    /// Transport adapter type.
    #[arg(long, value_enum)]
    pub(crate) adapter: RegisterAdapterKind,
    /// Loopback WebSocket URL (used by `codex-ws` or `grok-cli` in `agent-serve-ws` mode).
    #[arg(long)]
    pub(crate) ws_url: Option<String>,
    /// Executable binary or external NDJSON shim program.
    #[arg(long)]
    pub(crate) program: Option<String>,
    /// Optional custom bridge socket path for `--adapter local-bridge`.
    #[arg(long)]
    pub(crate) bridge_socket: Option<PathBuf>,
    /// Optional Grok Build agent-host Unix socket path for `--adapter grok-agent-host`.
    #[arg(long)]
    pub(crate) grok_socket: Option<PathBuf>,
    /// Optional extra writable directory root(s) for `--adapter codex-ws`.
    #[arg(long = "writable-root")]
    pub(crate) writable_roots: Vec<PathBuf>,
    /// Extra arguments passed to `ndjson-exec` or CLI adapters.
    #[arg(long = "arg")]
    pub(crate) args: Vec<String>,
    /// Working directory for CLI headless adapters.
    #[arg(long)]
    pub(crate) workdir: Option<PathBuf>,
    /// State directory used if initializing a brand-new config file.
    #[arg(long)]
    pub(crate) state_dir: Option<PathBuf>,
    /// Recipient role stamped on pointer lines. Kept from the existing target when omitted.
    #[arg(long)]
    pub(crate) role: Option<String>,
    /// Controller role stamped on pointer lines. Kept from the existing target when omitted.
    #[arg(long)]
    pub(crate) controller: Option<String>,
}

#[derive(Debug, clap::Args)]
pub(crate) struct ClaudeArgs {
    /// Explicit messaging socket path override (defaults to `CLAUDE_CODE_MESSAGING_SOCKET`).
    #[arg(long)]
    pub(crate) socket_path: Option<String>,
    /// Optional inherited file descriptor carrying the auth token (never visible in `ps`).
    #[arg(long)]
    pub(crate) token_fd: Option<i32>,
    /// Root directory containing session JSONL transcripts for start verification.
    #[arg(long)]
    pub(crate) transcript_dir: Option<PathBuf>,
    /// Milliseconds to poll transcript for `enqueue`/`selfSent` confirmation on `deliver`.
    #[arg(long, default_value_t = DEFAULT_CLAUDE_CONFIRM_WAIT_MS)]
    pub(crate) confirm_wait_ms: u64,
    /// Disable peer PID descendant verification (for isolated testing only).
    #[arg(long)]
    pub(crate) skip_ancestor_check: bool,
}

#[derive(Debug, clap::Args)]
pub(crate) struct SidecarArgs {
    /// Path or name of `agentapi` binary.
    #[arg(long, default_value = "agentapi")]
    pub(crate) agentapi_bin: String,
    /// Root `brain` directory holding `<conv_id>/.system_generated/logs/transcript.jsonl`.
    #[arg(long)]
    pub(crate) transcript_root: Option<PathBuf>,
    /// Milliseconds to wait for transcript receipt (`SYSTEM_MESSAGE` or `--as-user` `USER_INPUT`) on `deliver`.
    #[arg(long, default_value_t = DEFAULT_AGY_CONFIRM_WAIT_MS)]
    pub(crate) confirm_wait_ms: u64,
    /// Timeout in milliseconds for the `agentapi` subprocess.
    #[arg(long, default_value_t = 15_000)]
    pub(crate) exec_timeout_ms: u64,
}
