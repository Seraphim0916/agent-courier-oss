//! The command line against isolated homes.

mod bridge;
mod cutover;
mod live;
mod prune;

use courier_testkit::{target_toml, wait_until, write, Daemon, Lab, LIMIT};
use serde_json::{json, Value};
use std::fs;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::process::{Command, Stdio};
use std::time::Duration;

const BIN: &str = env!("CARGO_BIN_EXE_agent-courier");

#[test]
fn register_check_doctor_daemon_and_unhalt() {
    let lab = Lab::with_targets(BIN, "", &[]);
    fs::remove_file(lab.path("config.toml")).unwrap();
    fs::create_dir(lab.path("ops")).unwrap();
    lab.ok("register --id ops --inbox @/ops --session live-01 --adapter ndjson-exec \
         --program @/recipient --state-dir @/state");
    lab.edit("poll_interval_ms = 60000", "poll_interval_ms = 80");
    lab.edit("debounce_ms = 800", "debounce_ms = 40");
    lab.edit("min_send_interval_ms = 3000", "min_send_interval_ms = 0");
    lab.ok("baseline --target ops");
    lab.ok("check-config --json");
    assert_eq!(lab.json("doctor --json")["overall_ok"], true);
    let mut daemon = lab.daemon();

    write(lab.path("ops/PRIVATE-TOKEN.txt"), "DO_NOT_LEAK", 0o600);
    lab.letter("ops/.PENDING.md.icloud", "cloud");
    std::thread::sleep(Duration::from_millis(220));
    assert_eq!(lab.log(), "", "private files and placeholders must never wake the recipient");
    lab.letter("ops/TASK-1.md", "body_never_sent");
    lab.letter("ops/TASK-2.md", "body_never_sent");
    lab.wait_for("TASK-1.md");
    lab.wait_for("TASK-2.md");
    assert!(!lab.log().contains("body_never_sent"));

    let status = || lab.json("status --json");
    let sure = fs::read_to_string(lab.path("deliver.json")).unwrap();
    lab.answer("deliver", r#"{"ok":false,"status":"delivery_uncertain","evidence":"simulated"}"#);
    lab.letter("ops/UNCERTAIN-1.md", "ambiguous letter");
    lab.wait_for("UNCERTAIN-1.md");
    assert!(wait_until(LIMIT, || status()["targets"][0]["halted"] == true));
    assert_eq!(status()["daemon_running"], true);
    assert_eq!(status()["targets"][0]["skipped_private_total"], 1);

    lab.answer("deliver", &sure);
    lab.letter("ops/AFTER-HALT.md", "resume work");
    std::thread::sleep(Duration::from_millis(180));
    lab.ok("unhalt ops --json");
    lab.wait_for("AFTER-HALT.md");
    assert_eq!(status()["targets"][0]["halted"], false);
    assert!(daemon.stop().success());
}

#[test]
fn grok_does_not_inherit_the_keys_and_marks_of_the_caller() {
    let lab = Lab::with_targets(BIN, "", &[]);
    lab.script("grok", "#!/bin/sh\nenv >\"@/env\"\necho '{\"status\":\"ok\"}'\n");
    fs::create_dir(lab.path("in")).unwrap();
    lab.ok("register --id grok --inbox @/in --session 00000000-0000-4000-8000-000000000088 \
         --adapter grok-cli --program @/grok");
    lab.ok("baseline --target grok");
    lab.letter("in/TASK.md", "verify the environment");
    let keys = ["CLAUDE_PLUGIN_ROOT", "CLAUDECODE", "ANTHROPIC_API_KEY", "XAI_API_KEY"];
    let mut once = lab.command("daemon --once");
    assert!(once.envs(keys.map(|key| (key, "contaminated"))).status().unwrap().success());
    let env = fs::read_to_string(lab.path("env")).unwrap();
    assert!(env.contains("AGENT_COURIER_DISPATCH=1"));
    for key in keys {
        assert!(!env.contains(&format!("{key}=")), "{key}");
    }
}

#[test]
fn claude_bridge_serves_the_central_daemon_and_takes_no_token_argument() {
    let bad = Command::new(BIN).args(["shim", "claude-socket", "--token", "leaked"]).output();
    assert!(!bad.unwrap().status.success(), "a token argument would show up in ps");

    let lab = Lab::with_targets(BIN, "", &[]);
    let transcript = write(lab.path("projects/desk/live-01.jsonl"), "", 0o600);
    fs::create_dir(lab.path("in")).unwrap();
    lab.ok("register --id desk --inbox @/in --session live-01 --adapter local-bridge");
    lab.ok("baseline --target desk");
    // The app reads both frames and confirms with an enqueue line in the transcript.
    let app = UnixListener::bind(lab.path("app.sock")).unwrap();
    let app = std::thread::spawn(move || {
        let mut frames = String::new();
        app.accept().unwrap().0.read_to_string(&mut frames).unwrap();
        let user: Value = serde_json::from_str(frames.lines().nth(1).unwrap()).unwrap();
        let content = &user["message"]["content"];
        let witness = json!({"type":"queue-operation", "operation":"enqueue", "content":content});
        fs::write(transcript, format!("{witness}\n")).unwrap();
        frames
    });
    let mut bridge = lab.command(
        "bridge --target desk claude-socket --transcript-dir @/projects --confirm-wait-ms 800 \
         --skip-ancestor-check",
    );
    bridge.env("CLAUDE_CODE_MESSAGING_SOCKET", lab.path("app.sock"));
    bridge.env("CLAUDE_CODE_MESSAGING_TOKEN", "ephemeral-token").stdout(Stdio::null());
    let _bridge = Daemon(bridge.spawn().unwrap());
    let socket = lab.path("state/bridges/desk.sock");
    assert!(wait_until(LIMIT, || socket.exists()), "the bridge must come online");

    lab.letter("in/TASK.md", "body_never_sent");
    let mut once = lab.command("daemon --once");
    once.env_remove("CLAUDE_CODE_MESSAGING_SOCKET").env_remove("CLAUDE_CODE_MESSAGING_TOKEN");
    assert!(once.status().unwrap().success());
    let frames = app.join().unwrap();
    assert!(frames.contains("ephemeral-token") && frames.contains("TASK.md"));
    assert!(!frames.contains("body_never_sent"));
    let status = &lab.json("status --json")["targets"][0];
    assert_eq!(status["pending_confirm_batches"], 0);
    assert_eq!(status["consecutive_uncertain"], 0);
}

#[test]
fn register_keeps_role_and_controller_and_wants_both_or_none() {
    let lab = Lab::with_targets(BIN, "", &[]);
    let roles = "role = \"agent-a-w1\"\ncontroller = \"agent-a\"\n[targets.adapter]";
    lab.configure(&target_toml("review").replace("[targets.adapter]", roles));
    for (extra, role, controller) in
        [("", "agent-a-w1", "agent-a"), ("--role agent-a-w2 --controller lead", "agent-a-w2", "lead")]
    {
        lab.ok(&format!(
            "register --id review --inbox @/review --session updated --adapter ndjson-exec \
             --program /usr/bin/true {extra}"
        ));
        let config = fs::read_to_string(lab.path("config.toml")).unwrap();
        let target = &config.parse::<toml::Table>().unwrap()["targets"][0];
        assert_eq!(target["session_id"].as_str(), Some("updated"));
        assert_eq!(target["role"].as_str(), Some(role));
        assert_eq!(target["controller"].as_str(), Some(controller));
    }
    lab.edit("controller = \"lead\"\n", "");
    lab.fails("check-config");
}

/// One letter, two runs, one delivery; a state folder with old records and an unlocked lock file.
#[test]
fn a_letter_goes_out_once_and_everything_stays_in_the_state_folder() {
    let lab = Lab::with_targets(BIN, "", &["a"]);
    let old = write(lab.path("state/old-record.txt"), "do not move this record", 0o600);
    let lock = write(lab.path("state/daemon.lock"), "unlocked", 0o600);
    fs::set_permissions(lab.path("state"), fs::Permissions::from_mode(0o700)).unwrap();
    let inode = fs::metadata(&lock).unwrap().ino();
    lab.ok("baseline --target a");
    let letter = lab.letter("a/SMOKE.md", "isolated smoke letter").canonicalize().unwrap();
    let held = fs::File::options().write(true).open(&lock).unwrap();
    assert_eq!(unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
    assert!(lab.fails("daemon --once").contains("already holds lock"));
    assert_eq!(lab.log(), "", "neither the baseline nor a second daemon delivers");
    drop(held);

    let batch = || {
        let sql = "SELECT batch_id, stage, turn_id FROM batches";
        let row = |row: &rusqlite::Row| Ok([row.get(0)?, row.get(1)?, row.get(2)?]);
        lab.ledger().query_row::<[String; 3], _, _>(sql, [], row).unwrap()
    };
    lab.ok("daemon --once");
    let (sent, first) = (lab.log(), batch());
    lab.ok("daemon --once");
    assert_eq!((lab.log(), batch()), (sent.clone(), first.clone()));
    assert_eq!(lab.delivered(), [["SMOKE.md"]]);
    let sent: Value = serde_json::from_str(&sent).unwrap();
    assert_eq!(sent["batch_id"], first[0]);
    assert_eq!(first[1..], ["verified_started", "t-1"]);
    let manifests = fs::read_dir(lab.path("state/manifests/a")).unwrap();
    let mut manifests = manifests.map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap());
    assert!(manifests.next().unwrap().contains(letter.to_str().unwrap()));
    assert!(manifests.next().is_none());
    assert_eq!(fs::read(old).unwrap(), b"do not move this record");
    assert_eq!(fs::metadata(&lock).unwrap().ino(), inode);
    let owner: Value = serde_json::from_slice(&fs::read(lock).unwrap()).unwrap();
    assert!(owner["pid"].is_u64());
}
