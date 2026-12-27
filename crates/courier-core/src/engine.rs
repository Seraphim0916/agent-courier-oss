//! Core coordinator engine tying together scanning, deduplication, pure-ACK suppression,
//! debounced batch freezing, rolling rate limits, deferred confirmation windows,
//! 4-tier delivery evidence, and circuit breaking.

use crate::ack::CompiledPureAckMatcher;
use crate::adapter::build_target_adapter;
use crate::config::{resolve_with_canonical_ancestor, CourierConfig};
use crate::downloads::Downloads;
use crate::ledger::{CourierLedger, TargetHealthSnapshot, UnhaltOutcome};
use crate::scanner::{scan_for_baseline, ScanCache};
use crate::{CourierAdapter, DeliveryStage};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;

pub(super) const RETRY_BACKOFF_STEPS_MS: [i64; 3] = [5_000, 15_000, 60_000];

type Adapters = BTreeMap<String, Arc<dyn CourierAdapter>>;
type ReloadReady = (CompiledPureAckMatcher, Adapters);

/// Summary of a single deterministic evaluation/dispatch tick for one mailbox target.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TickReport {
    pub mailbox_id: String,
    pub scan_unavailable: bool,
    pub auto_recovered_from_progress: bool,
    pub frozen_batch_id: Option<String>,
    pub dispatched_batches: Vec<(String, DeliveryStage)>,
    pub rate_throttled: bool,
    pub min_interval_held: bool,
    pub rate_limit_single_warning_emitted: bool,
    pub circuit_halted: bool,
    /// Alert notice files written this tick (alerts, reminders, resolutions).
    pub alert_files_written: Vec<String>,
    /// Set by `tick_all` when this target's tick returned an error (other targets still ran).
    #[serde(default)]
    pub tick_error: Option<String>,
}

const SESSION_NOT_LOADED_BACKOFF_MS: i64 = 60_000;

/// Prefix the frozen pointer line with the recipient role/controller at send time, so batches
/// frozen before a role was configured still carry it and the 16-hex batch marker is unchanged.
pub fn decorate_pointer_text(pointer: &str, role: Option<&str>, controller: Option<&str>) -> String {
    match (role, controller) {
        (None, None) => pointer.to_string(),
        (Some(r), None) => format!("[courier-recipient role={r}] {pointer}"),
        (None, Some(c)) => format!("[courier-recipient controller={c}] {pointer}"),
        (Some(r), Some(c)) => format!("[courier-recipient role={r} controller={c}] {pointer}"),
    }
}

pub struct CourierEngine {
    config: CourierConfig,
    ledger: CourierLedger,
    ack_matcher: CompiledPureAckMatcher,
    adapters: Adapters,
    urgent_wakes: BTreeMap<String, i64>,
    /// What earlier scans of each inbox already read; in memory only.
    scan_caches: BTreeMap<String, ScanCache>,
    /// Letters listed by iCloud whose contents were asked for.
    downloads: Downloads,
    ticks_since_prune: u64,
    fault_after_alert_write: bool,
    fault_before_transport: bool,
    fault_after_transport: bool,
}

impl CourierEngine {
    /// Open an existing ledger. Each target must have a pin for its resolved inbox before
    /// dispatch. Initialize the ledger and pin targets explicitly before starting delivery.
    pub fn new(config: CourierConfig) -> Result<Self> {
        let (ack_matcher, adapters) = Self::prepare_reload(&config)?;
        let mut ledger = CourierLedger::open_existing(&config.state_dir)?;
        let now_ms = current_epoch_ms();
        for target in &config.targets {
            ledger.ensure_target_row(&target.id, now_ms)?;
        }
        let downloads = Downloads::default();
        Ok(Self::assemble(config, ledger, ack_matcher, adapters, downloads))
    }

    /// Another engine of the same configuration, for the work of one seat beside the others. The
    /// ledger allows several connections, and `try_tick_lock` keeps a seat to one of them.
    pub(crate) fn for_one_seat(&self) -> Result<Self> {
        let ledger = CourierLedger::open_existing(&self.config.state_dir)?;
        Ok(Self::assemble(
            self.config.clone(),
            ledger,
            self.ack_matcher.clone(),
            self.adapters.clone(),
            self.downloads.clone(),
        ))
    }

    fn assemble(
        config: CourierConfig,
        ledger: CourierLedger,
        ack_matcher: CompiledPureAckMatcher,
        adapters: Adapters,
        downloads: Downloads,
    ) -> Self {
        Self {
            config,
            ledger,
            ack_matcher,
            adapters,
            urgent_wakes: BTreeMap::new(),
            scan_caches: BTreeMap::new(),
            downloads,
            ticks_since_prune: 0,
            fault_after_alert_write: false,
            fault_before_transport: false,
            fault_after_transport: false,
        }
    }

    /// Fault injection for crash-consistency tests: stop right after the next alert file is
    /// written and before the ledger records it, as if the process died in between.
    #[doc(hidden)]
    pub fn debug_inject_fault_after_alert_write(&mut self) {
        self.fault_after_alert_write = true;
    }

    /// Stop the next dispatch after reservation, on the selected side of transport.
    #[doc(hidden)]
    pub fn debug_inject_dispatch_fault(&mut self, after_transport: bool) {
        self.fault_before_transport = !after_transport;
        self.fault_after_transport = after_transport;
    }

    /// Override a target's adapter instance (used by deterministic integration tests).
    pub fn set_adapter_override(&mut self, mailbox_id: &str, adapter: Arc<dyn CourierAdapter>) {
        self.adapters.insert(mailbox_id.to_string(), adapter);
    }

    pub fn config(&self) -> &CourierConfig {
        &self.config
    }

    pub fn ledger(&self) -> &CourierLedger {
        &self.ledger
    }

    pub fn ledger_mut(&mut self) -> &mut CourierLedger {
        &mut self.ledger
    }

    fn prepare_reload(new_config: &CourierConfig) -> Result<ReloadReady> {
        new_config.validate()?;
        let new_ack = CompiledPureAckMatcher::compile(&new_config.pure_ack)?;
        let mut new_adapters = BTreeMap::new();
        for target in &new_config.targets {
            let adapter = build_target_adapter(target, new_config)
                .with_context(|| format!("failed building adapter for target '{}'", target.id))?;
            new_adapters.insert(target.id.clone(), adapter);
        }
        Ok((new_ack, new_adapters))
    }

    fn commit_prepared_reload(
        &mut self,
        new_config: CourierConfig,
        (new_ack, new_adapters): ReloadReady,
        now_ms: i64,
    ) -> Result<()> {
        for target in &new_config.targets {
            self.ledger.ensure_target_row(&target.id, now_ms)?;
            let old = self.config.target(&target.id);
            let session_changed = old.is_ok_and(|old| old.session_id != target.session_id);
            if session_changed && !self.ledger.membership_held(&target.id)? {
                self.ledger.clear_session_park(&target.id, now_ms)?;
            }
        }
        self.ack_matcher = new_ack;
        self.adapters = new_adapters;
        self.urgent_wakes.clear();
        self.scan_caches.clear();
        self.config = new_config;
        Ok(())
    }

    fn require_same_state_dir(&self, new_config: &CourierConfig) -> Result<()> {
        let (old, new) = (&self.config.state_dir, &new_config.state_dir);
        if resolve_with_canonical_ancestor(new) != resolve_with_canonical_ancestor(old) {
            bail!("cannot change state_dir while daemon is running ({} -> {})", old.display(), new.display());
        }
        Ok(())
    }

    /// Atomically replace configured targets and adapters (evicting deleted targets cleanly).
    pub fn reload_targets(&mut self, new_config: CourierConfig, now_ms: i64) -> Result<()> {
        self.require_same_state_dir(&new_config)?;
        let ready = Self::prepare_reload(&new_config)?;
        self.commit_prepared_reload(new_config, ready, now_ms)
    }

    /// Pre-validate `new_config`, pin `target_id` if unpinned and strictly empty (or confirm an
    /// existing pin points to the exact same canonical directory without changing it), and take
    /// over `new_config` atomically. Any failure leaves old config, ledger, and targets untouched.
    pub fn adopt_empty_target(&mut self, new_config: CourierConfig, target_id: &str, now_ms: i64) -> Result<()> {
        self.require_same_state_dir(&new_config)?;
        let ready = Self::prepare_reload(&new_config)?;
        let inbox_dir = new_config.target(target_id)?.canonical_inbox()?;
        let inbox_dir_str = inbox_dir.to_str().context("cannot pin an inbox path that is not valid UTF-8")?;
        self.ledger.verify_ledger_file()?;
        match self.ledger.pinned_baseline_directory(target_id)? {
            Some(Some(pinned_dir)) if pinned_dir == inbox_dir_str => {
                self.ledger.check_membership(target_id)?;
            }
            Some(Some(pinned_dir)) => {
                bail!(
                    "target '{target_id}' baseline is pinned to {pinned_dir:?}, configured inbox resolves to {inbox_dir:?}; {}",
                    self.ledger.repin_hint(target_id)
                );
            }
            Some(None) => {
                bail!(
                    "target '{target_id}' has a legacy baseline with no inbox directory identity; {}",
                    self.ledger.repin_hint(target_id)
                );
            }
            None => {
                if self.ledger.has_unsettled_batches(target_id)? {
                    bail!("cannot capture baseline for {target_id}: reconcile unsettled batches first");
                }
                let files = scan_for_baseline(&inbox_dir, new_config.permission_policy, target_id)?;
                if !files.is_empty() || std::fs::read_dir(&inbox_dir)?.next().is_some() {
                    bail!(
                        "non-empty inbox requires offline baseline --target {target_id} --snapshot <path> with the verified filename and SHA-256 set"
                    );
                }
                self.ledger.capture_baseline_for_directory(target_id, &inbox_dir, &files, now_ms, false)?;
            }
        }
        self.commit_prepared_reload(new_config, ready, now_ms)
    }

    /// Run one full scan + pending-confirm check + batch freeze + dispatch cycle across all targets.
    pub async fn tick_all(&mut self, now_ms: i64) -> Result<Vec<TickReport>> {
        self.tick_all_with_clock(&|| now_ms).await
    }

    /// Keep fixed-time callers deterministic. A resident sweep resamples
    /// time after preceding adapters instead of backdating every target.
    pub(crate) async fn tick_all_with_clock(
        &mut self,
        clock: &(dyn Fn() -> i64 + Sync),
    ) -> Result<Vec<TickReport>> {
        let ids: Vec<String> = self.config.targets.iter().map(|t| t.id.clone()).collect();
        self.ledger.verify_ledger_file()?;
        let mut reports = Vec::with_capacity(ids.len());
        for id in ids {
            reports.push(match self.tick_with_clock(&id, clock, false).await {
                Ok(r) => r,
                Err(err) => {
                    eprintln!("[agent-courier:{id}] tick failed: {err:#}");
                    TickReport { mailbox_id: id, tick_error: Some(format!("{err:#}")), ..Default::default() }
                }
            });
        }
        self.finish_round(clock());
        Ok(reports)
    }

    /// Housekeeping after a round over all targets.
    pub(crate) fn finish_round(&mut self, now_ms: i64) {
        self.ticks_since_prune = self.ticks_since_prune.saturating_add(1);
        if self.ticks_since_prune >= 60 {
            self.ticks_since_prune = 0;
            let _ = self.ledger.prune_expired_history(now_ms, self.config.rate_limit_window_secs);
        }
    }

    /// Run one deterministic evaluation, deferred start-confirmation recheck, and delivery tick,
    /// then evaluate operator alerts on every path (including halted and scan-unavailable).
    pub async fn tick_target(&mut self, mailbox_id: &str, now_ms: i64) -> Result<TickReport> {
        self.tick_with_clock(mailbox_id, &|| now_ms, false).await
    }

    pub(crate) fn next_urgent_wake(&self) -> Option<(String, i64)> {
        self.urgent_wakes.iter().min_by_key(|(_, t)| **t).map(|(id, t)| (id.clone(), *t))
    }

    pub(crate) async fn tick_with_clock(
        &mut self,
        mailbox_id: &str,
        clock: &(dyn Fn() -> i64 + Sync),
        urgent_only: bool,
    ) -> Result<TickReport> {
        // A failed tick must not leave an overdue wake in the daemon's queue.
        let wake = self.urgent_wakes.remove(mailbox_id);
        let now_ms = clock();
        // The daemon already holds its instance lock. Public engine users
        // also need ownership across adapter awaits: a live reservation is
        // not a crashed one. A competing tick never waits or probes.
        self.ledger.verify_ledger_file()?;
        crate::fs_sec::validate_safe_id(mailbox_id)?;
        let target = self.config.target(mailbox_id)?.clone();
        self.ledger.check_membership(mailbox_id)?;
        let Some(_owner) = try_tick_lock(&self.config.state_dir, mailbox_id)? else {
            // A competing owner must not consume a scheduled urgent wake.
            if let Some(at) = wake {
                self.urgent_wakes.insert(mailbox_id.to_owned(), at.max(now_ms.saturating_add(50)));
            }
            return Ok(TickReport { mailbox_id: mailbox_id.to_owned(), ..Default::default() });
        };
        let inner = self.tick_target_inner(&target, clock, urgent_only).await;
        // Preserve normal alert handling on delivery errors, but never replay
        // a staged notice after an independent writer invalidated this owner.
        self.ledger.check_membership(mailbox_id)?;
        let alerts = self.evaluate_alerts(&target, now_ms);
        let mut report = inner?;
        if !report.circuit_halted && !report.scan_unavailable {
            match self.ledger.urgent_retry_at(mailbox_id, now_ms, &self.config) {
                Ok(Some(deadline)) => {
                    self.urgent_wakes.insert(mailbox_id.to_owned(), deadline);
                }
                Ok(None) => {}
                Err(e) => eprintln!("[agent-courier:{mailbox_id}] urgent timer unavailable: {e:#}"),
            }
        }
        match alerts {
            Ok(written) => report.alert_files_written = written,
            Err(err) => eprintln!("[agent-courier:{mailbox_id}] alert evaluation failed: {err:#}"),
        }
        Ok(report)
    }

    pub fn status_snapshots(&self, now_ms: i64) -> Result<Vec<TargetHealthSnapshot>> {
        self.ledger.all_target_snapshots(
            now_ms,
            self.config.rate_limit_window_secs,
            self.config.rate_limit_max_sends,
        )
    }

    pub fn manual_unhalt(&mut self, mailbox_id: &str, dry_run: bool, now_ms: i64) -> Result<UnhaltOutcome> {
        self.ledger.manual_unhalt(mailbox_id, dry_run, now_ms)
    }
}

mod alerts;
mod tick;

struct TickLock(std::fs::File);

impl Drop for TickLock {
    fn drop(&mut self) {
        // A concurrent fork may retain the open file description until exec.
        // Release ownership at the end of this tick, even on cancellation.
        let _ = self.0.unlock();
    }
}

fn try_tick_lock(state: &std::path::Path, mailbox: &str) -> Result<Option<TickLock>> {
    use std::fs::{OpenOptions, TryLockError};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let dir = std::fs::symlink_metadata(state)?;
    if !dir.is_dir() {
        bail!("invalid tick lock directory");
    }
    let mut opts = OpenOptions::new();
    opts.create(true).truncate(false).read(true).write(true);
    opts.mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = opts.open(state.join(format!("tick-{mailbox}.lock")))?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        bail!("invalid tick lock");
    }
    if meta.nlink() != 1 || meta.uid() != dir.uid() || meta.mode() & 0o077 != 0 {
        bail!("tick lock must be a private, single-link file owned by the state directory owner");
    }
    match file.try_lock() {
        Ok(()) => Ok(Some(TickLock(file))),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(err)) => Err(err.into()),
    }
}

pub fn current_epoch_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as i64
}

#[cfg(test)]
mod missing_letters;
#[cfg(test)]
mod urgent_timer;
