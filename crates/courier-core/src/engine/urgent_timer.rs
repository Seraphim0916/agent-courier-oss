//! Fake recipients and a manual clock. No service, socket or transport.
use crate::{
    capture_baseline, current_epoch_ms, AdapterDeliverOutcome, AdapterOutcomeKind, CheckStartedRequest,
    CourierAdapter, CourierConfig, CourierEngine, DeliverRequest, StartedEvidence,
};
use anyhow::Result;
use async_trait::async_trait;
use sha2::{Digest, Sha256};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicI64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

struct Fixture {
    root: TempDir,
    now: AtomicI64,
    mode: Mutex<AdapterOutcomeKind>,
    deliveries: Mutex<Vec<(String, i64, String)>>,
}

#[async_trait]
impl CourierAdapter for Fixture {
    fn adapter_kind(&self) -> &'static str {
        "inert"
    }

    async fn deliver(&self, r: &DeliverRequest) -> Result<AdapterDeliverOutcome> {
        if r.mailbox_id == "slow" {
            self.now.fetch_add(4200, SeqCst);
        } else {
            self.deliveries.lock().unwrap().push((
                r.files[0].name.clone(),
                self.now.load(SeqCst),
                r.files[0].sha256.clone(),
            ));
        }
        Ok(AdapterDeliverOutcome {
            kind: self.mode.lock().unwrap().clone(),
            turn_id: Some(r.batch_id.clone()),
            evidence: "fixture".into(),
        })
    }

    async fn check_started(&self, _: &CheckStartedRequest) -> Result<StartedEvidence> {
        Ok(StartedEvidence { started: false, external_progress_marker: None, evidence: "no witness".into() })
    }
}

impl Fixture {
    fn new() -> Result<(CourierEngine, Arc<Self>, i64)> {
        let now = current_epoch_ms();
        let f = Arc::new(Self {
            root: tempfile::tempdir()?,
            now: AtomicI64::new(now),
            mode: Mutex::new(AdapterOutcomeKind::VerifiedStarted),
            deliveries: Mutex::new(Vec::new()),
        });
        let state = f.root.path().join("state");
        let mut text = format!("state_dir = {state:?}\nrate_limit_max_sends = 180\n");
        for (i, id) in ["slow", "box"].iter().enumerate() {
            let inbox_dir = f.root.path().join(id);
            fs::create_dir(&inbox_dir)?;
            text += &format!(
                "[[targets]]\nid = \"{id}\"\ninbox_dir = {inbox_dir:?}\n\
                 session_id = \"00000000-0000-4000-8000-00000000001{i}\"\n\
                 [targets.adapter]\ntype = \"local_bridge\"\ntimeout_ms = 1000\n"
            );
        }
        let p = f.root.path().join("cfg.toml");
        fs::write(&p, text)?;
        let cfg = CourierConfig::load_from_path(&p)?;
        for target in &cfg.targets {
            capture_baseline(&p, &target.id)?;
        }
        let mut e = CourierEngine::new(cfg)?;
        for id in ["slow", "box"] {
            e.set_adapter_override(id, f.clone());
        }
        Ok((e, f, now))
    }

    fn put(&self, name: &str, body: &str) -> Result<()> {
        let path = self.root.path().join(name);
        fs::write(&path, body)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o644))?;
        Ok(())
    }
}

#[tokio::test]
async fn prior_slow_target_cannot_shorten_spacing_and_due_scan_sees_latest() -> Result<()> {
    let (mut e, f, t) = Fixture::new()?;
    let now = || f.now.load(SeqCst);
    f.put("slow/TASK-first.md", "work")?;
    f.put("box/URGENT-later.md", "v1")?;
    e.tick_all_with_clock(&now).await?;
    f.put("box/URGENT-later.md", "v2")?;
    f.now.store(t + 5100, SeqCst);
    e.tick_all_with_clock(&now).await?;
    assert_eq!(e.next_urgent_wake(), Some(("box".into(), t + 7200)));
    f.put("box/URGENT-later.md", "v3")?;
    f.now.store(t + 7199, SeqCst);
    e.tick_with_clock("box", &now, true).await?;
    assert_eq!(f.deliveries.lock().unwrap().len(), 1);
    f.now.store(t + 7200, SeqCst);
    e.tick_with_clock("box", &now, true).await?;
    assert_eq!(e.next_urgent_wake(), None);
    let sent = f.deliveries.lock().unwrap();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert_eq!(sent[1].1 - sent[0].1, 3000);
    assert_eq!(sent[1].2, format!("{:x}", Sha256::digest("v3")));
    Ok(())
}

#[tokio::test]
async fn no_extra_ordinary_send_if_timer_is_stale() -> Result<()> {
    let (mut e, f, t) = Fixture::new()?;
    f.put("box/RULING-clock.md", "v1")?;
    e.tick_target("box", t).await?;
    f.put("box/TASK-ordinary.md", "ordinary")?;
    e.tick_target("box", t + 300).await?;
    assert_eq!(e.next_urgent_wake(), None);
    f.put("box/RULING-clock.md", "v2")?;
    e.tick_target("box", t + 800).await?;
    assert_eq!(e.next_urgent_wake(), Some(("box".into(), t + 3000)));
    f.put("box/RULING-clock.md", "v1")?;
    e.tick_with_clock("box", &|| t + 3000, true).await?;
    assert_eq!(e.next_urgent_wake(), None);
    assert_eq!(f.deliveries.lock().unwrap().len(), 1);
    e.tick_target("box", t + 60_000).await?;
    assert_eq!(f.deliveries.lock().unwrap()[1].0, "TASK-ordinary.md");
    Ok(())
}

#[tokio::test]
async fn retry_clock_cannot_be_advanced_or_escape_unverified_start() -> Result<()> {
    let (mut e, f, t) = Fixture::new()?;
    *f.mode.lock().unwrap() = AdapterOutcomeKind::SessionBusy;
    f.put("box/URGENT-work.md", "v1")?;
    e.tick_target("box", t).await?;
    assert_eq!(e.next_urgent_wake(), Some(("box".into(), t + 5000)));
    *f.mode.lock().unwrap() = AdapterOutcomeKind::TransportAccepted;
    f.put("box/URGENT-work.md", "v2")?;
    e.tick_with_clock("box", &|| t + 4999, true).await?;
    assert_eq!(f.deliveries.lock().unwrap().len(), 1);
    e.tick_with_clock("box", &|| t + 5000, true).await?;
    f.put("box/RULING-other.md", "sibling")?;
    e.tick_target("box", t + 5300).await?;
    assert_eq!(e.next_urgent_wake(), None);
    assert_eq!(f.deliveries.lock().unwrap().len(), 2);
    Ok(())
}

#[tokio::test]
async fn cap_releases_at_nth_newest_expiry_after_reduction() -> Result<()> {
    let (mut e, f, t) = Fixture::new()?;
    let db = rusqlite::Connection::open(e.config().ledger_db_path())?;
    for i in 0..182 {
        db.execute(
            "INSERT INTO rate_events(mailbox_id,batch_id,sent_at_ms) VALUES ('box',?1,?2)",
            rusqlite::params![format!("synthetic-{i}"), t - 3_600_000 + 4000 + i * 1000],
        )?;
    }
    drop(db);
    f.put("box/URGENT-cap.md", "work")?;
    assert!(e.tick_target("box", t).await?.rate_throttled);
    assert_eq!(e.next_urgent_wake(), Some(("box".into(), t + 6000)));
    e.tick_with_clock("box", &|| t + 5999, true).await?;
    assert_eq!(f.deliveries.lock().unwrap().len(), 0);
    e.tick_with_clock("box", &|| t + 6000, true).await?;
    assert_eq!(f.deliveries.lock().unwrap().len(), 1);
    assert_eq!(e.next_urgent_wake(), None);
    Ok(())
}

async fn held_wake() -> Result<(CourierEngine, Arc<Fixture>, i64)> {
    let (mut e, f, t) = Fixture::new()?;
    f.put("box/URGENT-held.md", "v1")?;
    e.tick_target("box", t).await?;
    f.put("box/URGENT-held.md", "v2")?;
    e.tick_target("box", t + 1).await?;
    assert_eq!(e.next_urgent_wake(), Some(("box".into(), t + 3000)));
    Ok((e, f, t))
}

#[tokio::test]
async fn a_failed_tick_leaves_no_due_wake_behind() -> Result<()> {
    let (mut e, _fixture, t) = held_wake().await?;
    let ledger = e.config().ledger_db_path();
    fs::rename(&ledger, ledger.with_extension("away"))?;
    assert!(e.tick_with_clock("box", &|| t + 3000, true).await.is_err());
    assert_eq!(e.next_urgent_wake(), None);
    Ok(())
}

#[tokio::test]
async fn a_live_owner_excludes_a_tick_but_an_inherited_descriptor_does_not() -> Result<()> {
    let (mut e, f, t) = held_wake().await?;
    let now = || t + 3000;
    let owner = super::try_tick_lock(&e.config().state_dir, "box")?.unwrap();
    e.tick_with_clock("box", &|| t + 100, true).await?;
    assert_eq!(e.next_urgent_wake(), Some(("box".into(), t + 3000)));
    // Model a descriptor inherited between fork and exec.
    let _inherited = owner.0.try_clone()?;
    e.tick_with_clock("box", &now, true).await?;
    assert_eq!(f.deliveries.lock().unwrap().len(), 1);
    assert_eq!(e.next_urgent_wake(), Some(("box".into(), t + 3050)));
    drop(owner);
    e.tick_with_clock("box", &now, true).await?;
    assert_eq!(f.deliveries.lock().unwrap().len(), 2);
    assert_eq!(e.next_urgent_wake(), None);
    Ok(())
}
