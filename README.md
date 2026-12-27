# Agent Courier

Agent Courier watches directories of task files and tells a local coding agent
which files need attention. A file stays in its mailbox. A SQLite ledger records
the versions selected for each delivery, so a rescan can distinguish a new
request from one already dispatched.

## Try it without sending a message

Use Rust 1.89 or newer. From the workspace root, with locked dependencies
already available locally, run

```sh
cargo test --workspace --offline
cargo clippy --workspace --all-targets --offline -- -D warnings
cargo run --offline -- --help
```

Start with [the annotated example](contrib/config/config.example.toml). Make a
private copy named `config.toml`, restrict it to the owner with `chmod 600` and
keep just the targets you intend to use. Replace the sample paths and synthetic
session identifiers. Choose a separate state directory outside every watched
directory. The reserved example UUID in the source is synthetic too. Review
your own exclusions before connecting an adapter.

```sh
cargo run --offline -- --config ./config.toml check-config --json
```

The check validates static settings. It does not start a daemon. A valid
configuration does not establish that a particular desktop or CLI can receive
messages. Use a disposable mailbox and test agent before enabling delivery.

## Delivery model

* The scanner debounces writes and freezes eligible file versions into a batch.
* The dispatcher records a reservation before invoking the configured adapter.
  Transport acceptance and confirmed delivery are separate events.
* An uncertain outcome can halt the target. Inspect the target and ledger before
  resuming it. Blind retries can duplicate work.
* `daemon --once` performs a real sweep and can send notifications.
  `fast-forward-seen --dry-run` previews suppression without updating the ledger.

The CLI is in `src/`. [courier-core](crates/courier-core) owns configuration,
the engine and delivery adapters. [courier-worker](crates/courier-worker)
manages project mailboxes, worker lifecycle and configuration backups under
`~/.local/state/agent-courier/backups`. [courier-testkit](crates/courier-testkit)
and [integration tests](tests) exercise the system with temporary state and
local test doubles. Desktop integrations depend on their respective applications.

## License

[MIT](LICENSE).
