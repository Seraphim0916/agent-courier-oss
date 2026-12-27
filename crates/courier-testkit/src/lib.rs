//! Shared fixtures of the integration tests: an isolated home, its command line, a stand-in recipient.

pub mod agy;
pub mod codex;
mod core;
pub mod grok;
pub mod http;
mod recipient;

pub use self::core::*;
pub use recipient::*;

use courier_core::{scan_inbox, PermissionPolicy, ScanOutcome};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// How long a test waits for something that has to happen.
pub const LIMIT: Duration = Duration::from_secs(30);

pub const SESSION: &str = "00000000-0000-4000-8000-000000000011";

/// Give socket tests a short, configurable root (104 bytes per socket on macOS).
pub fn short_tempdir() -> TempDir {
    let root = std::env::var_os("COURIER_TEST_TMPDIR").unwrap_or_else(|| "/tmp".into());
    tempfile::Builder::new().prefix("ac").tempdir_in(root).expect("short test directory")
}

pub fn write(path: impl AsRef<Path>, body: impl AsRef<[u8]>, mode: u32) -> PathBuf {
    let path = path.as_ref();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    path.to_owned()
}

pub fn wait_until(limit: Duration, mut ready: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    while !ready() {
        if Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    true
}

/// `wait_until` for tests whose servers run on the same runtime.
pub async fn eventually(limit: Duration, mut ready: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    while !ready() {
        if Instant::now() > deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    true
}

pub async fn socket_answers(path: &Path, limit: Duration) -> bool {
    eventually(limit, || std::os::unix::net::UnixStream::connect(path).is_ok()).await
}

/// Ends the process with SIGTERM when the test is over, passed or not.
pub struct Daemon(pub Child);

impl Daemon {
    /// Starts the command; what it prints goes to `log`.
    pub fn spawn(command: &mut Command, log: &Path) -> Self {
        let log = fs::File::options().create(true).append(true).open(log);
        let log = log.unwrap();
        command.stdout(log.try_clone().unwrap()).stderr(log);
        Self(command.stdin(Stdio::null()).spawn().unwrap())
    }

    pub fn ended(&mut self) -> bool {
        self.0.try_wait().unwrap().is_some()
    }

    pub fn stop(&mut self) -> ExitStatus {
        if let Ok(None) = self.0.try_wait() {
            unsafe { libc::kill(self.0.id() as i32, libc::SIGTERM) };
        }
        if !wait_until(Duration::from_secs(15), || self.ended()) {
            self.0.kill().unwrap();
        }
        self.0.wait().unwrap()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Debug)]
pub struct Run {
    pub code: i32,
    pub out: String,
    pub err: String,
}

impl Run {
    pub fn of(command: &mut Command) -> Self {
        let output = command.output().unwrap();
        Self {
            code: output.status.code().unwrap_or(-1),
            out: String::from_utf8_lossy(&output.stdout).into_owned(),
            err: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }
}

/// An isolated home. `@/` in settings, arguments and scripts stands for its root.
pub struct Lab {
    bin: &'static str,
    tmp: TempDir,
}

impl Lab {
    pub fn new(bin: &'static str) -> Self {
        let tmp = short_tempdir();
        Self { bin, tmp }
    }

    /// A home with one stand-in recipient per target. It logs what it gets to `@/delivered.jsonl`
    /// and answers with the content of `@/deliver.json` or `@/check.json`.
    pub fn with_targets(bin: &'static str, settings: &str, targets: &[&str]) -> Self {
        let lab = Self::new(bin);
        lab.script("recipient", RECIPIENT);
        lab.answer("deliver", r#"{"ok":true,"status":"verified_started","turn_id":"t-1","evidence":"ok"}"#);
        lab.answer("check", r#"{"ok":true,"started":false,"evidence":"idle"}"#);
        let entries: Vec<_> = targets.iter().map(|id| target_toml(id)).collect();
        lab.configure(&format!("{settings}\n{}", entries.concat()));
        lab
    }

    /// Writes `@/config.toml`: quick defaults for whatever `settings` leaves out, then `settings`.
    pub fn configure(&self, settings: &str) {
        let top = settings.split("[[").next().unwrap();
        let quick =
            ["state_dir = \"@/state\"", "poll_interval_ms = 70", "debounce_ms = 20", "min_send_interval_ms = 0"];
        let missing = quick.iter().filter(|line| {
            let key = line.split(" =").next().unwrap();
            !top.lines().any(|given| given.trim_start().starts_with(key))
        });
        let defaults: String = missing.map(|line| format!("{line}\n")).collect();
        let settings = self.fill(&(defaults + settings));
        let draft = write(self.path(".config.toml"), &settings, 0o600);
        fs::rename(draft, self.path("config.toml")).unwrap();
        for line in settings.lines() {
            if let Some(dir) = line.trim().strip_prefix("inbox_dir = \"/") {
                fs::create_dir_all(format!("/{}", dir.trim_end_matches('"'))).unwrap();
            }
        }
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    pub fn fill(&self, text: &str) -> String {
        text.replace("@/", &format!("{}/", self.tmp.path().display()))
    }

    pub fn letter(&self, name: &str, body: &str) -> PathBuf {
        write(self.path(name), body, 0o644)
    }

    pub fn script(&self, name: &str, body: &str) -> PathBuf {
        write(self.path(name), self.fill(body), 0o755)
    }

    pub fn answer(&self, to: &str, json: &str) {
        write(self.path(&format!("{to}.json")), format!("{json}\n"), 0o644);
    }

    /// `agent-courier --config @/config.toml <args>`, with the lab as its home.
    pub fn command(&self, args: &str) -> Command {
        let mut command = Command::new(self.bin);
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.tmp.path())
            .arg("--config")
            .arg(self.path("config.toml"));
        command.args(self.fill(args).split_whitespace());
        command
    }

    pub fn run(&self, args: &str) -> Run {
        Run::of(&mut self.command(args))
    }

    pub fn ok(&self, args: &str) -> String {
        let run = self.run(args);
        assert_eq!(run.code, 0, "{args}: {run:?}");
        run.out
    }

    /// Standard error of a command that has to be refused.
    pub fn fails(&self, args: &str) -> String {
        let run = self.run(args);
        assert_ne!(run.code, 0, "{args}: {run:?}");
        run.err
    }

    /// The command ends with 1 and says why.
    pub fn refuses(&self, args: &str, reason: &str) {
        let run = self.run(args);
        assert!(run.code == 1 && run.err.contains(reason), "{args}: want {reason:?}, got {run:?}");
    }

    pub fn json(&self, args: &str) -> Value {
        serde_json::from_str(&self.ok(args)).unwrap()
    }

    /// Starts `daemon`, which writes to `@/log`, and waits for its control socket.
    pub fn daemon(&self) -> Daemon {
        let daemon = Daemon::spawn(&mut self.command("daemon"), &self.path("log"));
        self.wait_for_file("state/daemon.sock");
        daemon
    }

    pub fn read(&self, name: &str) -> String {
        fs::read_to_string(self.path(name)).unwrap_or_default()
    }

    pub fn wait_for_file(&self, name: &str) {
        let there = wait_until(LIMIT, || self.path(name).exists());
        assert!(there, "{name} does not appear: {}", self.read("log"));
    }

    /// Everything the stand-in recipient got, one line of JSON per delivery.
    pub fn log(&self) -> String {
        self.read("delivered.jsonl")
    }

    /// File names of each delivery.
    pub fn delivered(&self) -> Vec<Vec<String>> {
        self.log().lines().map(|line| names(&parse(line))).collect()
    }

    /// File names that one target got, in order.
    pub fn got(&self, target: &str) -> Vec<String> {
        let log = self.log();
        let mine = log.lines().map(parse).filter(|d| d["mailbox_id"] == target);
        mine.flat_map(|delivery| names(&delivery)).collect()
    }

    pub fn wait_for(&self, name: &str) {
        let arrived = wait_until(LIMIT, || self.log().contains(name));
        assert!(arrived, "{name} was not delivered: {}", self.log());
    }

    /// From now on a delivery to `target` takes that long. `@/begun` has a line for each begin.
    pub fn slow(&self, target: &str, seconds: u32) {
        write(self.path(&format!("slow-{target}")), seconds.to_string(), 0o600);
    }

    /// Replaces text in `@/config.toml`.
    pub fn edit(&self, from: &str, to: &str) {
        let text = fs::read_to_string(self.path("config.toml")).unwrap();
        let (from, to) = (self.fill(from), self.fill(to));
        assert!(text.contains(&from), "{from:?} is not in {text}");
        fs::write(self.path("config.toml"), text.replace(&from, &to)).unwrap();
    }

    pub fn ledger(&self) -> Connection {
        Connection::open(self.path("state/ledger.db")).unwrap()
    }

    /// Writes `@/handoff.json`, the versions that lie in an inbox now.
    pub fn snapshot(&self, inbox: &str) -> PathBuf {
        let policy = PermissionPolicy::RequirePublicOrGroupRead;
        let ScanOutcome::Available { files, .. } = scan_inbox(&self.path(inbox), policy) else {
            panic!("{inbox} must be readable");
        };
        let versions = files.iter().map(|f| json!({"filename": f.name, "sha256": f.sha256}));
        let body = Value::from_iter(versions).to_string();
        write(self.path("handoff.json"), body, 0o600)
    }
}

fn parse(line: &str) -> Value {
    serde_json::from_str(line).unwrap()
}

fn names(delivery: &Value) -> Vec<String> {
    let files = delivery["files"].as_array().unwrap().iter();
    let names = files.map(|file| file["name"].as_str().unwrap().into());
    names.collect()
}

const RECIPIENT: &str = r#"#!/bin/sh
read -r line
case "$line" in
  *'"action":"deliver"'*)
    id=${line#*'"mailbox_id":"'}; id=${id%%'"'*}
    if [ -e "@/slow-$id" ]; then echo "$id" >>"@/begun"; sleep "$(cat "@/slow-$id")"; fi
    answer=$(cat "@/deliver.json")
    printf '%s\n' "$line" >>"@/delivered.jsonl"; echo "$answer" ;;
  *) cat "@/check.json" ;;
esac
"#;

/// A `[[targets]]` entry for the stand-in recipient, with `@/<id>` as its inbox.
pub fn target_toml(id: &str) -> String {
    format!(
        "[[targets]]\nid = \"{id}\"\ninbox_dir = \"@/{id}\"\nsession_id = \"{SESSION}\"\n\
         [targets.adapter]\ntype = \"ndjson_exec\"\nprogram = \"@/recipient\"\n"
    )
}
