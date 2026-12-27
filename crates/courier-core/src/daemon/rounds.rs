//! The rounds of the resident daemon. One seat after the other, but a seat that takes long is left behind
//! at its work while the next ones begin. Nothing is cut off: whoever stops a delivery in the middle does
//! not know whether it arrived.

use crate::config::AdapterConfig;
use crate::engine::{current_epoch_ms, CourierEngine};
use anyhow::{bail, Result};
use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;
use tokio::task::JoinSet;
use tokio::time::Instant;

/// How long the others wait for one seat.
const PATIENCE: Duration = Duration::from_secs(2);
/// How long the end of the daemon waits for what is under way. The adapters end by themselves before that.
const END_PATIENCE: Duration = Duration::from_secs(90);

struct Running {
    since: Instant,
    /// Works in the window of an application; there is only one of these.
    window: bool,
    told: bool,
}

struct Done {
    id: String,
    age: u64,
    engine: CourierEngine,
}

#[derive(Default)]
pub(super) struct Rounds {
    /// Seats to look at, in this order, each at most once; `true`: urgent letters only.
    queue: VecDeque<(String, bool)>,
    running: BTreeMap<String, Running>,
    /// Each seat has an engine of its own, with its own connection to the ledger.
    home: BTreeMap<String, CourierEngine>,
    tasks: JoinSet<Done>,
    /// When a letter held back by the send interval may go.
    wakes: BTreeMap<String, i64>,
    /// Counts the configurations. An engine of an older one is not used again.
    age: u64,
    open: bool,
}

impl Rounds {
    /// This seat next.
    pub fn first(&mut self, id: String, urgent_only: bool) {
        let mut urgent_only = urgent_only;
        if let Some(at) = self.queue.iter().position(|(other, _)| *other == id) {
            urgent_only &= self.queue.remove(at).is_some_and(|(_, urgent)| urgent);
        }
        self.queue.push_front((id, urgent_only));
    }

    /// All of `ids`; those that wait already keep their place.
    pub fn all(&mut self, ids: Vec<String>) {
        self.open = true;
        for id in ids {
            match self.queue.iter_mut().find(|(other, _)| *other == id) {
                Some(waiting) => waiting.1 = false,
                None => self.queue.push_back((id, false)),
            }
        }
    }

    pub fn is_running(&self, id: &str) -> bool {
        self.running.contains_key(id)
    }

    pub fn is_idle(&self) -> bool {
        self.running.is_empty()
    }

    /// Begins the next seat unless another one has the turn. `held`: seats that must not begin now.
    pub fn go_on(&mut self, engine: &mut CourierEngine, held: impl Fn(&str) -> bool) {
        loop {
            let mut has_turn = false;
            for (id, run) in &mut self.running {
                if run.since.elapsed() < PATIENCE {
                    has_turn = true;
                } else if !std::mem::replace(&mut run.told, true) {
                    eprintln!("[agent-courier:{id}] takes long; the other seats go on meanwhile");
                }
            }
            if has_turn {
                return;
            }
            let window_taken = self.running.values().any(|run| run.window);
            let next = self.queue.iter().position(|(id, _)| {
                !self.running.contains_key(id) && !held(id) && !(window_taken && works_in_a_window(engine, id))
            });
            let Some((id, urgent_only)) = next.and_then(|at| self.queue.remove(at)) else {
                if std::mem::take(&mut self.open) {
                    engine.finish_round(current_epoch_ms());
                }
                return;
            };
            let own = self.home.remove(&id);
            let mut own = match own.map_or_else(|| engine.for_one_seat(), Ok) {
                Ok(own) => own,
                Err(err) => {
                    eprintln!("[agent-courier:{id}] tick failed: {err:#}");
                    continue;
                }
            };
            self.wakes.remove(&id);
            self.running.insert(
                id.clone(),
                Running { since: Instant::now(), window: works_in_a_window(engine, &id), told: false },
            );
            let age = self.age;
            self.tasks.spawn(async move {
                if let Err(err) = own.tick_with_clock(&id, &current_epoch_ms, urgent_only).await {
                    eprintln!("[agent-courier:{id}] tick failed: {err:#}");
                }
                Done { id, age, engine: own }
            });
        }
    }

    /// Waits for a seat to be through, for ever when none is under way.
    pub async fn next_done(&mut self) -> Result<()> {
        match self.tasks.join_next().await {
            None => std::future::pending().await,
            Some(Err(err)) => bail!("the work for a seat broke off: {err}"),
            Some(Ok(done)) => {
                self.running.remove(&done.id);
                if done.age == self.age {
                    if let Some((id, at)) = done.engine.next_urgent_wake() {
                        self.wakes.insert(id, at);
                    }
                    self.home.insert(done.id, done.engine);
                }
                Ok(())
            }
        }
    }

    /// When the patience with the seat that has the turn ends.
    pub fn patience_ends(&self) -> Option<Instant> {
        self.running.values().filter(|run| !run.told).map(|run| run.since + PATIENCE).min()
    }

    pub fn next_wake(&self) -> Option<(String, i64)> {
        self.wakes.iter().min_by_key(|(_, at)| **at).map(|(id, at)| (id.clone(), *at))
    }

    /// The time for the urgent letters of this seat has come.
    pub fn wake(&mut self, id: String) {
        self.wakes.remove(&id);
        self.first(id, true);
    }

    /// Another configuration: the engines of the old one go.
    pub fn renew(&mut self) {
        self.age += 1;
        self.home.clear();
        self.queue.clear();
        self.wakes.clear();
    }

    /// At the end. A delivery that is cut off would count as uncertain at the next start.
    pub async fn finish(&mut self) {
        let all = async { while self.tasks.join_next().await.is_some() {} };
        if tokio::time::timeout(END_PATIENCE, all).await.is_err() {
            let ids: Vec<&String> = self.running.keys().collect();
            eprintln!("[agent-courier] ended while still at work for {ids:?}");
        }
    }
}

fn works_in_a_window(engine: &CourierEngine, id: &str) -> bool {
    let target = engine.config().target(id);
    target.is_ok_and(|t| matches!(t.adapter, AdapterConfig::GrokDesktop { .. }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn waiting(rounds: &Rounds) -> Vec<(&str, bool)> {
        let queue = rounds.queue.iter();
        queue.map(|(id, urgent)| (id.as_str(), *urgent)).collect()
    }

    #[test]
    fn who_has_news_goes_first_and_nobody_waits_twice() {
        let mut rounds = Rounds::default();
        rounds.all(["small", "middle", "large"].map(String::from).to_vec());
        rounds.first("large".into(), true);
        // It was to be looked at whole; the urgent letter does not make less of it.
        let looked_at = [("large", false), ("small", false), ("middle", false)];
        assert_eq!(waiting(&rounds), looked_at);
        rounds.first("other".into(), true);
        rounds.all(vec!["small".into(), "other".into()]);
        assert_eq!(waiting(&rounds)[0], ("other", false));
        assert_eq!(waiting(&rounds)[1..], looked_at);
    }
}
