//! Notices to the controller, session states and recovery after a crash. Nothing is sent.

mod alerts;
mod cutover;
mod session;

use courier_core::AdapterOutcomeKind::*;
use courier_core::*;
use courier_testkit::{codex, Bench, SESSION};
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};

/// Longer than the largest backoff, so every step tries once.
const STEP: i64 = 61_000;

fn identify(config: &mut CourierConfig) {
    config.targets[0].role = Some("agent-a-w1".into());
    config.targets[0].controller = Some("agent-a".into());
}

/// Notices stay in the state directory, which only the operator reads.
fn private(outcomes: &[AdapterOutcomeKind], grace: u64) -> Bench {
    Bench::new(outcomes, |config| {
        identify(config);
        config.confirm_grace_secs = grace;
    })
}

fn chief(config: &CourierConfig) -> PathBuf {
    config.state_dir.with_file_name("mailbox-chief")
}

/// Sends the notices to the inbox of the controller.
fn publish(config: &mut CourierConfig) {
    let dir = chief(config);
    fs::create_dir_all(&dir).unwrap();
    config.alerts.dir = Some(dir);
}

fn watched(outcomes: &[AdapterOutcomeKind]) -> Bench {
    Bench::new(outcomes, |config| {
        identify(config);
        publish(config);
    })
}

/// Name and text of every notice, by name.
fn notices(dir: &Path) -> Vec<(String, String)> {
    let files = fs::read_dir(dir).unwrap().map(|entry| entry.unwrap().path());
    let mut notices: Vec<_> = files
        .map(|path| (path.file_name().unwrap().to_str().unwrap().to_owned(), path))
        .filter(|(name, _)| !name.starts_with('.'))
        .map(|(name, path)| (name, fs::read_to_string(path).unwrap()))
        .collect();
    notices.sort();
    notices
}

fn published(bench: &Bench) -> Vec<(String, String)> {
    notices(&chief(bench.engine.config()))
}

fn count(bench: &Bench, prefix: &str) -> usize {
    let notices = published(bench);
    notices.iter().filter(|(name, _)| name.starts_with(prefix)).count()
}

async fn steps(bench: &mut Bench, start: i64, steps: std::ops::Range<i64>) {
    for step in steps {
        bench.tick(start + step * STEP).await;
    }
}
