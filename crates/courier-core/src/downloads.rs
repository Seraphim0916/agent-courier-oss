//! Letters that iCloud lists but has not downloaded (`SF_DATALESS`).
//!
//! Opening such a file blocks until the cloud delivers it, so the daemon never does. It asks the
//! system for the file once, on a thread of its own, and the download is then noticed like any
//! new file. What is still missing after [`TELL_AFTER_MS`] is told to the seat by name, once.

use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long a file may stay away after it was asked for before the seat is told.
pub const TELL_AFTER_MS: i64 = 60_000;
/// Time limit of one request; the request only hands the wish to the system.
const ASK_LIMIT: Duration = Duration::from_secs(20);
/// Requests running at the same time; further files wait for the next round.
const ASK_AT_ONCE: usize = 4;

/// A listed file without its contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatalessFile {
    pub name: String,
    pub path: PathBuf,
    pub size: u64,
    pub mtime_ms: i64,
}

/// A file name has 255 bytes, and the temporary name while writing takes 31 more than the final one.
const NOTICE_NAME_MAX: usize = 255 - 31;

/// File name of the letter that tells a seat about a missing file. Its presence in the inbox is
/// the record that the seat was told, so a restart does not tell it again.
pub fn notice_name(name: &str) -> String {
    let whole = format!("NOT-DOWNLOADED-{name}.md");
    if whole.len() <= NOTICE_NAME_MAX {
        return whole;
    }
    let hash = hex::encode(&Sha256::digest(name.as_bytes())[..6]);
    let mut end = NOTICE_NAME_MAX - "NOT-DOWNLOADED--.md".len() - hash.len();
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    format!("NOT-DOWNLOADED-{}-{hash}.md", &name[..end])
}

pub fn notice_body(file: &DatalessFile) -> String {
    format!(
        "# {} is not downloaded yet\n\n\
         iCloud lists this letter ({} bytes), but its contents have not arrived on this Mac.\n\
         The courier asked for it more than {} s ago. No checksum: the file was not read.\n\
         Opening it fetches it and may take a while. It is announced as usual once it is here.\n",
        file.name,
        file.size,
        TELL_AFTER_MS / 1000
    )
}

/// Files asked for, by inbox and name, with the time of the request.
#[derive(Clone, Debug)]
pub struct Downloads {
    program: PathBuf,
    asked: HashMap<(String, String), i64>,
    running: Arc<AtomicUsize>,
}

impl Default for Downloads {
    fn default() -> Self {
        Self::with_program(PathBuf::from("/usr/bin/brctl"))
    }
}

impl Downloads {
    pub fn with_program(program: PathBuf) -> Self {
        Self { program, asked: HashMap::new(), running: Arc::default() }
    }

    /// Asks for each of `missing` once and returns those that are overdue. `missing` is all that is
    /// missing in this inbox now; what is no longer in it has arrived or gone and is forgotten.
    pub fn step(&mut self, mailbox: &str, missing: &[DatalessFile], now_ms: i64) -> Vec<DatalessFile> {
        self.asked.retain(|(m, n), _| m != mailbox || missing.iter().any(|f| f.name == *n));
        let mut overdue = Vec::new();
        for file in missing {
            let key = (mailbox.to_owned(), file.name.clone());
            match self.asked.get(&key) {
                Some(at) if now_ms.saturating_sub(*at) >= TELL_AFTER_MS => overdue.push(file.clone()),
                Some(_) => {}
                None => {
                    if self.ask(file) {
                        self.asked.insert(key, now_ms);
                    }
                }
            }
        }
        overdue
    }

    /// `false` when too many requests are running; the file is asked for in a later round.
    fn ask(&self, file: &DatalessFile) -> bool {
        if self.running.load(SeqCst) >= ASK_AT_ONCE {
            return false;
        }
        self.running.fetch_add(1, SeqCst);
        let (program, path, running) = (self.program.clone(), file.path.clone(), self.running.clone());
        std::thread::spawn(move || {
            let child = Command::new(&program)
                .arg("download")
                .arg(&path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            match child {
                Ok(mut child) => {
                    let start = Instant::now();
                    while matches!(child.try_wait(), Ok(None)) {
                        if start.elapsed() > ASK_LIMIT {
                            let _ = child.kill();
                            let _ = child.wait();
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
                Err(err) => eprintln!("[agent-courier] cannot run {}: {err}", program.display()),
            }
            running.fetch_sub(1, SeqCst);
        });
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_letter_with_a_very_long_name_can_be_told_about() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(notice_name("TASK-1.md"), "NOT-DOWNLOADED-TASK-1.md.md");
        let mut names = std::collections::BTreeSet::new();
        for long in
            ["a".repeat(252) + ".md", "a".repeat(251) + "b.md", "字".repeat(84) + ".md", "a".repeat(201) + ".md"]
        {
            let name = notice_name(&long);
            let path = dir.path().join(&name);
            crate::fs_sec::atomic_write_into_existing_dir(&path, b"x", 0o644).unwrap();
            assert!(name.starts_with("NOT-DOWNLOADED-") && name.ends_with(".md"));
            names.insert(name);
        }
        assert_eq!(names.len(), 4);
    }

    fn file(name: &str) -> DatalessFile {
        DatalessFile { name: name.into(), path: PathBuf::from("/nowhere").join(name), size: 7, mtime_ms: 1 }
    }

    #[test]
    fn asked_once_told_after_a_minute_forgotten_when_it_arrives() {
        let mut d = Downloads::with_program(PathBuf::from("/usr/bin/true"));
        let missing = [file("a.md")];
        assert!(d.step("m", &missing, 0).is_empty());
        assert!(d.step("m", &missing, TELL_AFTER_MS - 1).is_empty());
        assert_eq!(d.asked.len(), 1);
        assert_eq!(d.step("m", &missing, TELL_AFTER_MS), missing);
        // another inbox does not touch it, its own empty list clears it
        assert!(d.step("other", &[], TELL_AFTER_MS).is_empty());
        assert_eq!(d.asked.len(), 1);
        assert!(d.step("m", &[], TELL_AFTER_MS).is_empty());
        assert!(d.asked.is_empty());
    }

    #[test]
    fn a_hanging_request_neither_blocks_nor_piles_up() {
        let mut d = Downloads::with_program(PathBuf::from("/bin/sleep"));
        d.running.store(ASK_AT_ONCE, SeqCst);
        let start = Instant::now();
        assert!(d.step("m", &[file("a.md")], 0).is_empty());
        assert!(d.asked.is_empty(), "waits for a free place");
        d.running.store(0, SeqCst);
        d.step("m", &[file("a.md")], 1);
        assert_eq!(d.asked.len(), 1);
        assert!(start.elapsed() < Duration::from_secs(2));
    }
}
