//! A running daemon: `baseline --live`, slow seats, the end of a run.

use super::BIN;
use courier_testkit::{target_toml, wait_until, write, Lab, LIMIT};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

const ADOPT_B: &str = "baseline --target b --live";

fn configure(lab: &Lab, settings: &str, targets: &[&str]) {
    let targets: Vec<_> = targets.iter().map(|id| target_toml(id)).collect();
    lab.configure(&format!("{settings}{}", targets.concat()));
}

fn pinned(settings: &str, targets: &[&str]) -> Lab {
    let lab = Lab::with_targets(BIN, settings, targets);
    for id in targets {
        lab.ok(&format!("baseline --target {id}"));
    }
    lab
}

/// Standard output of a refused `--live` pin.
fn refused(lab: &Lab, id: &str) -> Value {
    let run = lab.run(&format!("baseline --target {id} --live"));
    assert_ne!(run.code, 0, "{run:?}");
    let answer: Value = serde_json::from_str(&run.out).unwrap();
    assert_eq!(answer["type"], "error");
    answer["message"].clone()
}

fn count(lab: &Lab, sql: &str) -> i64 {
    lab.ledger().query_row(sql, [], |row| row.get(0)).unwrap()
}

/// One line to the control socket and the line that comes back.
fn ask(lab: &Lab, line: &str) -> Option<String> {
    let mut stream = UnixStream::connect(lab.path("state/daemon.sock")).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    stream.write_all(format!("{line}\n").as_bytes()).ok()?;
    let mut answer = String::new();
    BufReader::new(stream).read_line(&mut answer).ok()?;
    (!answer.is_empty()).then_some(answer)
}

#[test]
fn a_new_seat_joins_while_the_daemon_runs() {
    let lab = pinned("", &["a"]);
    let _daemon = lab.daemon();
    lab.letter("a/A1.md", "work");
    lab.wait_for("A1.md");
    configure(&lab, "", &["a", "b"]);
    let adopted = json!({"type":"adopted", "target":"b", "versions":0});
    assert_eq!(lab.json(ADOPT_B), adopted);
    lab.letter("b/B1.md", "work");
    lab.wait_for("B1.md");
    let pin = || {
        let sql = "SELECT captured_at_ms, versions_json, inbox_dir FROM cutover_baselines
                   WHERE mailbox_id = 'b'";
        let row = |row: &rusqlite::Row| Ok((row.get(0)?, row.get(1)?, row.get(2)?));
        lab.ledger().query_row::<(i64, String, String), _, _>(sql, [], row).unwrap()
    };
    let before = pin();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(lab.json(ADOPT_B), adopted, "a second pin changes nothing");
    assert_eq!(pin(), before);
    std::thread::sleep(Duration::from_millis(250));
    lab.letter("b/B2.md", "work");
    lab.wait_for("B2.md");
    assert_eq!(lab.got("a"), ["A1.md"]);
    assert_eq!(lab.got("b"), ["B1.md", "B2.md"]);
}

#[test]
fn a_seat_that_cannot_join_leaves_the_others_at_work() {
    let lab = pinned("", &["a"]);
    let _daemon = lab.daemon();
    lab.letter("occupied/HERE.md", "from before");
    write(lab.path("hidden/.staging.tmp"), "partial", 0o600);
    for id in ["occupied", "hidden"] {
        configure(&lab, "", &["a", id]);
        assert!(refused(&lab, id).to_string().contains("--snapshot"));
    }
    assert!(refused(&lab, "nobody").to_string().contains("unknown target"));
    let relative = target_toml("b").replace("@/b", "relative/path");
    lab.configure(&(target_toml("a") + &relative));
    refused(&lab, "b");
    write(lab.path("config.toml"), "[[targets]\nid = [broken\n", 0o600);
    let answer = ask(&lab, r#"{"cmd":"adopt","target":"b"}"#).unwrap();
    assert!(answer.contains(r#""type":"error""#), "{answer}");
    lab.fails(ADOPT_B);
    for table in ["cutover_baselines", "target_health"] {
        let sql = format!("SELECT count(*) FROM {table} WHERE mailbox_id <> 'a'");
        assert_eq!(count(&lab, &sql), 0);
    }
    lab.letter("a/AFTER.md", "still at work");
    lab.wait_for("AFTER.md");
    assert_eq!(lab.delivered(), [["AFTER.md"]]);
}

#[test]
fn a_seat_does_not_join_from_another_directory() {
    let lab = pinned("", &["a"]);
    let _daemon = lab.daemon();
    std::fs::create_dir(lab.path("moved")).unwrap();
    lab.edit("@/a\"", "@/moved\"");
    refused(&lab, "a");
    let inbox = lab.path("a").canonicalize().unwrap();
    let sql = format!("SELECT count(*) FROM cutover_baselines WHERE inbox_dir = '{}'", inbox.display());
    assert_eq!(count(&lab, &sql), 1);
    lab.letter("moved/WRONG.md", "must stay");
    lab.letter("a/RIGHT.md", "still watched");
    lab.wait_for("RIGHT.md");
    assert_eq!(lab.delivered(), [["RIGHT.md"]]);
}

#[test]
fn a_new_seat_changes_neither_queue_nor_rate_of_another() {
    let limit = "rate_limit_max_sends = 2\n";
    let lab = pinned(limit, &["a"]);
    let _daemon = lab.daemon();
    for name in ["A1.md", "A2.md"] {
        lab.letter(&format!("a/{name}"), name);
        lab.wait_for(name);
    }
    lab.letter("a/A3.md", "over the limit");
    let full = || {
        let status = lab.json("status --json");
        let seats = status["targets"].as_array().unwrap();
        let seat = seats.iter().find(|seat| seat["mailbox_id"] == "a").unwrap();
        seat["queued_batches"] == 1 && seat["rate_used_in_window"] == 2 && seat["rate_limited"] == true
    };
    assert!(wait_until(LIMIT, full));
    let queued = || {
        let sql = "SELECT batch_id, created_at_ms, attempts FROM batches WHERE stage = 'queued'";
        let row = |row: &rusqlite::Row| Ok((row.get(0)?, row.get(1)?, row.get(2)?));
        lab.ledger().query_row::<(String, i64, u32), _, _>(sql, [], row).unwrap()
    };
    let before = queued();
    configure(&lab, limit, &["a", "b"]);
    lab.ok(ADOPT_B);
    lab.letter("b/B1.md", "work");
    lab.wait_for("B1.md");
    assert!(full());
    assert_eq!(queued(), before);
    assert_eq!(count(&lab, "SELECT count(*) FROM rate_events WHERE mailbox_id = 'a'"), 2);
    assert_eq!(lab.got("a"), ["A1.md", "A2.md"]);
}

#[test]
fn joining_needs_a_daemon_and_waits_for_the_delivery_under_way() {
    let lab = Lab::with_targets(BIN, "", &["a"]);
    lab.fails("baseline --target a --live");
    let both = lab.run("baseline --target a --live --snapshot @/handoff.json");
    assert_eq!(both.code, 2);
    assert!(lab.ok("baseline --target a").contains("baseline pinned for a"));
    lab.slow("a", 1);
    let _daemon = lab.daemon();
    lab.letter("a/A1.md", "slow");
    lab.wait_for_file("begun");
    assert_eq!(lab.log(), "");
    configure(&lab, "", &["a", "b"]);
    lab.ok(ADOPT_B);
    assert_eq!(lab.got("a"), ["A1.md"]);
    lab.letter("b/B1.md", "work");
    lab.wait_for("B1.md");
}

#[test]
fn a_slow_seat_holds_up_nobody() {
    let lab = pinned("", &["a", "b", "c"]);
    lab.slow("a", 12);
    let _daemon = lab.daemon();
    lab.letter("a/A1.md", "slow");
    lab.wait_for_file("begun");
    lab.letter("b/B1.md", "work");
    lab.letter("c/C1.md", "work");
    let begin = Instant::now();
    assert!(ask(&lab, r#"{"cmd":"status"}"#).is_some());
    assert!(begin.elapsed() < Duration::from_secs(3), "{:?}", begin.elapsed());
    lab.wait_for("B1.md");
    lab.wait_for("C1.md");
    lab.letter("b/B2.md", "later");
    lab.wait_for("B2.md");
    assert!(lab.got("a").is_empty(), "the slow one is still at it");
    lab.wait_for("A1.md");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(lab.read("begun"), "a\n");
    assert!(!ask(&lab, r#"{"cmd":"status"}"#).unwrap().contains("\"halted\":true"));
    let log = lab.read("log");
    assert_eq!(log.matches("[agent-courier:a] takes long").count(), 1, "{log}");
}

/// Ended in the middle of a delivery: it is finished first, or the next start would find it
/// uncertain.
#[test]
fn an_end_waits_for_the_delivery_under_way() {
    let lab = pinned("", &["a"]);
    lab.slow("a", 4);
    let mut daemon = lab.daemon();
    lab.letter("a/A1.md", "slow");
    lab.wait_for_file("begun");
    std::thread::sleep(Duration::from_millis(2500));
    assert!(ask(&lab, r#"{"cmd":"shutdown"}"#).is_some());
    assert!(wait_until(LIMIT, || daemon.ended()));
    assert_eq!(lab.got("a"), ["A1.md"]);
    lab.ok("daemon --once");
    assert_eq!(lab.read("begun"), "a\n");
    assert_eq!(lab.json("status --json")["targets"][0]["halted"], false);
}

/// A new configuration is not read while a delivery runs with the old one.
#[test]
fn a_reload_waits_for_the_delivery_under_way() {
    let lab = pinned("", &["a", "b"]);
    lab.slow("a", 4);
    let _daemon = lab.daemon();
    lab.letter("a/A1.md", "slow");
    lab.wait_for_file("begun");
    let _ = ask(&lab, r#"{"cmd":"reload"}"#);
    assert!(ask(&lab, r#"{"cmd":"ping"}"#).is_some());
    lab.letter("b/B1.md", "work");
    lab.wait_for("A1.md");
    lab.wait_for("B1.md");
    assert_eq!(lab.read("begun"), "a\n");
}
