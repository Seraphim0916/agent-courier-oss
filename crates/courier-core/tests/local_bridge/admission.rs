use super::*;
use courier_core::adapter::local_bridge::LocalBridgeAdapter;

/// What the peer answers, and what it was asked.
#[derive(Default)]
struct Peer {
    outcome: &'static str,
    check: &'static str,
    sent: Vec<String>,
    checks: usize,
}

struct Rig {
    bench: Bench,
    peer: Arc<Mutex<Peer>>,
    origin: i64,
}

impl Rig {
    fn new(spacing: u64, cap: usize) -> Self {
        let home = short_tempdir();
        let socket = home.path().join("b");
        let peer = Arc::new(Mutex::new(Peer::default()));
        let state = peer.clone();
        bridge_peer(&socket, move |request| {
            assert_eq!(request["mailbox_id"], "box");
            assert_eq!(request["target_session"], SESSION);
            let mut peer = state.lock().unwrap();
            if request["action"] == "deliver" {
                let name = request["files"][0]["name"].as_str().unwrap();
                peer.sent.push(name.into());
                return json!({"ok":true, "status":peer.outcome, "evidence":"synthetic", "turn_id":null});
            }
            peer.checks += 1;
            let id = request["batch_id"].as_str().unwrap();
            let marker = match peer.check {
                "full" => Some(id),
                "prefix" => Some(&id[..16]),
                _ => None,
            };
            let modal = peer.check == "modal";
            let note = if modal { "waiting_on_user: synthetic" } else { "delivery receipt" };
            json!({"ok":true, "started":marker.is_some(), "external_progress_marker":marker, "evidence":note})
        });
        let bench = Bench::real(home, local_bridge(&socket), |config| {
            config.min_send_interval_ms = spacing;
            config.revision_hold_secs = 0;
            config.rate_limit_max_sends = cap;
            config.confirm_grace_secs = 60;
        });
        let origin = current_epoch_ms();
        Self { bench, peer, origin }
    }

    async fn tick(&mut self, after: i64, outcome: &'static str, check: &'static str) -> TickReport {
        self.peer.lock().unwrap().outcome = outcome;
        self.peer.lock().unwrap().check = check;
        self.bench.tick(self.origin + after).await
    }

    fn sent(&self) -> Vec<String> {
        self.peer.lock().unwrap().sent.clone()
    }

    fn checks(&self) -> usize {
        self.peer.lock().unwrap().checks
    }

    /// Sends charged to the limit, and letters in the queue.
    fn counts(&self) -> (i64, i64) {
        let count = |rows| self.bench.cell(&format!("SELECT COUNT(*) FROM {rows}"));
        (count("rate_events"), count("batches WHERE stage='queued'"))
    }

    async fn queue_four(&mut self) {
        let names = ["TASK-a.md", "TASK-b.md", "RULING-first.md", "URGENT-second.md"];
        for (i, name) in names.into_iter().enumerate() {
            self.bench.letter(name, "arrival");
            self.tick(i as i64 * 10, "session_busy", "").await;
        }
        self.bench.letter("URGENT-second.md", "latest");
        self.tick(500, "session_busy", "").await;
        assert_eq!(self.sent(), ["TASK-a.md"]);
        assert_eq!(self.counts(), (0, 4));
        self.bench.restart();
    }
}

/// Neither a start in the answer itself nor one a check finds at once opens a second slot.
#[tokio::test]
async fn an_immediate_start_does_not_open_another_slot() {
    for outcome in ["verified_started", "transport_accepted", "queued"] {
        let mut r = Rig::new(0, 64);
        r.queue_four().await;
        let order = ["TASK-a.md", "RULING-first.md", "URGENT-second.md", "TASK-a.md", "TASK-b.md"];
        for n in 1..=4 {
            let sent = r.tick(4_999 + n, outcome, "full").await.dispatched_batches;
            assert_eq!(r.sent(), order[..=n as usize]);
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].1, DeliveryStage::VerifiedStarted);
            assert_eq!(r.counts(), (n, 4 - n));
            let checks = if outcome == "verified_started" { 0 } else { n as usize };
            assert_eq!(r.checks(), checks, "{outcome}");
            r.bench.restart();
        }
        assert!(r.tick(6_000, outcome, "full").await.dispatched_batches.is_empty());
        assert_eq!(r.sent(), order);
    }
}

#[tokio::test]
async fn pending_confirmation_releases_only_one_fresh_slot() {
    let mut r = Rig::new(0, 64);
    r.bench.letter("TASK-initial.md", "pending");
    r.tick(0, "transport_accepted", "").await;
    let arrivals = ["TASK-x.md", "URGENT-u.md", "RULING-r.md"];
    for (i, name) in arrivals.into_iter().enumerate() {
        r.bench.letter(name, "arrival");
        r.tick(10 + i as i64, "verified_started", "prefix").await;
    }
    assert_eq!(r.sent().len(), 1);
    assert_eq!(r.counts(), (1, 3));
    r.bench.restart();
    let report = r.tick(5_000, "transport_accepted", "full").await;
    assert_eq!(r.sent(), ["TASK-initial.md", "URGENT-u.md"]);
    assert_eq!(r.counts(), (2, 2));
    assert_eq!(report.dispatched_batches.len(), 2);
    assert_eq!(r.checks(), 6);
}

#[tokio::test]
async fn positive_spacing_and_rate_stay_binding() {
    let mut r = Rig::new(3_000, 2);
    r.queue_four().await;
    r.tick(5_000, "queued", "full").await;
    r.tick(7_999, "verified_started", "full").await;
    assert_eq!(r.counts(), (1, 3));
    r.tick(8_000, "verified_started", "full").await;
    let full = r.tick(11_000, "verified_started", "full").await;
    assert!(full.rate_throttled);
    assert_eq!(r.counts(), (2, 2));
    let order = ["TASK-a.md", "RULING-first.md", "URGENT-second.md"];
    assert_eq!(r.sent(), order);
}

#[tokio::test]
async fn negative_preflight_keeps_backoff_and_never_charges() {
    let mut r = Rig::new(0, 64);
    r.queue_four().await;
    r.tick(5_000, "session_waiting_on_user", "").await;
    assert_eq!(r.counts(), (0, 4));
    let before = r.sent();
    r.tick(9_999, "verified_started", "full").await;
    assert_eq!(r.sent(), before);
    assert_eq!(r.counts().0, 0);
}

#[tokio::test]
async fn unconfirmed_modal_keeps_authority_with_first_attempt() {
    let mut r = Rig::new(0, 64);
    r.queue_four().await;
    r.tick(5_000, "transport_accepted", "").await;
    r.bench.restart();
    let waiting = r.tick(65_000, "verified_started", "modal").await;
    assert!(!waiting.circuit_halted);
    assert_eq!((r.counts(), r.sent().len()), ((1, 3), 2));
    r.bench.restart();
    let expired = r.tick(125_001, "verified_started", "prefix").await;
    assert!(expired.circuit_halted);
    r.tick(140_000, "verified_started", "full").await;
    assert_eq!((r.counts(), r.sent().len()), ((1, 3), 2));
}

#[tokio::test]
async fn contradictory_delivery_is_uncertain_and_discards_the_untrusted_turn() {
    use AdapterOutcomeKind::*;
    for (ok, status, expected) in [
        (false, "verified_started", DeliveryUncertain),
        (false, "transport_accepted", DeliveryUncertain),
        (false, "queued", DeliveryUncertain),
        (false, "proven_not_sent", ProvenNotSent),
        (false, "delivery_uncertain", DeliveryUncertain),
        (true, "session_busy", SessionBusy),
        (true, "session_waiting_on_user", SessionWaitingOnUser),
        (true, "verified_started", VerifiedStarted),
        (true, "transport_accepted", TransportAccepted),
        (true, "queued", Queued),
    ] {
        let tmp = short_tempdir();
        let socket = tmp.path().join("b");
        bridge_peer(&socket, move |request| {
            assert_eq!(request["action"], "deliver");
            json!({"ok":ok, "status":status, "turn_id":"turn-1", "evidence":"synthetic"})
        });
        let bridge = LocalBridgeAdapter::new(socket, 3_000);
        let outcome = bridge.deliver(&deliver_request(SESSION)).await.unwrap();
        assert_eq!(outcome.kind, expected, "{ok} {status}");
        if ["verified_started", "transport_accepted", "queued"].contains(&status) && !ok {
            assert_eq!(outcome.turn_id, None, "{status}");
        }
    }
}

/// The peer would confirm any check, so a second look at the contradiction would show.
#[tokio::test]
async fn no_check_retry_or_urgent_follow_up_after_a_contradictory_send_even_on_reopen() {
    for status in ["verified_started", "transport_accepted", "queued"] {
        let home = short_tempdir();
        let socket = home.path().join("b");
        let actions = Arc::new(Mutex::new(Vec::new()));
        let seen = actions.clone();
        bridge_peer(&socket, move |request| {
            seen.lock().unwrap().push(request["action"].clone());
            if request["action"] == "deliver" {
                json!({"ok":false, "status":status, "turn_id":"turn-1", "evidence":"synthetic"})
            } else {
                json!({"ok":true, "started":true, "external_progress_marker":request["batch_id"]})
            }
        });
        let mut b = Bench::real(home, local_bridge(&socket), |config| config.confirm_grace_secs = 60);
        let now = current_epoch_ms();
        b.letter("TASK-first.md", "work");
        let first = b.tick(now).await;
        assert!(first.circuit_halted, "{status}: {first:?}");
        assert_eq!(first.dispatched_batches.len(), 1);
        let stage = first.dispatched_batches[0].1;
        assert_eq!(stage, DeliveryStage::DeliveryUncertain);
        b.letter("URGENT-next.md", "work");
        b.restart();
        for delay in [1_000, 70_000, 3_700_000] {
            let report = b.tick(now + delay).await;
            assert!(report.circuit_halted && report.dispatched_batches.is_empty());
        }
        assert!(b.manual_hold());
        let snap = b.snap(now + 3_700_000);
        assert!(snap.halted);
        assert_eq!((snap.pending_confirm_batches, snap.queued_batches), (0, 1));
        assert_eq!(*actions.lock().unwrap(), ["deliver"]);
    }
}
