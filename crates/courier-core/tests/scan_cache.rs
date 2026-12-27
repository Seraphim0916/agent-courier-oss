//! An unchanged file is read once, and nothing that changed is ever taken from the cache.

use courier_core::{scan_inbox, scan_inbox_cached, PermissionPolicy, ScanCache, ScanOutcome};
use courier_testkit::{set_modified, write};
use std::fs;
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

const POLICY: PermissionPolicy = PermissionPolicy::RequirePublicOrGroupRead;

/// Longer than the time a fresh file is held to be unsettled.
fn settle() {
    std::thread::sleep(Duration::from_millis(2100));
}

/// The cached scan must say exactly what a full scan says.
fn same(dir: &Path, cache: &mut ScanCache) -> ScanOutcome {
    let cached = scan_inbox_cached(dir, POLICY, cache);
    let full = scan_inbox(dir, POLICY);
    assert_eq!(format!("{cached:?}"), format!("{full:?}"));
    cached
}

fn modified(file: &Path) -> Duration {
    let time = fs::metadata(file).unwrap().modified().unwrap();
    time.duration_since(UNIX_EPOCH).unwrap()
}

#[test]
fn unchanged_files_are_read_once() {
    let dir = tempfile::tempdir().unwrap();
    for n in 0..5 {
        write(dir.path().join(format!("{n}.md")), format!("letter {n}"), 0o644);
    }
    settle();
    let mut cache = ScanCache::default();
    for _ in 0..4 {
        same(dir.path(), &mut cache);
    }
    assert_eq!(cache.files_read, 5);
    write(dir.path().join("new.md"), "new", 0o644);
    same(dir.path(), &mut cache);
    assert_eq!(cache.files_read, 6);
}

#[test]
fn every_change_is_seen() {
    let dir = tempfile::tempdir().unwrap();
    let file = write(dir.path().join("a.md"), "one", 0o644);
    settle();
    let mut cache = ScanCache::default();
    same(dir.path(), &mut cache);
    // The same length, and the old modification time put back: the change time still tells.
    let old = modified(&file);
    write(&file, "two", 0o644);
    set_modified(&file, old);
    same(dir.path(), &mut cache);
    // Replaced by another file of the same size and time.
    settle();
    same(dir.path(), &mut cache);
    let other = write(dir.path().join(".other"), "six", 0o644);
    set_modified(&other, old);
    fs::rename(&other, &file).unwrap();
    same(dir.path(), &mut cache);
    // No longer readable for others: the gate comes before the cache.
    settle();
    same(dir.path(), &mut cache);
    write(&file, "six", 0o600);
    let ScanOutcome::Available { files, skipped_private_mode, .. } = same(dir.path(), &mut cache) else {
        panic!("inbox not available");
    };
    assert!(files.is_empty() && skipped_private_mode == 1);
    fs::remove_file(&file).unwrap();
    same(dir.path(), &mut cache);
}

#[test]
fn a_fresh_or_future_file_is_read_again() {
    let dir = tempfile::tempdir().unwrap();
    let file = write(dir.path().join("fresh.md"), "x", 0o644);
    let mut cache = ScanCache::default();
    let mut read_twice = || {
        scan_inbox_cached(dir.path(), POLICY, &mut cache);
        scan_inbox_cached(dir.path(), POLICY, &mut cache);
        cache.files_read
    };
    assert_eq!(read_twice(), 2);
    set_modified(&file, modified(&file) + Duration::from_secs(3600));
    settle();
    assert_eq!(read_twice(), 4);
}
