//! Every reader of the instance registry that lists an instance or picks one to contact
//! goes through the gate's trust ([`InstanceState::is_trusted`]): once the enrolled set is
//! stale past `enroll_stale_ms`, an enrolled id is neither discoverable nor sent catalog
//! traffic, while statically trusted ids stay visible; a successful re-read brings it back
//! without re-registering. With no stale bound nothing changes.

use super::*;
use crate::services::catalog_peer::{advert_from, candidates_in, peer_endpoint_in};
use enroll::EnrollStore as _;
use registry::RuntimeKind;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

/// Dynamically enrolled.
const K: &str = "ni-trust-filter-enrolled-k";
/// On the static allowlist.
const L: &str = "ni-trust-filter-static-l";
/// This server's own catalog peer id (never a candidate).
const SELF: &str = "ni-trust-filter-self";
const STALE_MS: i64 = 60_000;
/// Longer than the freshness window, so a registration outlives it.
const LEASE_MS: i64 = 180_000;

struct Fixture {
    s: InstanceState,
    clock: Arc<AtomicI64>,
    book: Arc<enroll::MemEnroll>,
}

impl Fixture {
    fn new(trust: gate::Trust, enroll: bool, stale_ms: Option<i64>) -> Self {
        let mut g = Gate::new(trust, "noetl", 120_000);
        g.enroll = enroll;
        let mut s = InstanceState::new(g, Registry::new(LEASE_MS, 100), Board::new(30_000));
        let clock = Arc::new(AtomicI64::new(1_700_000_000_000));
        let c = clock.clone();
        s.clock = Arc::new(move || c.load(Ordering::SeqCst));
        let book = Arc::new(enroll::MemEnroll::default());
        if enroll {
            s.enrollments = Some(book.clone());
        }
        s.enroll_stale_ms = stale_ms;
        Fixture { s, clock, book }
    }

    fn advance(&self, ms: i64) {
        self.clock.fetch_add(ms, Ordering::SeqCst);
    }

    /// Register (or renew) `id` as a distributed catalog peer with an endpoint and an advert.
    fn register(&self, id: &str) {
        self.register_at(id, &format!("http://{id}.example:8082/"));
    }

    /// [`Self::register`] at a given endpoint.
    fn register_at(&self, id: &str, endpoint: &str) {
        let mut c = registry::tests::caps(RuntimeKind::Distributed);
        c.endpoint = Some(endpoint.to_string());
        c.catalog = Some(advert_from(&[("a/b".to_string(), 1, None)], 1));
        self.s
            .registry
            .lock()
            .unwrap()
            .upsert(id, "pk", c, self.s.now())
            .unwrap();
    }

    fn discovered(&self, q: &Query) -> Vec<String> {
        let v = discovery(&self.s, q);
        let ids: Vec<String> = v["instances"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["instance_id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(v["count"], ids.len(), "{v}");
        ids
    }

    fn candidates(&self) -> Vec<String> {
        candidates_in(&self.s, SELF)
            .into_iter()
            .map(|(id, ..)| id)
            .collect()
    }

    /// `id` is visible on every path: discovery, the admin listing's `include_stale` form,
    /// the catalog peer endpoint and the probe candidates.
    fn assert_visible(&self, id: &str, when: &str) {
        assert!(
            self.discovered(&Query::default()).contains(&id.to_string()),
            "{id} discoverable {when}"
        );
        let all = Query {
            include_stale: true,
            ..Default::default()
        };
        assert!(
            self.discovered(&all).contains(&id.to_string()),
            "{id} listed {when}"
        );
        let (ep, aud) = peer_endpoint_in(&self.s, id)
            .unwrap_or_else(|e| panic!("peer_endpoint({id}) {when}: {e}"));
        assert_eq!(ep, format!("http://{id}.example:8082"));
        assert_eq!(aud, "noetl");
        assert!(
            self.candidates().contains(&id.to_string()),
            "{id} a catalog candidate {when}"
        );
    }

    fn assert_hidden(&self, id: &str, when: &str) {
        let all = Query {
            include_stale: true,
            ..Default::default()
        };
        assert!(
            !self.discovered(&Query::default()).contains(&id.to_string()),
            "{id} not discoverable {when}"
        );
        assert!(
            !self.discovered(&all).contains(&id.to_string()),
            "{id} not listed {when}"
        );
        let e = peer_endpoint_in(&self.s, id)
            .expect_err("no catalog endpoint for an untrusted peer")
            .to_string();
        assert!(e.contains("not trusted"), "{when}: {e}");
        assert!(
            !self.candidates().contains(&id.to_string()),
            "{id} not a catalog candidate {when}"
        );
    }
}

#[tokio::test]
async fn a_stale_enrolled_set_hides_enrolled_peers_from_discovery_and_catalog_traffic() {
    let f = Fixture::new(
        gate::Trust::Allowlist([L.to_string()].into()),
        true,
        Some(STALE_MS),
    );
    f.book
        .add(
            &enroll::Enrolled {
                instance_id: K.into(),
                label: "edge-k".into(),
                enrolled_ms: f.s.now(),
            },
            f.s.now(),
        )
        .await
        .unwrap();
    assert_eq!(f.s.reconcile_enrolled().await.unwrap(), 1);
    f.register(K);
    f.register(L);
    f.register(SELF);
    f.assert_visible(K, "while the enrolled set is fresh");
    f.assert_visible(L, "while the enrolled set is fresh");
    assert!(!f.candidates().contains(&SELF.to_string()), "never itself");

    // Past the freshness deadline with no successful read of the set. Both leases are still
    // live (renewed), so only trust separates them.
    f.advance(STALE_MS + 1);
    f.register(K);
    f.register(L);
    f.assert_hidden(K, "with the enrolled set stale");
    f.assert_visible(L, "with the enrolled set stale (static trust)");
    assert_eq!(f.candidates(), vec![L.to_string()]);
    assert!(
        f.s.registry.lock().unwrap().is_live(K, f.s.now()),
        "the registration is kept, not purged"
    );
    assert!(f.s.push_target(K).is_none());

    // A successful read (the store still has K) restores it without re-registering.
    assert_eq!(f.s.reconcile_enrolled().await.unwrap(), 1);
    f.assert_visible(K, "after a successful reconcile");
    f.assert_visible(L, "after a successful reconcile");
}

/// No stale bound (one process, memory store): enrolled ids never go stale, so nothing is
/// filtered however long it has been since the last read.
#[tokio::test]
async fn without_a_stale_bound_enrolled_peers_stay_visible() {
    let f = Fixture::new(gate::Trust::Allowlist([L.to_string()].into()), true, None);
    f.s.gate.enroll_id(K);
    f.register(K);
    f.register(L);
    for _ in 0..5 {
        f.advance(STALE_MS * 2);
        f.register(K);
        f.register(L);
    }
    f.assert_visible(K, "with no stale bound");
    f.assert_visible(L, "with no stale bound");
}

/// Enrollment off: `open` trust and the static allowlist behave as before.
#[tokio::test]
async fn with_enrollment_off_static_and_open_trust_are_unchanged() {
    let open = Fixture::new(gate::Trust::Open, false, None);
    open.register(K);
    open.advance(STALE_MS * 2);
    open.register(K);
    open.assert_visible(K, "under open trust");

    let listed = Fixture::new(gate::Trust::Allowlist([L.to_string()].into()), false, None);
    listed.register(L);
    listed.advance(STALE_MS * 2);
    listed.register(L);
    listed.assert_visible(L, "on the static allowlist");
}

// ---------------------------------------------------------------------------
// The probe loop re-checks trust before every request
// ---------------------------------------------------------------------------

/// Probed first (registered last, so freshest).
const A: &str = "ni-trust-filter-peer-a";
/// Probed second.
const B: &str = "ni-trust-filter-peer-b";

/// A catalog peer listener. Every resolve request bumps `hits` and signals `got`; when
/// `hold` is set the reply (a 404) waits for it, so the prober is parked on this peer.
async fn peer_listener(hold: Option<Arc<Notify>>) -> (String, Arc<AtomicUsize>, Arc<Notify>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let got = Arc::new(Notify::new());
    let (h, g) = (hits.clone(), got.clone());
    let app = Router::new().route(
        "/api/catalog/peer/resolve",
        post(move || {
            let (h, g, hold) = (h.clone(), g.clone(), hold.clone());
            async move {
                h.fetch_add(1, Ordering::SeqCst);
                // `notify_one` keeps a permit, so the test sees this however it is scheduled.
                g.notify_one();
                if let Some(hold) = hold {
                    hold.notified().await;
                }
                (StatusCode::NOT_FOUND, Json(json!({ "error": "not held" })))
            }
        }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (base, hits, got)
}

#[derive(Clone, Copy, Debug)]
enum WhileAIsHeld {
    Nothing,
    EnrolledSetGoesStale,
    BIsRevoked,
}

/// Two enrolled peers, A probed before B, both bloom-maybe for `a/b`. A's reply is held
/// until `during` has happened; returns how many requests B received.
async fn probe_with_a_held(during: WhileAIsHeld) -> usize {
    let f = Fixture::new(
        gate::Trust::Allowlist(Default::default()),
        true,
        Some(STALE_MS),
    );
    for id in [A, B] {
        f.book
            .add(
                &enroll::Enrolled {
                    instance_id: id.into(),
                    label: id.into(),
                    enrolled_ms: f.s.now(),
                },
                f.s.now(),
            )
            .await
            .unwrap();
    }
    assert_eq!(f.s.reconcile_enrolled().await.unwrap(), 2);

    let release_a = Arc::new(Notify::new());
    let (ep_a, hits_a, got_a) = peer_listener(Some(release_a.clone())).await;
    let (ep_b, hits_b, _) = peer_listener(None).await;
    f.register_at(B, &ep_b);
    f.advance(1);
    f.register_at(A, &ep_a);
    assert_eq!(
        f.candidates(),
        vec![A.to_string(), B.to_string()],
        "A first"
    );

    let rt = crate::services::catalog_peer::PeerRuntime::for_test(f.s.clone());
    let r = noetl_orchestrate_core::catalog::PlaybookRef::parse("a/b").unwrap();
    let (res, ()) = tokio::join!(rt.probe(&r), async {
        got_a.notified().await;
        assert_eq!(
            hits_b.load(Ordering::SeqCst),
            0,
            "B is not asked while A is"
        );
        match during {
            WhileAIsHeld::Nothing => {}
            // Past the deadline with no successful reconcile; leases are still live.
            WhileAIsHeld::EnrolledSetGoesStale => f.advance(STALE_MS + 1),
            WhileAIsHeld::BIsRevoked => assert!(f.s.gate.revoke_id(B)),
        }
        release_a.notify_one();
    });
    let e = res.expect_err("neither peer holds it").to_string();
    assert_eq!(hits_a.load(Ordering::SeqCst), 1, "{during:?}: A asked once");
    let b = hits_b.load(Ordering::SeqCst);
    let queried = if b == 0 { "1 queried" } else { "2 queried" };
    assert!(e.contains(queried), "{during:?}: {e}");
    b
}

#[tokio::test]
async fn the_probe_still_asks_the_next_peer_when_nothing_changes() {
    assert_eq!(probe_with_a_held(WhileAIsHeld::Nothing).await, 1);
}

#[tokio::test]
async fn a_peer_whose_enrolled_set_goes_stale_mid_probe_gets_no_request() {
    assert_eq!(
        probe_with_a_held(WhileAIsHeld::EnrolledSetGoesStale).await,
        0
    );
}

#[tokio::test]
async fn a_peer_revoked_mid_probe_gets_no_request() {
    assert_eq!(probe_with_a_held(WhileAIsHeld::BIsRevoked).await, 0);
}

// ---------------------------------------------------------------------------
// Skipped peers do not consume the request budget
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum Untrust {
    EnrolledSetGoesStale,
    Revoked,
}

/// A held enrolled peer `H` is probed first, then [`MAX_PEER_QUERIES`] enrolled peers, then
/// the static peer `L`; all are bloom-maybe for `a/b`. While `H` is held, the eight become
/// untrusted, so the loop skips them on its re-check. `L` must still be asked: skips send
/// nothing and must not use up the budget of eight requests.
async fn skipped_peers_leave_the_budget_for_a_later_one(how: Untrust) {
    use crate::services::catalog_peer::MAX_PEER_QUERIES;
    const H: &str = "ni-trust-filter-held-h";
    let skipped: Vec<String> = (0..MAX_PEER_QUERIES)
        .map(|i| format!("ni-trust-filter-skipped-{i}"))
        .collect();
    let f = Fixture::new(
        gate::Trust::Allowlist([L.to_string()].into()),
        true,
        Some(STALE_MS),
    );
    for id in skipped.iter().map(String::as_str).chain([H]) {
        f.book
            .add(
                &enroll::Enrolled {
                    instance_id: id.into(),
                    label: id.into(),
                    enrolled_ms: f.s.now(),
                },
                f.s.now(),
            )
            .await
            .unwrap();
    }
    assert_eq!(
        f.s.reconcile_enrolled().await.unwrap(),
        MAX_PEER_QUERIES + 1
    );

    // Freshest first: register L, then the skipped peers last-to-first, then H.
    let (ep_l, hits_l, _) = peer_listener(None).await;
    f.register_at(L, &ep_l);
    let mut skipped_hits = Vec::new();
    for id in skipped.iter().rev() {
        f.advance(1);
        let (ep, hits, _) = peer_listener(None).await;
        f.register_at(id, &ep);
        skipped_hits.push((id.clone(), hits));
    }
    f.advance(1);
    let release_h = Arc::new(Notify::new());
    let (ep_h, hits_h, got_h) = peer_listener(Some(release_h.clone())).await;
    f.register_at(H, &ep_h);
    let order: Vec<String> = [H.to_string()]
        .into_iter()
        .chain(skipped.iter().cloned())
        .chain([L.to_string()])
        .collect();
    assert_eq!(f.candidates(), order, "H, the eight, then L");

    let rt = crate::services::catalog_peer::PeerRuntime::for_test(f.s.clone());
    let r = noetl_orchestrate_core::catalog::PlaybookRef::parse("a/b").unwrap();
    let (res, ()) = tokio::join!(rt.probe(&r), async {
        got_h.notified().await;
        match how {
            // Past the deadline with no successful reconcile; leases are still live and L
            // is statically trusted.
            Untrust::EnrolledSetGoesStale => f.advance(STALE_MS + 1),
            Untrust::Revoked => {
                for id in &skipped {
                    assert!(f.s.gate.revoke_id(id));
                }
            }
        }
        release_h.notify_one();
    });
    let e = res.expect_err("no peer holds it").to_string();
    assert_eq!(hits_h.load(Ordering::SeqCst), 1, "{how:?}: H asked once");
    for (id, hits) in &skipped_hits {
        assert_eq!(hits.load(Ordering::SeqCst), 0, "{how:?}: {id} skipped");
    }
    assert_eq!(
        hits_l.load(Ordering::SeqCst),
        1,
        "{how:?}: L asked after {MAX_PEER_QUERIES} skips: {e}"
    );
    assert!(e.contains("2 queried"), "{how:?}: {e}");
}

#[tokio::test]
async fn peers_gone_stale_mid_probe_do_not_use_up_the_request_budget() {
    skipped_peers_leave_the_budget_for_a_later_one(Untrust::EnrolledSetGoesStale).await;
}

#[tokio::test]
async fn peers_revoked_mid_probe_do_not_use_up_the_request_budget() {
    skipped_peers_leave_the_budget_for_a_later_one(Untrust::Revoked).await;
}
