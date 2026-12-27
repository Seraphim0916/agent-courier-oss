use super::fakes::{Trial, STATE_DIR, WITH_TARGET};
use super::*;

/// See `writable_root`: Codex refuses every command when a root has a symlink in it.
#[test]
fn writable_root_never_contains_a_symlink() {
    let mut t = Trial::new("");
    let real = t.tmp.path().canonicalize().unwrap().join("real");
    fs::create_dir_all(real.join("project-alpha")).unwrap();
    t.env.mail_root = t.tmp.path().join("link");
    std::os::unix::fs::symlink(&real, &t.env.mail_root).unwrap();
    assert_eq!(writable_root(&t.env, "alpha"), real.join("project-alpha"));
}

#[test]
fn open_retries_the_failed_step_and_does_not_open_a_second_thread() {
    let mut t = Trial::new("");
    t.courier.fail_register = true;
    let err = t.open(Some("low")).unwrap_err();
    assert_eq!(err.step, "register", "{err}");
    assert_eq!(t.codex.opens, 1);
    assert_eq!(t.open(Some("low")).unwrap(), "th-1");
    assert_eq!(t.codex.opens, 1, "retry must not open another thread");
    assert_eq!(t.codex.intros, 1);
    assert_eq!(t.courier.baselines, 1);
    let again = t.open(None).unwrap_err();
    assert_eq!(list_session_if_open(&again), Some("th-1"));
    let row = t.row();
    assert_eq!(row.state, "open");
    assert_eq!(row.effort, "low");
    assert_eq!(row.opened, "2026-12-26T03:00:00Z");
    assert_eq!(row.title, "alpha｜check job｜gpt-5.4");
}

#[test]
fn close_undoes_a_partial_open_and_blocks_on_an_unnamed_letter() {
    for config in ["", WITH_TARGET] {
        let mut t = Trial::new(config);
        t.open(None).unwrap();
        let letter = Path::new(&t.progress().mailbox).join("LETTER-9.md");
        fs::write(&letter, "work\n").unwrap();
        let err = t.close(false).unwrap_err();
        assert_eq!(err.step, "unreported", "{err}");
        assert!(err.message.contains("LETTER-9.md"), "{err}");
        let after = t.progress();
        assert!(!after.closing, "a refused close must not store closing");
        assert!(!after.closed);
        assert_eq!(t.row().state, "open", "refusal must leave the row unchanged");
        let again = t.open(None).unwrap_err();
        assert_eq!(list_session_if_open(&again), Some("th-1"), "{again}");
        assert_eq!(t.codex.archives, 0);
        if config.is_empty() {
            continue;
        }
        fs::write(Path::new(&after.reports).join("note.md"), "answered LETTER-9.md\n").unwrap();
        assert_eq!(t.close(false).unwrap().session_id, "th-1");
        assert_eq!(t.codex.archives, 1);
        assert!(t.courier.checks >= 1);
        let text = fs::read_to_string(&t.env.courier_config).unwrap();
        assert!(!text.contains("alpha.w1"), "{text}");
        assert!(letter.exists());
        let closed = t.row();
        assert_eq!(closed.state, "closed");
        // The other Mac puts an older table back: once with the row still open, once without it.
        let mut stale = closed.clone();
        stale.state = "open".into();
        for old in [vec![stale], Vec::new()] {
            write_workers(&t.table(), &old).unwrap();
            let listed = cmd_list(&t.env, Some("alpha")).unwrap();
            assert!(listed.contains("\tclosed\t"), "{listed}");
            assert!(t.send(&letter).is_err());
            persist(&t.env, &t.progress()).unwrap();
            assert_eq!(t.row().state, "closed");
        }
        let again = t.open(None).unwrap_err();
        assert!(again.to_string().contains("closed"), "{again}");
    }
}

#[test]
fn off_project_and_bad_effort_do_no_work() {
    let mut t = Trial::new("");
    for (project, effort, step) in [("old", None, "project"), ("alpha", Some("max"), "effort")] {
        assert_eq!(t.open_in(project, effort).unwrap_err().step, step);
        assert_eq!(t.codex.opens, 0);
    }
}

#[test]
fn adopt_when_the_daemon_listens_and_unknown_variant_does_not_fall_back() {
    let mut t = Trial::new(STATE_DIR);
    t.courier.listening = true;
    t.open(None).unwrap();
    assert_eq!(t.courier.adopts, 1);
    assert_eq!(t.courier.baselines, 0, "baseline must not run while a daemon listens");
    assert_eq!(t.courier.reloads, 0, "adopt needs no separate reload");

    let mut t = Trial::new(STATE_DIR);
    t.courier.adopt_error =
        Some("invalid control JSON: unknown variant `adopt`, expected one of `ping`, `reload`");
    let err = t.open(None).unwrap_err();
    assert_eq!(err.step, "baseline", "{err}");
    assert!(err.message.contains("unknown variant"), "{err}");
    assert_eq!(t.courier.baselines, 0, "no fallback to baseline");
    assert_eq!(t.courier.reloads, 0, "daemon was not stopped or reloaded");
    assert!(!t.progress().baselined);
    assert!(!t.progress().closing);
}

#[test]
fn close_refuses_a_running_turn_unless_forced() {
    let mut t = Trial::new(STATE_DIR);
    t.codex.running = true;
    t.open(None).unwrap();
    let err = t.close(false).unwrap_err();
    assert_eq!(err.step, "turn", "{err}");
    assert_eq!(t.codex.archives, 0);
    assert!(t.codex.reads >= 1);
    assert!(!t.progress().closing, "running refusal must change nothing");
    assert_eq!(t.row().state, "open");
    t.close(true).unwrap();
    assert_eq!(t.codex.archives, 1, "--force overrides a running turn");
}

#[test]
fn send_refuses_closed_and_closing_workers() {
    for (config, failed_step, state) in [(WITH_TARGET, None, "closed"), (STATE_DIR, Some("archive"), "closing")] {
        let mut t = Trial::new(config);
        t.codex.fail_archive = failed_step.is_some();
        t.open(None).unwrap();
        assert_eq!(t.close(true).err().map(|err| err.step), failed_step);
        assert_eq!(t.row().state, state);
        let note = t.tmp.path().join("NOTE.md");
        fs::write(&note, "hello\n").unwrap();
        let err = t.send(&note).unwrap_err();
        assert!(err.to_string().contains(state), "{err}");
    }
}
