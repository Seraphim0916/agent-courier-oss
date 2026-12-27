//! `agent-courier worker open|add|send|close|list` against stand-ins of the apps.

mod grok;

use courier_testkit::codex::{self, Calls};
use courier_testkit::{wait_until, write, Lab, Run, LIMIT};
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::sleep;
use std::time::Duration;

const BIN: &str = env!("CARGO_BIN_EXE_agent-courier");
const NOBODY: &str = "ws://127.0.0.1:9";

struct Shop {
    lab: Lab,
    options: String,
}

impl Shop {
    /// Projects `alpha` (with a label), `gamma`, `a`, `a-b` and the retired `old`; no app answers.
    fn new() -> Self {
        let lab = Lab::new(BIN);
        fs::create_dir(lab.path("proj")).unwrap();
        fs::create_dir(lab.path("agy")).unwrap();
        let rows = ["alpha\tAlpha App\ton", "gamma\t\ton", "a\t\ton", "a-b\t\ton", "old\t\toff"];
        let rows: String = rows.iter().map(|row| format!("{row}\t@/proj\t@/proj\n")).collect();
        let table = format!("project\tlabel\tstate\tfolder_desk\tfolder_node\n{rows}");
        write(lab.path("PROJECTS.tsv"), lab.fill(&table), 0o600);
        let options = format!(
            "--projects @/PROJECTS.tsv --mail-root @/mail --courier-config @/config.toml \
             --host desk --home @/ --agy-requests @/agy --ws-url {NOBODY}"
        );
        Self { lab, options }
    }

    async fn with_codex() -> (Self, Calls) {
        let mut shop = Self::new();
        let (url, calls) = codex_app().await;
        shop.options = shop.options.replace(NOBODY, &url);
        (shop, calls)
    }

    fn command(&self, args: &str) -> Command {
        let mut command = self.lab.command(&format!("worker {} {args}", self.options));
        command.env("PROJECT_WORKER_AGY_WAIT_SECS", "10");
        command
    }

    fn run(&self, args: &str) -> Run {
        Run::of(&mut self.command(args))
    }

    fn ok(&self, args: &str) -> String {
        let run = self.run(args);
        assert_eq!(run.code, 0, "{args}: {run:?}");
        run.out
    }

    fn fails(&self, args: &str, reason: &str) -> String {
        let run = self.run(args);
        assert!(run.code != 0 && run.err.contains(reason), "{args}: {run:?}");
        run.err
    }

    fn add(&self, project: &str, vendor: &str, name: &str, session: &str) -> String {
        self.ok(&format!("add --project {project} --vendor {vendor} --name {name} --session {session}"))
    }

    fn config(&self) -> String {
        self.lab.read("config.toml")
    }

    /// Request files for the Antigravity opener, without the answers.
    fn requests(&self) -> Vec<PathBuf> {
        let files = fs::read_dir(self.lab.path("agy")).unwrap();
        let files = files.map(|file| file.unwrap().path()).filter(|path| {
            let name = path.file_name().unwrap().to_str().unwrap();
            name.ends_with(".json") && !name.starts_with('.') && !name.ends_with(".answer.json")
        });
        files.collect()
    }

    /// Runs the command and answers the request that it leaves for the Antigravity opener.
    fn answered(&self, args: &str, reply: impl Fn(&Value) -> Value) -> Run {
        std::thread::scope(|scope| {
            let run = scope.spawn(|| self.run(args));
            let mut open = None;
            wait_until(LIMIT, || {
                let answered = |path: &PathBuf| path.with_extension("answer.json").exists();
                open = self.requests().into_iter().find(|path| !answered(path));
                open.is_some()
            });
            let path = open.expect("a request");
            let request: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            let draft = write(self.lab.path("answer"), reply(&request).to_string(), 0o600);
            fs::rename(draft, path.with_extension("answer.json")).unwrap();
            run.join().unwrap()
        })
    }
}

/// An app server whose new threads get the numbers from 1 on.
async fn codex_app() -> (String, Calls) {
    let opened = AtomicU64::new(0);
    codex::serve(move |method, params| {
        let turns = json!([{"id":"t-intro", "status":"completed"}]);
        Some(match method {
            "initialize" | "thread/name/set" | "thread/archive" => json!({"ok":true}),
            "thread/start" => {
                let id = thread(opened.fetch_add(1, Ordering::Relaxed) + 1);
                json!({"thread":{"id":id}, "model":"gpt-5.4"})
            }
            "turn/start" => json!({"turn":{"id":"turn-1", "status":"inProgress"}}),
            "thread/read" | "thread/resume" => {
                json!({"thread":{"id":params["threadId"], "status":{"type":"idle"}, "turns":turns}})
            }
            other => panic!("unexpected {other}"),
        })
    })
    .await
}

fn thread(number: u64) -> String {
    format!("00000000-0000-4000-8000-{number:012}")
}

/// Parameters of every call of `method`.
fn sent(calls: &Calls, method: &str) -> Vec<Value> {
    let calls = calls.lock().unwrap();
    let calls = calls.iter().filter(|(name, _)| name == method);
    calls.map(|(_, params)| params.clone()).collect()
}

#[test]
fn add_send_close_and_list_use_a_private_courier() {
    let mut shop = Shop::new();
    shop.options += " --courier @/no-such-courier";
    let old = "add --project old --vendor claude --name w1 --session sess-old";
    shop.fails(old, "step project failed");
    assert!(!shop.lab.path("config.toml").exists());
    let added = shop.add("alpha", "claude", "w1", "sess-w1");
    assert!(added.contains("sess-w1"), "{added}");
    assert!(added.contains("bridge --target alpha.w1 claude-socket"), "{added}");
    assert!(shop.add("alpha", "antigravity", "w2", "sess-w2").contains("agy-sidecar"));

    shop.lab.letter("LETTER-1.md", "do the thing\n");
    let sent = shop.ok("send --from alpha --to alpha.w1 -- @/LETTER-1.md");
    assert!(sent.contains("alpha--LETTER-1.md"), "{sent}");
    let to_gamma = "send --from alpha.w1 --to gamma -- @/LETTER-1.md";
    shop.fails(to_gamma, "step send failed");
    shop.add("gamma", "grok", "controller", "sess-gamma");
    shop.fails("send --from alpha.w1 --to gamma.w1 -- @/LETTER-1.md", "controller only");
    let letter = PathBuf::from(shop.ok(to_gamma).trim());
    let body = "Request from project alpha. Not an approval by the operator.\ndo the thing\n";
    assert_eq!(fs::read_to_string(&letter).unwrap(), body);
    assert_eq!(fs::metadata(&letter).unwrap().permissions().mode() & 0o777, 0o644);

    let close = "close --project alpha --name w1";
    assert!(shop.fails(close, "step unreported failed").contains("LETTER-1.md"));
    let report = "mail/project-alpha/mailbox-controller/note.md";
    shop.lab.letter(report, "done alpha--LETTER-1.md\n");
    assert!(shop.ok(close).contains("closed"));
    assert!(!shop.config().contains("alpha.w1") && shop.config().contains("alpha.w2"));
    let backups = |folder: PathBuf| {
        let files = fs::read_dir(folder).unwrap().map(|file| file.unwrap());
        files.filter(|file| file.file_name().to_string_lossy().contains("bak")).count()
    };
    assert_eq!(backups(shop.lab.path("")), 0, "none beside the live configuration");
    let days = fs::read_dir(shop.lab.path(".local/state/agent-courier/backups")).unwrap();
    assert!(days.map(|day| backups(day.unwrap().path())).sum::<usize>() > 0);
    assert!(letter.exists(), "files stay");

    let list = shop.ok("list --project alpha");
    let header = "project\tname\tvendor\tmodel\teffort\thost\tsession_id\topened\tstate";
    assert!(list.starts_with(header), "{list}");
    for part in ["w1\tclaude", "closed", "w2\tantigravity"] {
        assert!(list.contains(part), "{list}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_codex_worker_opens_and_closes() {
    let (shop, calls) = Shop::with_codex().await;
    let open = "open --project alpha --vendor codex --name w1 --job check --model gpt-5.4";
    let opened = shop.ok(&format!("{open} --effort medium"));
    assert_eq!(opened.trim(), thread(1));
    let folder = shop.lab.path("proj").display().to_string();
    assert_eq!(sent(&calls, "thread/start")[0]["cwd"], folder);
    assert_eq!(sent(&calls, "thread/name/set").len(), 1);
    assert_eq!(sent(&calls, "turn/start")[0]["effort"], "medium");
    let table = shop.lab.read("mail/project-alpha/WORKERS.tsv");
    for part in ["w1\tcodex\tgpt-5.4\tmedium", &format!("\t{}\t", thread(1)), "\topen"] {
        assert!(table.contains(part), "{table}");
    }
    assert!(shop.config().contains("id = \"alpha.w1\""));
    let closed = shop.ok("close --project alpha --name w1");
    assert_eq!(closed.trim(), format!("closed {}", thread(1)));
    assert!(!sent(&calls, "thread/read").is_empty());
    assert_eq!(sent(&calls, "thread/archive").len(), 1);
    assert!(!shop.config().contains("alpha.w1"));
}

/// Without options the mail lies in the home, here behind a link, and apart from the state folder.
#[tokio::test(flavor = "multi_thread")]
async fn the_default_folders_lie_in_the_home() {
    let (url, _) = codex_app().await;
    let lab = Lab::new(BIN);
    let table = "project\tstate\tfolder_desk\nalpha\ton\t@/dev/alpha\n";
    write(lab.path(".config/agent-courier/PROJECTS.tsv"), lab.fill(table), 0o600);
    let config = lab.path(".config/agent-courier/config.toml");
    write(&config, lab.fill("state_dir = \"@/.local/state/agent-courier\"\n"), 0o600);
    for folder in ["dev/alpha", ".local/state/agent-courier", "records", ".local/share/agent-courier"] {
        fs::create_dir_all(lab.path(folder)).unwrap();
    }
    let mail = ".local/share/agent-courier/mail";
    std::os::unix::fs::symlink(lab.path("records"), lab.path(mail)).unwrap();
    let run = |args: &str| {
        let mut command = Command::new(BIN);
        command.env_clear().env("HOME", lab.path("")).args(args.split_whitespace());
        let run = Run::of(&mut command);
        assert_eq!(run.code, 0, "{run:?}");
        run.out
    };
    let open = "open --project alpha --vendor codex --name w1 --job check";
    let opened = run(&format!("worker --host desk --ws-url {url} {open}"));
    assert_eq!(opened.trim(), thread(1));
    let text = fs::read_to_string(config).unwrap();
    assert!(text.contains(&format!("{mail}/project-alpha/mailbox-w1")), "{text}");
    assert!(lab.path("records/project-alpha/mailbox-w1").is_dir());
    run("check-config");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_codex_worker_may_write_into_the_mail_of_its_project_and_nothing_wider() {
    let (shop, calls) = Shop::with_codex().await;
    shop.ok("open --project alpha --vendor codex --name w1 --job check");
    shop.lab.letter("TASK-SANDBOX.md", "write the report into mailbox-controller\n");
    shop.ok("send --from alpha --to alpha.w1 @/TASK-SANDBOX.md");
    shop.lab.ok("daemon --once");
    let mail = shop.lab.path("mail/project-alpha").canonicalize().unwrap();
    let thread_roots = "/config/sandbox_workspace_write/writable_roots";
    for (method, count, roots) in [
        ("thread/start", 1, thread_roots),
        ("thread/resume", 1, thread_roots),
        ("turn/start", 2, "/sandboxPolicy/writableRoots"),
    ] {
        let sent = sent(&calls, method);
        assert_eq!(sent.len(), count, "{method}");
        for params in sent {
            let roots = params.pointer(roots).and_then(Value::as_array).expect(method);
            assert!(!roots.is_empty(), "{method}");
            for root in roots {
                assert_eq!(PathBuf::from(root.as_str().unwrap()).canonicalize().unwrap(), mail);
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_title_has_label_job_and_reported_model() {
    let (mut shop, calls) = Shop::with_codex().await;
    shop.lab.configure(
        "[worker]\ntitle_suffix = \"（node）\"\n[worker.models]\n\
         \"gpt-5.4\" = \"GPT 5.4\"\n\"gemini-3.5-pro\" = \"Carbon\"\n",
    );
    let open = "open --project alpha --vendor codex --name w1";
    shop.fails(open, "--job");
    for job in ["bad｜job", "bad\njob"] {
        let run = Run::of(shop.command(open).args(["--job", job]));
        assert!(run.code != 0 && run.err.contains("job"), "{run:?}");
    }
    assert!(sent(&calls, "thread/start").is_empty());
    assert_eq!(shop.ok(&format!("{open} --job audit-hooks")).trim(), thread(1));
    assert!(sent(&calls, "thread/start")[0].get("model").is_none(), "none was asked for");
    let title = "Alpha App｜audit-hooks｜GPT 5.4（node）";
    assert_eq!(sent(&calls, "thread/name/set")[0]["name"], title);
    let table = shop.lab.read("mail/project-alpha/WORKERS.tsv");
    assert!(table.lines().next().unwrap().ends_with("\ttitle"), "{table}");
    assert!(table.contains("\tgpt-5.4\t") && table.contains(&format!("\t{title}")), "{table}");

    // A project without a label goes by its name; both requests to Antigravity carry the title.
    let title = "gamma｜write-tests｜Carbon（node）";
    let id = "33333333-4444-5555-6666-777777777777";
    let open = "open --project gamma --vendor antigravity --name w2 --job write-tests";
    let opened = shop.answered(&format!("{open} --model gemini-3.5-pro"), |request| {
        assert_eq!(request["title"], title);
        assert_ne!(request["action"], "archive");
        json!({
            "ok":true, "project":"gamma", "name":"w2", "model":"gemini-3.5-pro", "title":title,
            "conversation_id":id
        })
    });
    assert_eq!(opened.code, 0, "{opened:?}");
    let closed = shop.answered("close --project gamma --name w2", |request| {
        assert_eq!((&request["title"], &request["action"]), (&json!(title), &json!("archive")));
        json!({
            "ok":true, "project":"gamma", "name":"w2", "action":"archive", "archived":true,
            "conversation_id":id
        })
    });
    assert!(closed.code == 0 && closed.out.starts_with(&format!("closed {id}")), "{closed:?}");
    let doubt = "does not know whether a turn is running";
    assert!(closed.out.to_lowercase().contains(doubt), "{closed:?}");

    // A model that the app does not name is not guessed; `add` does not talk to the app at all.
    let (url, _) = codex::serve(|method, _| {
        Some(match method {
            "initialize" => json!({"ok":true}),
            "thread/start" => json!({"thread":{"id":"th-unreported"}}),
            other => panic!("unexpected {other}"),
        })
    })
    .await;
    let app = shop.options.split_whitespace().last().unwrap().to_owned();
    shop.options = shop.options.replace(&app, &url);
    shop.fails("open --project alpha --vendor codex --name w0 --job audit-hooks", "model");
    shop.options = shop.options.replace(&url, NOBODY);
    shop.add("alpha", "codex", "existing", "th-existing-1");
}

/// One end of a daemon that takes its time: `answers` are the delay and the line for each call.
fn slow_daemon(shop: &Shop, answers: &'static [(&str, u64, &str)]) -> std::thread::JoinHandle<()> {
    fs::create_dir(shop.lab.path("state")).unwrap();
    let listener = UnixListener::bind(shop.lab.path("state/daemon.sock")).unwrap();
    std::thread::spawn(move || {
        for (command, delay, answer) in answers {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            assert!(line.contains(&format!("\"{command}\"")), "{line}");
            sleep(Duration::from_millis(*delay));
            stream.write_all(answer.as_bytes()).unwrap();
        }
    })
}

#[test]
fn a_daemon_in_the_middle_of_a_round_is_waited_for() {
    let shop = Shop::new();
    const ADOPTED: &str = "{\"type\":\"adopted\",\"target\":\"alpha.w1\",\"versions\":0}\n";
    const RELOADED: &str = "{\"type\":\"reloaded\",\"targets\":0}\n";
    let daemon = slow_daemon(&shop, &[("adopt", 5_300, ADOPTED), ("reload", 5_200, RELOADED)]);
    shop.add("alpha", "claude", "w1", "sess-held-1");
    let closed = shop.ok("close --project alpha --name w1");
    assert!(closed.contains("closed sess-held-1"), "{closed}");
    daemon.join().unwrap();
}

/// A daemon that took the call is there, whatever it answers: no baseline without it.
#[test]
fn a_daemon_that_does_not_answer_is_not_taken_for_none() {
    let shop = Shop::new();
    let daemon = slow_daemon(&shop, &[("adopt", 0, ""), ("adopt", 700, ""), ("adopt", 700, "")]);
    let add = "add --project alpha --vendor claude --name w1 --session sess-1";
    let hasty = |mut command: Command| {
        let run = Run::of(command.env("AGENT_COURIER_HELD_CONTROL_TIMEOUT_MS", "250"));
        assert!(run.code != 0 && run.err.contains("timed out"), "{run:?}");
        run.err
    };
    let live = shop.lab.command("baseline --target alpha.w1 --live");
    for error in [shop.fails(add, "step baseline failed"), hasty(shop.command(add)), hasty(live)] {
        let error = error.to_lowercase();
        assert!(!error.contains("no daemon") && !error.contains("no running"), "{error}");
    }
    assert!(!shop.lab.path("state/ledger.db").exists());
    daemon.join().unwrap();
}

#[test]
fn a_refused_request_is_made_again_and_an_open_one_is_not() {
    let shop = Shop::new();
    let open = "open --project alpha --vendor antigravity --name w1 --job retry";
    let error = "project folder not opened yet";
    let refused = shop.answered(open, |_| json!({"ok":false, "error":error}));
    assert!(refused.code != 0 && refused.err.contains(error), "{refused:?}");
    let alone = Run::of(shop.command(open).env("PROJECT_WORKER_AGY_WAIT_SECS", "1"));
    assert_ne!(alone.code, 0);
    assert_eq!(shop.requests().len(), 2);
    let id = "11111111-2222-3333-4444-555555555555";
    let opened = shop.answered(open, |_| {
        sleep(Duration::from_millis(500));
        assert_eq!(shop.requests().len(), 2);
        json!({
            "ok":true, "project":"alpha", "name":"w1", "model":"gemini-3.5-flash",
            "title":"alpha｜retry｜gemini-3.5-flash", "conversation_id":id
        })
    });
    assert!(opened.code == 0 && opened.out.contains(id), "{opened:?}");
    assert_eq!(shop.requests().len(), 2);
}

/// Neither `a-b` + `c` and `a` + `b-c` nor a name used before take over an answer.
#[test]
fn an_answer_belongs_to_its_request_and_its_conversation() {
    let mut shop = Shop::new();
    let first = shop.options.clone();
    let second = first.replace("@/mail", "@/mail-2").replace("@/config", "@/second/config");
    for (options, project, name, id) in [
        (&first, "a-b", "c", "11111111-1111-4111-8111-000000000001"),
        (&first, "a", "b-c", "22222222-2222-4222-8222-000000000002"),
        (&second, "a-b", "c", "33333333-3333-4333-8333-000000000003"),
    ] {
        shop.options.clone_from(options);
        let open = "open --vendor antigravity --job check";
        let args = format!("{open} --project {project} --name {name}");
        let opened = shop.answered(&args, |request| {
            assert!(request["request_id"].is_string(), "{request}");
            json!({
                "ok":true, "request_id":request["request_id"], "project":project, "name":name,
                "model":"gemini-3.5-pro", "conversation_id":id
            })
        });
        assert!(opened.code == 0 && opened.out.contains(id), "{opened:?}");
    }
    shop.options = first;
    let closed = shop.answered("close --project a-b --name c", |request| {
        assert!(request["request_id"].is_string(), "{request}");
        json!({"ok":true, "action":"archive", "archived":true})
    });
    assert!(closed.code != 0 && closed.err.contains("conversation_id"), "{closed:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_conversation_that_was_only_added_is_never_archived() {
    let (shop, calls) = Shop::with_codex().await;
    let agy = "44444444-5555-6666-7777-888888888888";
    for (vendor, name, session, close) in [
        ("codex", "w-added", "th-added", ""),
        ("codex", "controller", "th-ctrl", "--force"),
        ("antigravity", "w-agy", agy, ""),
    ] {
        shop.add("alpha", vendor, name, session);
        let closed = shop.ok(&format!("close --project alpha --name {name} {close}"));
        assert!(closed.contains("closed "), "{closed}");
        assert!(!shop.config().contains(&format!("alpha.{name}")));
    }
    assert!(sent(&calls, "thread/archive").is_empty());
    assert!(shop.requests().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn workers_that_open_and_close_at_once_keep_every_target() {
    let (shop, _) = Shop::with_codex().await;
    let (projects, names) = (["alpha", "gamma"], ["w1", "w2"]);
    for project in projects {
        shop.add(project, "claude", "seed", &format!("sess-{project}"));
    }
    std::thread::scope(|scope| {
        for project in projects {
            let shop = &shop;
            scope.spawn(move || shop.ok(&format!("close --project {project} --name seed")));
            for name in names {
                let args = format!("open --project {project} --vendor codex --name {name} --job many");
                scope.spawn(move || shop.ok(&args));
            }
        }
    });
    shop.lab.ok("check-config");
    let config = shop.config();
    assert!(!config.contains(".seed\""), "{config}");
    for id in ["alpha.w1", "alpha.w2", "gamma.w1", "gamma.w2"] {
        assert!(config.contains(&format!("id = \"{id}\"")), "{id}: {config}");
    }
}

#[test]
fn a_claude_worker_goes_by_its_session_and_gets_the_line_of_its_bridge() {
    let shop = Shop::new();
    let add = format!("--courier {BIN} add --project alpha --vendor claude --name controller");
    let desktop = "local_abcdefab-0123-4def-8abc-000000000005";
    shop.fails(&format!("{add} --session {desktop}"), "$CLAUDE_CODE_SESSION_ID");
    assert!(!shop.lab.path("config.toml").exists());
    let added = shop.ok(&format!("{add} --session 00000000-0000-4000-8000-000000000999"));
    let lines: Vec<_> = added.lines().collect();
    assert_eq!(lines.len(), 2, "{added}");
    let transcripts = shop.lab.path(".claude/projects").display().to_string();
    let transcripts = courier_worker::model::shell_quote(&transcripts);
    let bridge = "bridge --target alpha.controller claude-socket --transcript-dir";
    assert!(lines[1].ends_with(&format!("{bridge} {transcripts}")), "{added}");
}
