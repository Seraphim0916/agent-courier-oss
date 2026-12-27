//! Prefer native events. A failed shared stream falls back to polling.
use crate::fs_sec::{node_identity, NodeIdentity};
use anyhow::Result;
use notify::{Config, Event, PollWatcher, RecursiveMode::NonRecursive, Watcher};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::mpsc;

pub struct SelfHealingWatcher {
    watcher: Box<dyn Watcher + Send>,
    polling: bool,
    events: mpsc::Sender<Event>,
    bound: BTreeMap<PathBuf, NodeIdentity>,
}

fn forward(tx: mpsc::Sender<Event>) -> impl FnMut(notify::Result<Event>) + Send + 'static {
    move |event| {
        // The next sweep coalesces any overflow.
        if let Ok(event) = event {
            let _ = tx.try_send(event);
        }
    }
}

impl SelfHealingWatcher {
    pub fn new(events: mpsc::Sender<Event>) -> Result<Self> {
        let native = notify::recommended_watcher(forward(events.clone()))?;
        Ok(Self { watcher: Box::new(native), polling: false, events, bound: BTreeMap::new() })
    }

    fn recover_stream(&mut self) -> notify::Result<()> {
        // FSEvents stops the whole stream before changing a single path.
        // A failed restart invalidates every binding, including earlier ones.
        let config = Config::default().with_poll_interval(Duration::from_secs(1)).with_follow_symlinks(false);
        let mut poll =
            PollWatcher::new(forward(self.events.clone()), config).inspect_err(|_| self.bound.clear())?;
        self.bound.retain(|path, _| poll.watch(path, NonRecursive).is_ok());
        self.watcher = Box::new(poll);
        self.polling = true;
        Ok(())
    }

    fn bind(&mut self, dir: &Path) -> notify::Result<()> {
        match self.watcher.watch(dir, NonRecursive) {
            Err(_) if !self.polling => {
                self.recover_stream()?;
                self.watcher.watch(dir, NonRecursive)
            }
            result => result,
        }
    }

    fn unbind(&mut self, dir: &Path) {
        if self.bound.remove(dir).is_some() && self.watcher.unwatch(dir).is_err() && !self.polling {
            let _ = self.recover_stream();
        }
    }

    pub fn reconcile_directories(&mut self, dirs: &[PathBuf]) -> Vec<PathBuf> {
        self.reconcile_with(dirs, |dir| node_identity(dir).ok())
    }

    pub(crate) fn reconcile_with(
        &mut self,
        dirs: &[PathBuf],
        identify: impl Fn(&Path) -> Option<NodeIdentity>,
    ) -> Vec<PathBuf> {
        let stale: Vec<_> = self.bound.keys().filter(|dir| !dirs.contains(dir)).cloned().collect();
        for dir in stale {
            self.unbind(&dir);
        }
        let mut rebound = Vec::new();
        for dir in dirs {
            let current = identify(dir);
            if self.tracked_inode(dir) == current {
                continue;
            }
            self.unbind(dir);
            if let Some(id) = current {
                if self.bind(dir).is_ok() {
                    self.bound.insert(dir.clone(), id);
                    rebound.push(dir.clone());
                }
            }
        }
        rebound
    }

    pub fn tracked_inode(&self, dir: &PathBuf) -> Option<NodeIdentity> {
        self.bound.get(dir).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stream_failure_rebinds_earlier_directories() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let inbox = tmp.path().canonicalize()?;
        let (tx, mut events) = mpsc::channel(16);
        let mut watches = SelfHealingWatcher::new(tx)?;
        let dirs = std::slice::from_ref(&inbox);
        assert_eq!(watches.reconcile_directories(dirs), dirs);
        watches.recover_stream()?;
        let letter = inbox.join("new.md");
        std::fs::write(&letter, "new")?;
        tokio::time::timeout(Duration::from_secs(4), async {
            while let Some(event) = events.recv().await {
                if event.paths.contains(&letter) {
                    return;
                }
            }
            panic!("watcher closed");
        })
        .await?;
        Ok(())
    }
}
