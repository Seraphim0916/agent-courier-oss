use super::*;

const SAMPLE: &str = r#"state_dir = "/tmp/state"

[[targets]]
id = "alpha.w1"
inbox_dir = "/mail/a"
session_id = "s1"

[targets.adapter]
type = "local_bridge"
timeout_ms = 25000

[[targets]]
id = "alpha.w2"
inbox_dir = "/mail/b"
session_id = "s2"

[targets.adapter]
type = "codex_ws"
ws_url = "ws://127.0.0.1:9"
timeout_ms = 8000

[alerts]
failure_threshold = 3
"#;

/// A temporary home with a config in its folder `cfg`.
fn sample() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("cfg/config.toml");
    fs::create_dir(tmp.path().join("cfg")).unwrap();
    fs::write(&config, SAMPLE).unwrap();
    (tmp, config)
}

fn backups(dir: &Path) -> Vec<PathBuf> {
    let entries = fs::read_dir(dir).unwrap().map(|entry| entry.unwrap().path());
    entries.filter(|path| file_name(path).contains("bak")).collect()
}

#[test]
fn removal_keeps_the_other_target_and_the_tail() {
    let out = remove_target_text(SAMPLE, "alpha.w1").unwrap();
    let (w1, w2) = (SAMPLE.find("[[").unwrap(), SAMPLE.rfind("[[").unwrap());
    assert_eq!(out, [&SAMPLE[..w1], &SAMPLE[w2..]].concat());
    assert_eq!(remove_target_text(&out, "alpha.w1").unwrap(), out);
}

#[test]
fn check_config_failure_leaves_the_live_file() {
    let (home, config) = sample();
    let refuse = &mut |_: &Path| Err("bad candidate".into());
    let err = install_without_target(&config, "alpha.w1", home.path(), refuse).unwrap_err();
    assert!(err.contains("bad candidate"), "{err}");
    assert_eq!(fs::read_to_string(&config).unwrap(), SAMPLE);
    let beside = backups(parent_of(&config));
    assert!(beside.is_empty(), "backup must not sit beside the live config");
    let saved = backups(&backup_dir(home.path()));
    assert_eq!(fs::read_to_string(&saved[0]).unwrap(), SAMPLE);
}

#[test]
fn backup_directory_aliasing_config_parent_fails_closed() {
    let (home, config) = sample();
    let backup = backup_dir(home.path());
    fs::create_dir_all(parent_of(&backup)).unwrap();
    std::os::unix::fs::symlink(parent_of(&config), &backup).unwrap();
    let accept = &mut |_: &Path| Ok(());
    let err = install_without_target(&config, "alpha.w1", home.path(), accept).unwrap_err();
    assert!(err.contains("beside"), "{err}");
    assert_eq!(fs::read_to_string(&config).unwrap(), SAMPLE);
    assert!(backups(parent_of(&config)).is_empty());
}

#[test]
fn backups_keep_the_newest_three() {
    let (home, config) = sample();
    for id in ["alpha.w1", "alpha.w2", "alpha.w1", "alpha.w2"] {
        fs::write(&config, SAMPLE).unwrap();
        install_without_target(&config, id, home.path(), &mut |_| Ok(())).unwrap();
    }
    let days = fs::read_dir(home.path().join(".local/state/agent-courier/backups")).unwrap();
    let kept: usize = days.map(|day| backups(&day.unwrap().path()).len()).sum();
    assert_eq!(kept, 3);
    assert!(backups(parent_of(&config)).is_empty());
}
