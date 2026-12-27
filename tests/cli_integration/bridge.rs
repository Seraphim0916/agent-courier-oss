//! A bridge whose conversation is gone must end by itself and free the lock of its role.
//! (An orphan held the role of the chief controller for a day, 2026-12-23.)

use super::BIN;
use courier_testkit::{wait_until, Daemon, Lab, LIMIT};
use std::fs;
use std::os::unix::net::UnixListener;
use std::process::Command;
use std::thread::sleep;
use std::time::Duration;

const ENDS: Duration = Duration::from_secs(35);

#[test]
fn a_bridge_ends_with_its_conversation_and_only_then() {
    let lab = Lab::new(BIN);
    lab.configure("");
    let online = |role: &str| lab.path(&format!("state/bridges/{role}.sock")).exists();
    // Stands for a living conversation; its socket carries its process number.
    let mut talk = Daemon::spawn(Command::new("sleep").arg("120"), &lab.path("log"));
    let living = format!("{}.sock", talk.0.id());
    let _living = UnixListener::bind(lab.path(&living)).unwrap();
    let removed = UnixListener::bind(lab.path("removed.sock")).unwrap();
    let start = |command: &mut Command, socket: &str| {
        command.env("CLAUDE_CODE_MESSAGING_SOCKET", lab.path(socket));
        command.env("CLAUDE_CODE_MESSAGING_TOKEN", "test-only");
        Daemon::spawn(command, &lab.path("log"))
    };
    let bridge = |role: &str, socket: &str| {
        let args = format!("bridge --target {role} --state-dir @/state claude-socket");
        start(&mut lab.command(&args), socket)
    };
    let shell = |role: &str, then: &str| {
        let line = format!("'{BIN}' bridge --target {role} --state-dir @/state claude-socket {then}");
        start(Command::new("/bin/sh").arg("-c").arg(lab.fill(&line)), &living)
    };
    let (mut stays, mut loses) = (bridge("stays", &living), bridge("loses", "removed.sock"));
    // A shell stands between, as in a seat started from the Bash tool, and outlives the conversation.
    let _between = shell("between", "; sleep 60");
    // Its parent ends at once, while the conversation lives on.
    let _parent = shell("orphan", "&");
    for role in ["stays", "loses", "orphan", "between"] {
        assert!(wait_until(LIMIT, || online(role)), "{role}");
    }
    drop(removed);
    fs::remove_file(lab.path("removed.sock")).unwrap();
    assert!(wait_until(ENDS, || loses.ended()), "socket gone: must end");
    assert!(wait_until(ENDS, || !online("orphan")), "parent gone: must end");
    assert!(!stays.ended(), "a living conversation keeps its bridge");
    let mut next = bridge("loses", &living);
    assert!(wait_until(LIMIT, || online("loses")) && !next.ended(), "the role is free");

    // The socket is away for one check at most, then the bridge itself sleeps: it stays.
    fs::rename(lab.path(&living), lab.path("aside")).unwrap();
    sleep(Duration::from_secs(8));
    fs::rename(lab.path("aside"), lab.path(&living)).unwrap();
    let id = stays.0.id() as i32;
    assert_eq!(unsafe { libc::kill(id, libc::SIGSTOP) }, 0);
    sleep(Duration::from_secs(25));
    assert_eq!(unsafe { libc::kill(id, libc::SIGCONT) }, 0);
    sleep(Duration::from_secs(12));
    assert!(!stays.ended() && !next.ended() && online("between"));

    // The process of the conversation dies and leaves its socket file behind.
    talk.stop();
    assert!(lab.path(&living).exists());
    let both = wait_until(ENDS, || stays.ended() && next.ended());
    assert!(both, "conversation dead: must end");
    let freed = wait_until(Duration::from_secs(5), || !online("between"));
    assert!(freed, "a shell between must not keep it");
}
