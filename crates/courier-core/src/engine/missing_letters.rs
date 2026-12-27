//! Letters listed by iCloud but not downloaded: asked for, told once, old ones left alone.
use crate::downloads::{notice_name, DatalessFile, Downloads, TELL_AFTER_MS};
use crate::ledger::CourierLedger;
use crate::{current_epoch_ms, CourierConfig, CourierEngine};
use std::fs;
use std::path::PathBuf;

#[test]
fn a_missing_letter_is_told_once_and_an_evicted_old_one_never() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let inbox = root.join("in");
    fs::create_dir(&inbox).unwrap();
    let path = root.join("config.toml");
    let text = format!(
        "state_dir = \"{0}/state\"\nmax_notify_age_secs = 604800\n[[targets]]\nid = \"seat\"\n\
         inbox_dir = \"{0}/in\"\nsession_id = \"s\"\n[targets.adapter]\n\
         type = \"ndjson_exec\"\nprogram = \"/usr/bin/false\"\n",
        root.display()
    );
    fs::write(&path, text).unwrap();
    let config = CourierConfig::load_from_path(&path).unwrap();
    crate::fs_sec::ensure_private_dir(&config.state_dir).unwrap();
    drop(CourierLedger::open(&config.state_dir).unwrap());
    let now = current_epoch_ms();
    let db = rusqlite::Connection::open(config.state_dir.join("ledger.db")).unwrap();
    db.execute(
        "INSERT INTO seen_files (mailbox_id, filename, sha256, size, mtime_ns, first_seen_ms, disposition)
         VALUES ('seat', 'known.md', 'x', 1, ?1, ?2, 'baselined')",
        [now * 1_000_000, now],
    )
    .unwrap();
    drop(db);
    let mut engine = CourierEngine::new(config).unwrap();
    engine.downloads = Downloads::with_program(PathBuf::from("/usr/bin/true"));
    let file =
        |name: &str, mtime_ms: i64| DatalessFile { name: name.into(), path: inbox.join(name), size: 9, mtime_ms };
    let cache = engine.scan_caches.entry("seat".into()).or_default();
    let old = file("old.md", now - 8 * 86_400_000);
    cache.dataless = vec![file("new.md", now), file("known.md", now), old];
    let listed = || {
        let entries = fs::read_dir(&inbox).unwrap().map(|entry| entry.unwrap());
        entries.map(|entry| entry.file_name().into_string().unwrap()).collect::<Vec<_>>()
    };
    engine.fetch_missing("seat", &inbox, now);
    assert!(listed().is_empty());
    engine.fetch_missing("seat", &inbox, now + TELL_AFTER_MS);
    assert_eq!(listed(), [notice_name("new.md")]);
    let written = || {
        let notice = fs::metadata(inbox.join(notice_name("new.md"))).unwrap();
        notice.modified().unwrap()
    };
    let told = written();
    engine.fetch_missing("seat", &inbox, now + 2 * TELL_AFTER_MS);
    assert_eq!((listed().len(), written()), (1, told));
    // a newer version of a known letter counts as new
    engine.scan_caches.get_mut("seat").unwrap().dataless = vec![file("known.md", now + 5_000)];
    engine.fetch_missing("seat", &inbox, now);
    engine.fetch_missing("seat", &inbox, now + TELL_AFTER_MS);
    assert_eq!(listed().len(), 2);
}
