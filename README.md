<div align="center">

# agent-courier

<img src="docs/hero.png" alt="agent-courier watches mailbox directories, pins file versions in a SQLite ledger and wakes local coding agents through eight register adapters" width="820"/>

[![license](https://img.shields.io/badge/license-MIT-blue)](LICENSE)
[![rust](https://img.shields.io/badge/rust-1.89%2B-4c9aff)](Cargo.toml)
[![version](https://img.shields.io/badge/version-0.1.0-4c9aff)](Cargo.toml)

**English** · [繁體中文](README.zh-TW.md) · [简体中文](README.zh-CN.md) · [日本語](README.ja.md) · [한국어](README.ko.md)

</div>

## What is Agent Courier?

Agent Courier watches directories of task files and tells a local coding agent which files need attention. A file stays in its mailbox. A SQLite ledger records the versions selected for each delivery, so a rescan can distinguish a new request from one already dispatched.

It is a filesystem inbox courier and a non-intrusive wake daemon: it never moves your files, and it does not retry blindly when a delivery is uncertain.

## Try it without sending a message

Use Rust 1.89 or newer. From the workspace root, with locked dependencies already available locally, run

```sh
cargo test --workspace --offline
cargo clippy --workspace --all-targets --offline -- -D warnings
cargo run --offline -- --help
```

Then set up a configuration:

1. Start with [the annotated example](contrib/config/config.example.toml).
2. Make a private copy named `config.toml`, restrict it to the owner with `chmod 600` and keep just the targets you intend to use.
3. Replace the sample paths and synthetic session identifiers. The reserved example UUID in the source is synthetic too.
4. Choose a separate state directory outside every watched directory.
5. Review your own exclusions before connecting an adapter.

```sh
cargo run --offline -- --config ./config.toml check-config --json
```

The check validates static settings. It does not start a daemon. A valid configuration does not establish that a particular desktop or CLI can receive messages. Use a disposable mailbox and test agent before enabling delivery.

## Delivery model

- The scanner debounces writes and freezes eligible file versions into a batch.
- The dispatcher records a reservation before invoking the configured adapter. Transport acceptance and confirmed delivery are separate events.
- An uncertain outcome can halt the target. Inspect the target and ledger before resuming it. Blind retries can duplicate work.
- `daemon --once` performs a real sweep and can send notifications. `fast-forward-seen --dry-run` previews suppression without updating the ledger.

## Commands

Every command accepts the global `--config <PATH>` option (or the `AGENT_COURIER_CONFIG` environment variable). Run `agent-courier <command> --help` for the full text.

| Command | What it does |
| --- | --- |
| `daemon [--once]` | Run the single resident inbox watcher and delivery daemon. `--once` runs one scan-and-dispatch sweep and exits. |
| `check-config [--json]` | Validate configuration syntax and static security invariants without starting the daemon. |
| `doctor [--json]` | Diagnose configuration, the SQLite WAL ledger, watched inboxes and adapter executables. |
| `status [--json]` | Inspect health, circuit-breaker state, rolling rate usage and security skip counters. |
| `register --id <ID> --inbox <DIR> --session <ID> --adapter <KIND>` | Register or update a mailbox target in the configuration file, and live-reload the daemon if it is running. |
| `baseline --target <ID> [--snapshot <FILE> \| --live]` | Pin currently eligible inbox versions in SQLite without sending any notification. A non-empty inbox needs `--snapshot`, a verified JSON array of filename and SHA-256 pairs. `--live` asks the running daemon to adopt a new empty mailbox. |
| `fast-forward-seen [--mailbox <ID>] [--dry-run]` | Mark all currently present inbox files as seen without notifying. Defaults to all targets. |
| `unhalt <TARGET> [--dry-run] [--json]` | Reset a halted circuit breaker for a target. Creates an automatic state backup. |
| `prune-retired --target <ID> [--dry-run \| --apply]` | Preview removal of health and alerts for a retired mailbox with zero batch history. `--apply` backs up SQLite and removes eligible rows while the daemon is offline. |
| `bridge [--target <ID>] <claude-socket \| agy-sidecar \| agy-opener>` | Run a per-session resident bridge that binds `<state_dir>/bridges/<target>.sock` (mode `0600`), or supervise per-project Antigravity workers with `agy-opener`. |
| `shim <claude-socket \| agy-sidecar>` | Built-in single-shot NDJSON shims for external execution. Token flags are intentionally absent so nothing leaks through `ps`. |
| `grok-send --thread <UUID> --title <TITLE>` | Send one message to a Grok Build seat through the Beta Agents Window. Text comes from `--text-file` or stdin, never from argv. Prints one JSON line. |
| `worker <open \| add \| send \| close \| list>` | Open, register, message, close and list per-project workers. |

### `register` options

`--adapter` takes one of `codex-ws`, `codex-cli`, `claude-cli`, `agy-cli`, `grok-cli`, `grok-agent-host`, `local-bridge` or `ndjson-exec`.

| Option | Use |
| --- | --- |
| `--ws-url <URL>` | Loopback WebSocket URL, for `codex-ws` or for `grok-cli` in `agent-serve-ws` mode |
| `--program <PROGRAM>` | Executable binary or external NDJSON shim program |
| `--bridge-socket <PATH>` | Custom bridge socket path for `local-bridge` |
| `--grok-socket <PATH>` | Grok Build agent-host Unix socket path for `grok-agent-host` |
| `--writable-root <DIR>` | Extra writable directory root for `codex-ws`; repeatable |
| `--arg <ARG>` | Extra argument passed to `ndjson-exec` or CLI adapters; repeatable |
| `--workdir <DIR>` | Working directory for headless CLI adapters |
| `--state-dir <DIR>` | State directory used when initializing a brand-new config file |
| `--role <ROLE>`, `--controller <ROLE>` | Recipient and controller roles stamped on pointer lines. Kept from the existing target when omitted. |

The mailbox ID must match `^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$`, and `--inbox` must be an absolute path.

### `grok-send` exit codes

| Code | Meaning |
| --- | --- |
| 0 | Sent, or the dry run passed |
| 1 | Error: bad input, unreadable text file or `HOME` unset |
| 2 | Usage error |
| 3 | Busy |
| 4 | Foreign draft in the composer |
| 5 | Chat not loaded: no window, app not running or the heading never matched |
| 6 | Proven not sent |
| 7 | Delivery uncertain |
| 8 | Already present: the transcript already shows this exact text and nothing was sent. Use `--allow-duplicate` to send it again. |

Every run, `--dry-run` included, opens the deep link and creates `$HOME/.local/state/agent-courier/locks/grok-agents-window.lock`. Thread titles must be unique among open threads, because the `Chat: <title>` heading is the only on-screen confirmation.

### `worker` subcommands

| Subcommand | What it does |
| --- | --- |
| `open --project <P> --vendor <V> --name <N> --job <TEXT> [--model <M>] [--effort <E>] [--fork-from <ID>]` | Open a Codex, Grok Build or Antigravity conversation for this project. `--fork-from` is Antigravity only. |
| `add --project <P> --vendor <claude\|antigravity\|codex\|grok> --name <N> --session <ID>` | Register a conversation somebody else already opened. |
| `send --from <A> --to <B> <FILE>` | Copy a file into a mailbox. Across projects this is a request, not an approval. |
| `close --project <P> --name <N> [--force]` | Archive a worker conversation, drop the courier target and mark the row closed. |
| `list [--project <P>]` | Print `WORKERS.tsv` rows for one project, or for every project that is on. |

`worker` reads its locations from global options, each with a `PROJECT_WORKER_*` environment variable: `--projects`, `--mail-root`, `--ws-url`, `--courier-config`, `--courier`, `--host`, `--home`, `--grok-socket`, `--grok-sidebar`, `--grok-db` and `--agy-requests`.

## Configuration

The example file documents every setting. These are the ones you will touch first:

| Setting | Example | Meaning |
| --- | --- | --- |
| `state_dir` | | Local state: the SQLite WAL ledger, daemon lock, sockets, bridges and alerts. Must not overlap any watched `inbox_dir`. |
| `poll_interval_ms` | `60000` | Fallback full directory scan interval |
| `debounce_ms` | `800` | Window that coalesces rapid multi-file drops into one frozen batch |
| `revision_hold_secs` | `600` | Minimum cooldown before re-notifying a revised file version |
| `rate_limit_window_secs`, `rate_limit_max_sends`, `min_send_interval_ms` | `3600`, `20`, `3000` | Rolling rate limiter per target and minimum spacing between sends |
| `confirm_grace_secs` | `600` | Grace window for start confirmation while a busy conversation finishes a long turn |
| `circuit_breaker_threshold` | `3` | Consecutive uncertain deliveries before the per-target circuit breaker trips |
| `permission_policy` | `require_public_or_group_read` | The fail-safe default skips owner-only files and hardlinks. `allow_owner_read` is an explicit opt-in. |
| `[[targets]]` | | One mailbox: `id`, `inbox_dir`, `session_id`, optional `role` and `controller`, and a `[targets.adapter]` table |

The configuration file accepts nine adapter types: `codex_ws`, `codex_cli`, `claude_cli`, `agy_cli`, `grok_cli`, `grok_agent_host`, `grok_desktop`, `local_bridge` and `ndjson_exec`. Treat the file as execution-equivalent privilege; `agent-courier` writes it with mode `0600`.

With `[alerts] dir` set, operator notices are written there as Markdown files, so a courier-watched controller inbox is woken by them. Without it, notices stay private under `<state_dir>/alerts/`.

## Workspace layout

| Path | Role |
| --- | --- |
| `src/` | The `agent-courier` CLI |
| [`crates/courier-core`](crates/courier-core) | Configuration, the engine and delivery adapters |
| [`crates/courier-worker`](crates/courier-worker) | Project mailboxes, worker lifecycle and configuration backups under `~/.local/state/agent-courier/backups` |
| [`crates/courier-testkit`](crates/courier-testkit) | Test helpers with temporary state and local test doubles |
| [`tests`](tests) | Integration tests |

Desktop integrations depend on their respective applications.

## License

[MIT](LICENSE).
