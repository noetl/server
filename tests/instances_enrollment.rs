//! Enrollment tokens (build plan item 9, `NOETL_INSTANCE_TRUST=enroll`): an operator mints a
//! token, a new instance redeems it with a signed envelope and becomes trusted, the token is
//! single use and bound to the request that spent it, and revocation takes trust away again.
//! Real router on TCP, real ML-DSA-87 envelopes.

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use noetl_server::instances::enroll::{self, EnrollStore, Enrolled, MemEnroll, Redeemed, Spent};
use noetl_server::instances::gate::{payload, Gate, Trust};
use noetl_server::instances::identity::{InstanceKey, SignedEnvelope};
use noetl_server::instances::registry::Registry;
use noetl_server::instances::tasks::{Board, NewTask, PlaybookRef, State};
use noetl_server::instances::{admin_routes_for, routes_for, InstanceState, STORE_UNAVAILABLE};
use serde_json::{json, Value};
use tokio::sync::Notify;

const AUDIENCE: &str = "noetl";
/// Freshness window for servers that share an enrolled set (as with Postgres).
const STALE_MS: i64 = 60_000;
/// The operator bearer every test server requires on its enrollment admin routes.
const ADMIN_TOKEN: &str = "test-operator-token";

#[derive(Clone)]
struct Cp {
    base: String,
    http: reqwest::Client,
    clock: Arc<AtomicI64>,
    state: InstanceState,
}

fn new_clock() -> Arc<AtomicI64> {
    Arc::new(AtomicI64::new(noetl_server::instances::now_ms()))
}

/// A server state on `clock`, trusting `trusted` statically, with enrollment on when `book`
/// is given, and enrolled ids trusted only within `stale_ms` of a read of the set.
fn state_with(
    clock: &Arc<AtomicI64>,
    trusted: &[&str],
    book: Option<Arc<dyn EnrollStore>>,
    stale_ms: Option<i64>,
) -> InstanceState {
    let ids = trusted.iter().map(|s| s.to_string()).collect();
    let mut gate = Gate::new(Trust::Allowlist(ids), AUDIENCE, 120_000);
    gate.enroll = book.is_some();
    let mut state = InstanceState::new(gate, Registry::new(60_000, 100), Board::new(30_000));
    let c = clock.clone();
    state.clock = Arc::new(move || c.load(Ordering::SeqCst));
    state.enrollments = book;
    state.enroll_stale_ms = stale_ms;
    state.admin_token = Some(ADMIN_TOKEN.into());
    state
}

/// A client that sends the operator bearer on every request (harmless on the signed routes).
fn operator_client() -> reqwest::Client {
    let mut h = reqwest::header::HeaderMap::new();
    h.insert(
        reqwest::header::AUTHORIZATION,
        format!("Bearer {ADMIN_TOKEN}").parse().unwrap(),
    );
    reqwest::Client::builder()
        .default_headers(h)
        .build()
        .unwrap()
}

/// Serve `state` on its own TCP listener.
async fn serve(state: InstanceState, clock: Arc<AtomicI64>) -> Cp {
    let app = routes_for(state.clone()).merge(admin_routes_for(state.clone()));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    Cp {
        base,
        http: operator_client(),
        clock,
        state,
    }
}

async fn start(enroll: bool) -> Cp {
    let clock = new_clock();
    let book: Option<Arc<dyn EnrollStore>> = if enroll {
        Some(Arc::new(MemEnroll::default()))
    } else {
        None
    };
    serve(state_with(&clock, &[], book, None), clock).await
}

/// A [`MemEnroll`] whose `list` can be made to fail (a store that cannot be read).
#[derive(Default)]
struct FlakyList {
    inner: MemEnroll,
    fail_list: AtomicBool,
}

/// A [`MemEnroll`] whose next `redeem`, once armed, signals `entered` and then waits for
/// `release` before redeeming: an enrollment in flight in the route, caught before the store.
#[derive(Default)]
struct StalledAdd {
    inner: MemEnroll,
    armed: AtomicBool,
    entered: Notify,
    release: Notify,
}

/// Everything but `redeem` and `list` goes straight to `inner`.
macro_rules! delegate_store {
    ($t:ty, |$s:ident, $h:ident, $e:ident, $n:ident| redeem $redeem:block list $list:block) => {
        #[async_trait]
        impl EnrollStore for $t {
            async fn save_token(
                &self,
                hash: &str,
                label: &str,
                expires_ms: i64,
                uses: i64,
                now_ms: i64,
            ) -> Result<(), String> {
                self.inner
                    .save_token(hash, label, expires_ms, uses, now_ms)
                    .await
            }
            async fn spend(&self, hash: &str, now_ms: i64) -> Result<Option<Spent>, String> {
                self.inner.spend(hash, now_ms).await
            }
            async fn redeem(&self, $h: &str, $e: &Enrolled, $n: i64) -> Result<Redeemed, String> {
                let $s = self;
                $redeem
            }
            async fn add(&self, e: &Enrolled, token_issued_ms: i64) -> Result<bool, String> {
                self.inner.add(e, token_issued_ms).await
            }
            async fn revoke(&self, instance_id: &str, now_ms: i64) -> Result<bool, String> {
                self.inner.revoke(instance_id, now_ms).await
            }
            async fn list(&self) -> Result<Vec<Enrolled>, String> {
                let $s = self;
                $list
            }
            async fn gc(&self, tombstone_ms: i64, now_ms: i64, limit: i64) -> Result<u64, String> {
                self.inner.gc(tombstone_ms, now_ms, limit).await
            }
        }
    };
}

delegate_store!(FlakyList, |s, h, e, now| redeem {
    s.inner.redeem(h, e, now).await
} list {
    if s.fail_list.load(Ordering::SeqCst) {
        return Err("connection refused".into());
    }
    s.inner.list().await
});

delegate_store!(StalledAdd, |s, h, e, now| redeem {
    if s.armed.swap(false, Ordering::SeqCst) {
        s.entered.notify_one();
        s.release.notified().await;
    }
    s.inner.redeem(h, e, now).await
} list {
    s.inner.list().await
});

/// Wait for a signal, but never hang the suite.
async fn within<T>(what: &str, f: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), f)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

fn listed(v: &[Enrolled], id: &str) -> bool {
    v.iter().any(|e| e.instance_id == id)
}

impl Cp {
    fn sign(&self, k: &InstanceKey, purpose: &str, body: Value) -> SignedEnvelope {
        k.sign(payload(
            purpose,
            k.id(),
            AUDIENCE,
            self.clock.load(Ordering::SeqCst),
            &noetl_server::instances::tasks::new_id("n"),
            body,
        ))
    }
    async fn post<T: serde::Serialize>(&self, route: &str, b: &T) -> (u16, Value) {
        let r = self
            .http
            .post(format!("{}{route}", self.base))
            .json(b)
            .send()
            .await
            .unwrap();
        let s = r.status().as_u16();
        (s, r.json().await.unwrap_or(Value::Null))
    }
    async fn register(&self, k: &InstanceKey) -> (u16, Value) {
        let env = self.sign(
            k,
            "register",
            json!({"runtime_kind": "cli", "version": "noetl-cli/6.0.0", "site": "lab"}),
        );
        self.post("/api/instances/register", &env).await
    }
    async fn mint(&self, label: &str, uses: Option<i64>) -> String {
        self.mint_for(label, 600, uses).await
    }
    async fn mint_for(&self, label: &str, ttl_secs: i64, uses: Option<i64>) -> String {
        let (s, v) = self
            .post(
                "/api/runtime/instances/enrollments",
                &json!({"label": label, "ttl_secs": ttl_secs, "uses": uses}),
            )
            .await;
        assert_eq!(s, 201, "{v}");
        assert_eq!(v["label"], label);
        v["token"].as_str().unwrap().to_string()
    }
    async fn enroll(&self, k: &InstanceKey, token: &str) -> (u16, Value) {
        let env = self.sign(k, "enroll", json!({"token": token}));
        self.post("/api/instances/enroll", &env).await
    }
    async fn revoke(&self, id: &str) -> (u16, Value) {
        let r = self
            .http
            .delete(format!("{}/api/runtime/instances/enrolled/{id}", self.base))
            .send()
            .await
            .unwrap();
        let s = r.status().as_u16();
        (s, r.json().await.unwrap_or(Value::Null))
    }
    async fn get(&self, route: &str) -> (u16, Value) {
        let r = self
            .http
            .get(format!("{}{route}", self.base))
            .send()
            .await
            .unwrap();
        let s = r.status().as_u16();
        (s, r.json().await.unwrap_or(Value::Null))
    }
    fn now(&self) -> i64 {
        self.clock.load(Ordering::SeqCst)
    }
    fn advance(&self, ms: i64) {
        self.clock.fetch_add(ms, Ordering::SeqCst);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mint_enroll_register_spend_and_revoke() {
    let cp = start(true).await;
    let c = InstanceKey::from_seed([40; 32]);
    let d = InstanceKey::from_seed([41; 32]);

    let (s, v) = cp.register(&c).await;
    assert_eq!(s, 403, "untrusted before enrolling: {v}");
    assert!(v["error"].as_str().unwrap().contains("enroll"), "{v}");

    let token = cp.mint("edge-c", None).await;
    let env = cp.sign(&c, "enroll", json!({"token": token}));
    let (s, v) = cp.post("/api/instances/enroll", &env).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["instance_id"], c.id());
    assert_eq!(v["label"], "edge-c");

    let (s, v) = cp.register(&c).await;
    assert_eq!(s, 200, "trusted after enrolling: {v}");

    // The same envelope again is a replay; the token is spent anyway.
    let (s, _) = cp.post("/api/instances/enroll", &env).await;
    assert_eq!(s, 409, "replayed enroll envelope");
    let (s, v) = cp
        .post(
            "/api/instances/enroll",
            &cp.sign(&d, "enroll", json!({"token": token})),
        )
        .await;
    assert_eq!(s, 403, "a spent token does not enroll a second key: {v}");
    let (s, _) = cp
        .post(
            "/api/instances/enroll",
            &cp.sign(&d, "enroll", json!({"token": "nie-guess"})),
        )
        .await;
    assert_eq!(s, 403);
    // A token signed into another purpose's envelope is refused by the gate.
    let fresh = cp.mint("edge-d", Some(2)).await;
    let (s, _) = cp
        .post(
            "/api/instances/enroll",
            &cp.sign(&d, "register", json!({"token": fresh})),
        )
        .await;
    assert_eq!(s, 400, "purpose mismatch");
    let (s, _) = cp
        .post(
            "/api/instances/enroll",
            &cp.sign(&d, "enroll", json!({"token": fresh})),
        )
        .await;
    assert_eq!(s, 200, "a two-use token still has a use");

    let (s, v) = cp
        .http
        .get(format!("{}/api/runtime/instances/enrolled", cp.base))
        .send()
        .await
        .map(|r| (r.status().as_u16(), r))
        .unwrap();
    let v: Value = v.json().await.unwrap();
    assert_eq!(s, 200);
    assert_eq!(v["enrolled"].as_array().unwrap().len(), 2, "{v}");

    let r = cp
        .http
        .delete(format!(
            "{}/api/runtime/instances/enrolled/{}",
            cp.base,
            c.id()
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 200);
    let (s, _) = cp.register(&c).await;
    assert_eq!(s, 403, "revoked");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn enrollment_is_off_unless_trust_is_enroll() {
    let cp = start(false).await;
    let c = InstanceKey::from_seed([42; 32]);
    let (s, _) = cp
        .post(
            "/api/instances/enroll",
            &cp.sign(&c, "enroll", json!({"token": "nie-x"})),
        )
        .await;
    assert_eq!(s, 403);
    let (s, _) = cp
        .post("/api/runtime/instances/enrollments", &json!({"label": "x"}))
        .await;
    assert_eq!(s, 409);
}

/// Two servers behind one shared enrolled set (what Postgres gives): an enrollment or a
/// revocation made on one reaches the other on its next reconcile, a tombstone keeps the
/// key out until it is collected, and then a new token enrolls it again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_servers_share_enrollment_and_revocation() {
    let clock = new_clock();
    let book = Arc::new(MemEnroll::default());
    let shared = || -> Option<Arc<dyn EnrollStore>> { Some(book.clone()) };
    let a = serve(
        state_with(&clock, &[], shared(), Some(STALE_MS)),
        clock.clone(),
    )
    .await;
    let b = serve(
        state_with(&clock, &[], shared(), Some(STALE_MS)),
        clock.clone(),
    )
    .await;
    assert_eq!(a.state.reconcile_enrolled().await.unwrap(), 0);
    assert_eq!(b.state.reconcile_enrolled().await.unwrap(), 0);
    let k = InstanceKey::from_seed([50; 32]);

    // Enrolled on A: A trusts it at once, B only after it re-reads the set.
    let token = a.mint("edge-k", None).await;
    let (s, v) = a.enroll(&k, &token).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(a.register(&k).await.0, 200);
    let (s, v) = b.register(&k).await;
    assert_eq!(s, 403, "B has not read the set yet: {v}");
    assert_eq!(b.state.reconcile_enrolled().await.unwrap(), 1);
    let (s, v) = b.register(&k).await;
    assert_eq!(s, 200, "B picked up A's enrollment: {v}");
    // A long-lived multi-use token handed out before the revocation below.
    let early = a
        .mint_for("edge-k-early", enroll::MAX_TTL_SECS, Some(5))
        .await;
    a.advance(1);

    // Revoked on A: A refuses at once; B keeps its last read until it reconciles.
    let (s, v) = a.revoke(k.id()).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["revoked"], true);
    assert_eq!(v["failed_tasks"], 0);
    let (s, v) = a.register(&k).await;
    assert_eq!(s, 403, "A stopped trusting at once: {v}");
    assert!(b.state.gate.is_trusted(k.id(), b.now()));
    assert_eq!(b.register(&k).await.0, 200, "B has not reconciled yet");
    b.state.sweep_once().await;
    assert!(!b.state.gate.is_enrolled(k.id()));
    let (s, v) = b.register(&k).await;
    assert_eq!(s, 403, "B stopped trusting after its sweep: {v}");
    assert!(book.is_tombstoned(k.id()), "the revocation is a tombstone");
    assert!(!listed(&book.list().await.unwrap(), k.id()));

    // A token minted before the revocation never brings the key back (on either server).
    let (s, v) = b.enroll(&k, &early).await;
    assert_eq!(s, 403, "the tombstone wins: {v}");
    assert!(
        v["error"]
            .as_str()
            .unwrap()
            .contains("minted after the revocation"),
        "{v}"
    );
    assert_eq!(b.register(&k).await.0, 403);
    assert!(book.is_tombstoned(k.id()));
    // Not days later either, with the token still valid and a GC run whose window has
    // not been reached.
    b.advance(enroll::MAX_TTL_SECS * 1000 - 60_000);
    b.state.collect_enroll_garbage().await.unwrap();
    assert!(book.is_tombstoned(k.id()), "a young tombstone stays");
    let (s, v) = a.enroll(&k, &early).await;
    assert_eq!(s, 403, "still refused: {v}");
    assert!(!a.state.gate.is_enrolled(k.id()));
    assert!(!listed(&book.list().await.unwrap(), k.id()));

    // A token minted after the revocation enrolls the key again.
    let again = b.mint("edge-k-again", None).await;
    let (s, v) = b.enroll(&k, &again).await;
    assert_eq!(s, 200, "{v}");
    assert!(!book.is_tombstoned(k.id()));
    // Days passed without a sweep, so both servers' sets are stale (fail closed) until
    // they read the set again.
    let (s, v) = b.register(&k).await;
    assert_eq!(s, 503, "no sweep for days: B fails closed: {v}");
    assert_eq!(a.state.reconcile_enrolled().await.unwrap(), 1);
    assert_eq!(b.state.reconcile_enrolled().await.unwrap(), 1);
    assert_eq!(b.register(&k).await.0, 200);
    assert_eq!(a.register(&k).await.0, 200);

    // A second revoke moves the tombstone forward: a token minted between the two revokes
    // is refused too, and one minted after the second is not.
    a.advance(1);
    assert_eq!(a.revoke(k.id()).await.0, 200);
    a.advance(1);
    let between = a.mint("edge-k-between", None).await;
    a.advance(1);
    let (s, v) = a.revoke(k.id()).await;
    assert_eq!(s, 404, "already revoked, but the tombstone moved: {v}");
    let (s, v) = a.enroll(&k, &between).await;
    assert_eq!(s, 403, "minted before the second revoke: {v}");
    a.advance(1);
    let last = a.mint("edge-k-last", None).await;
    assert_eq!(a.enroll(&k, &last).await.0, 200);
}

/// A revocation made on another server reaches this one's registry and inbox too: on its
/// next reconcile it drops the registration and fails the tasks waiting for the id.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_remote_revocation_drops_the_registration_and_fails_tasks() {
    let clock = new_clock();
    let book = Arc::new(MemEnroll::default());
    let shared = || -> Option<Arc<dyn EnrollStore>> { Some(book.clone()) };
    let listed_key = InstanceKey::from_seed([100; 32]);
    let a = serve(
        state_with(&clock, &[], shared(), Some(STALE_MS)),
        clock.clone(),
    )
    .await;
    let b = serve(
        state_with(&clock, &[listed_key.id()], shared(), Some(STALE_MS)),
        clock.clone(),
    )
    .await;
    let k = InstanceKey::from_seed([101; 32]);
    let token = a.mint("edge-k", None).await;
    assert_eq!(a.enroll(&k, &token).await.0, 200);
    b.state.reconcile_enrolled().await.unwrap();
    assert_eq!(b.register(&k).await.0, 200);
    assert_eq!(b.register(&listed_key).await.0, 200);
    let task = b
        .state
        .board
        .lock()
        .unwrap()
        .submit(
            NewTask {
                from: listed_key.id().to_string(),
                to: k.id().to_string(),
                playbook: PlaybookRef {
                    path: "edge/hello".into(),
                    sha256: None,
                },
                payload: json!({}),
                deadline_ms: Some(60_000),
                reply: None,
            },
            b.now(),
        )
        .unwrap();

    assert_eq!(a.revoke(k.id()).await.0, 200);
    assert_eq!(
        b.state
            .board
            .lock()
            .unwrap()
            .get(k.id(), &task)
            .unwrap()
            .state,
        State::Queued,
        "B has not reconciled yet"
    );
    b.state.reconcile_enrolled().await.unwrap();
    {
        let mut board = b.state.board.lock().unwrap();
        let t = board.get(k.id(), &task).unwrap();
        assert_eq!(t.state, State::Failed);
        assert!(
            t.error.as_deref().unwrap_or_default().contains("revoked"),
            "{:?}",
            t.error
        );
        assert!(board.claim(k.id(), 10, b.now()).is_empty());
    }
    let (s, v) = b.get("/api/runtime/instances").await;
    assert_eq!(s, 200);
    assert_eq!(v["count"], 1, "only the allowlisted instance is left: {v}");
    assert_eq!(v["instances"][0]["instance_id"], listed_key.id());
    // A second reconcile has nothing more to do.
    b.state.reconcile_enrolled().await.unwrap();
    assert_eq!(b.register(&listed_key).await.0, 200);
}

/// The remote cleanup is level-triggered: a task for a revoked id that lands on B's board
/// after B already saw the revocation (as a task adopted from the task store would) is
/// failed by B's next reconcile, though the id did not leave the set in that reconcile. A
/// revoked id cannot register again on either server, and neither keeps a record of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_task_for_a_revoked_id_that_arrives_later_is_failed_on_the_next_reconcile() {
    let clock = new_clock();
    let book = Arc::new(MemEnroll::default());
    let shared = || -> Option<Arc<dyn EnrollStore>> { Some(book.clone()) };
    let sender = InstanceKey::from_seed([120; 32]);
    let a = serve(
        state_with(&clock, &[], shared(), Some(STALE_MS)),
        clock.clone(),
    )
    .await;
    let b = serve(
        state_with(&clock, &[sender.id()], shared(), Some(STALE_MS)),
        clock.clone(),
    )
    .await;
    let k = InstanceKey::from_seed([121; 32]);
    let token = a.mint("edge-k", None).await;
    assert_eq!(a.enroll(&k, &token).await.0, 200);
    b.state.reconcile_enrolled().await.unwrap();
    assert_eq!(a.register(&k).await.0, 200);
    assert_eq!(b.register(&k).await.0, 200);

    assert_eq!(a.revoke(k.id()).await.0, 200);
    b.state.reconcile_enrolled().await.unwrap();
    for cp in [&a, &b] {
        assert!(cp.state.registry.lock().unwrap().get(k.id()).is_none());
        let (s, v) = cp.register(&k).await;
        assert_eq!(s, 403, "a revoked id cannot register: {v}");
        assert!(cp.state.registry.lock().unwrap().get(k.id()).is_none());
    }

    // B has already reconciled the revocation; now a task for k appears on its board.
    let task = b
        .state
        .board
        .lock()
        .unwrap()
        .submit(
            NewTask {
                from: sender.id().to_string(),
                to: k.id().to_string(),
                playbook: PlaybookRef {
                    path: "edge/hello".into(),
                    sha256: None,
                },
                payload: json!({}),
                deadline_ms: Some(60_000),
                reply: None,
            },
            b.now(),
        )
        .unwrap();
    // And a task for the statically trusted sender, which must be left alone.
    let kept = b
        .state
        .board
        .lock()
        .unwrap()
        .submit(
            NewTask {
                from: k.id().to_string(),
                to: sender.id().to_string(),
                playbook: PlaybookRef {
                    path: "edge/hello".into(),
                    sha256: None,
                },
                payload: json!({}),
                deadline_ms: Some(60_000),
                reply: None,
            },
            b.now(),
        )
        .unwrap();
    b.state.reconcile_enrolled().await.unwrap();
    let board = b.state.board.lock().unwrap();
    let t = board.get(k.id(), &task).unwrap();
    assert_eq!(t.state, State::Failed);
    assert!(
        t.error.as_deref().unwrap_or_default().contains("revoked"),
        "{:?}",
        t.error
    );
    assert_eq!(
        board.get(sender.id(), &kept).unwrap().state,
        State::Queued,
        "a statically trusted target's task stays"
    );
}

/// A submit whose target is registered but no longer trusted (its revocation took the
/// trust away; the registration has not been dropped yet) is refused, and leaves nothing
/// on the board.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_submit_to_an_untrusted_target_is_refused() {
    let clock = new_clock();
    let book = Arc::new(MemEnroll::default());
    let sender = InstanceKey::from_seed([110; 32]);
    let k = InstanceKey::from_seed([111; 32]);
    let cp = serve(
        state_with(&clock, &[sender.id()], Some(book.clone()), None),
        clock.clone(),
    )
    .await;
    let token = cp.mint("edge-k", None).await;
    assert_eq!(cp.enroll(&k, &token).await.0, 200);
    let reg = |k: &InstanceKey| {
        cp.sign(
            k,
            "register",
            json!({"runtime_kind": "daemon", "version": "noetl-cli/6.0.0", "site": "lab",
                "playbooks": ["edge/*"], "accepts_tasks": true}),
        )
    };
    assert_eq!(
        cp.post("/api/instances/register", &reg(&sender)).await.0,
        200
    );
    assert_eq!(cp.post("/api/instances/register", &reg(&k)).await.0, 200);
    let submit = || {
        cp.sign(
            &sender,
            "task.submit",
            json!({"target": {"instance_id": k.id()}, "playbook": {"path": "edge/hello"}, "payload": {}}),
        )
    };
    let (s, v) = cp.post("/api/instances/tasks/submit", &submit()).await;
    assert_eq!(s, 202, "trusted target: {v}");

    // The revoke's first step (the gate), as if its registry and board steps had not run.
    assert!(cp.state.gate.revoke_id(k.id()));
    let (s, v) = cp.post("/api/instances/tasks/submit", &submit()).await;
    assert_eq!(s, 403, "{v}");
    assert!(
        v["error"]
            .as_str()
            .unwrap()
            .contains("not trusted (revoked)"),
        "{v}"
    );
    assert_eq!(
        cp.state
            .board
            .lock()
            .unwrap()
            .claim(k.id(), 10, cp.now())
            .len(),
        1,
        "only the first task is on the board"
    );
}

/// A server that cannot re-read a shared enrolled set stops trusting enrolled ids once its
/// last read is older than the window (503, retryable), but the static allowlist is untouched.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_that_cannot_read_the_enrolled_set_fails_closed() {
    let clock = new_clock();
    let book = Arc::new(FlakyList::default());
    let listed_key = InstanceKey::from_seed([60; 32]);
    let k = InstanceKey::from_seed([61; 32]);
    let cp = serve(
        state_with(
            &clock,
            &[listed_key.id()],
            Some(book.clone()),
            Some(STALE_MS),
        ),
        clock.clone(),
    )
    .await;
    cp.state.reconcile_enrolled().await.unwrap();
    let token = cp.mint("edge-k", None).await;
    assert_eq!(cp.enroll(&k, &token).await.0, 200);
    assert_eq!(cp.register(&k).await.0, 200);
    assert_eq!(cp.register(&listed_key).await.0, 200);

    // The store cannot be read: the reconcile fails, and the sweep survives it.
    book.fail_list.store(true, Ordering::SeqCst);
    assert!(cp.state.reconcile_enrolled().await.is_err());
    cp.state.sweep_once().await;
    // Still inside the window of the last good read.
    cp.advance(STALE_MS - 1_000);
    assert_eq!(cp.register(&k).await.0, 200, "inside the window");

    // Past it: enrolled ids are not trusted (503), allowlisted ones are.
    cp.advance(2_000);
    assert!(cp.state.gate.is_enrolled(k.id()));
    assert!(!cp.state.gate.is_trusted(k.id(), cp.now()));
    let (s, v) = cp.register(&k).await;
    assert_eq!(s, 503, "fail closed: {v}");
    assert!(v["error"].as_str().unwrap().contains("enrolled"), "{v}");
    let (s, v) = cp.register(&listed_key).await;
    assert_eq!(
        s, 200,
        "the static allowlist does not depend on the store: {v}"
    );
    assert!(cp.state.gate.is_trusted(listed_key.id(), cp.now()));
    assert!(
        cp.state.reconcile_enrolled().await.is_err(),
        "still failing"
    );
    assert_eq!(cp.register(&k).await.0, 503);

    // The store is back: one good read restores trust.
    book.fail_list.store(false, Ordering::SeqCst);
    assert_eq!(cp.state.reconcile_enrolled().await.unwrap(), 1);
    assert!(cp.state.gate.is_trusted(k.id(), cp.now()));
    let (s, v) = cp.register(&k).await;
    assert_eq!(s, 200, "trusted again: {v}");
}

/// An enrollment in flight (held just before the store redeems its token), racing a revocation of the
/// same key: across servers the tombstone decides, and on one server the revoke waits for
/// the enroll (enroll lock) and then removes it. Either way the key ends untrusted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_enroll_racing_a_revoke_never_restores_trust() {
    // Across servers: A's enroll is held in `redeem` while B revokes the key.
    let clock = new_clock();
    let book = Arc::new(StalledAdd::default());
    let shared = || -> Option<Arc<dyn EnrollStore>> { Some(book.clone()) };
    let a = serve(
        state_with(&clock, &[], shared(), Some(STALE_MS)),
        clock.clone(),
    )
    .await;
    let b = serve(
        state_with(&clock, &[], shared(), Some(STALE_MS)),
        clock.clone(),
    )
    .await;
    a.state.reconcile_enrolled().await.unwrap();
    b.state.reconcile_enrolled().await.unwrap();
    let k = InstanceKey::from_seed([70; 32]);
    let token = a.mint("edge-k", None).await;
    book.armed.store(true, Ordering::SeqCst);
    let enrolling = {
        let (a, k, token) = (a.clone(), InstanceKey::from_seed([70; 32]), token.clone());
        tokio::spawn(async move { a.enroll(&k, &token).await })
    };
    within("A's enroll to reach the store", book.entered.notified()).await;
    let (s, v) = b.revoke(k.id()).await;
    assert_eq!(s, 404, "nothing was enrolled yet: {v}");
    assert_eq!(v["error"], "not enrolled");
    assert!(
        book.inner.is_tombstoned(k.id()),
        "a tombstone is written anyway"
    );
    book.release.notify_one();
    let (s, v) = within("A's enroll", enrolling).await.unwrap();
    assert_eq!(s, 403, "the revocation wins: {v}");
    assert!(v["error"].as_str().unwrap().contains("revoked"), "{v}");
    assert!(!a.state.gate.is_enrolled(k.id()));
    assert_eq!(a.register(&k).await.0, 403);
    assert!(!listed(&book.list().await.unwrap(), k.id()));
    a.state.reconcile_enrolled().await.unwrap();
    b.state.reconcile_enrolled().await.unwrap();
    assert_eq!(a.register(&k).await.0, 403);
    assert_eq!(b.register(&k).await.0, 403);

    // One server: the DELETE waits for the enroll in flight, then revokes what it stored.
    let clock = new_clock();
    let book = Arc::new(StalledAdd::default());
    let cp = serve(
        state_with(&clock, &[], Some(book.clone()), None),
        clock.clone(),
    )
    .await;
    let k = InstanceKey::from_seed([71; 32]);
    let token = cp.mint("edge-k", None).await;
    book.armed.store(true, Ordering::SeqCst);
    let enrolling = {
        let (cp, k, token) = (cp.clone(), InstanceKey::from_seed([71; 32]), token.clone());
        tokio::spawn(async move { cp.enroll(&k, &token).await })
    };
    within("the enroll to reach the store", book.entered.notified()).await;
    let revoking = {
        let (cp, id) = (cp.clone(), k.id().to_string());
        tokio::spawn(async move { cp.revoke(&id).await })
    };
    // Give the DELETE ample time to run if it did not wait; it must not have touched the
    // store or answered.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!revoking.is_finished(), "the revoke waits for the enroll");
    assert!(!book.inner.is_tombstoned(k.id()));
    book.release.notify_one();
    let (s, v) = within("the enroll", enrolling).await.unwrap();
    assert_eq!(s, 200, "stored before the revoke ran: {v}");
    let (s, v) = within("the revoke", revoking).await.unwrap();
    assert_eq!(s, 200, "it revoked the enrollment that landed: {v}");
    assert_eq!(v["revoked"], true);
    assert!(!cp.state.gate.is_enrolled(k.id()));
    assert_eq!(cp.register(&k).await.0, 403);
    assert!(book.inner.is_tombstoned(k.id()));
    assert!(!listed(&book.list().await.unwrap(), k.id()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleting_a_static_allowlisted_id_is_refused_and_keeps_its_registration() {
    let clock = new_clock();
    let book = Arc::new(MemEnroll::default());
    let k = InstanceKey::from_seed([80; 32]);
    let cp = serve(
        state_with(&clock, &[k.id()], Some(book.clone()), None),
        clock.clone(),
    )
    .await;
    let (s, v) = cp.register(&k).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["registered"], true);

    let (s, v) = cp.revoke(k.id()).await;
    assert_eq!(s, 409, "{v}");
    assert!(
        v["error"]
            .as_str()
            .unwrap()
            .contains("NOETL_INSTANCE_TRUSTED_IDS"),
        "{v}"
    );
    assert!(!book.is_tombstoned(k.id()), "nothing changed in the store");

    let (s, v) = cp.get("/api/runtime/instances").await;
    assert_eq!(s, 200);
    assert_eq!(v["count"], 1, "still registered: {v}");
    assert_eq!(v["instances"][0]["instance_id"], k.id());
    let (s, v) = cp.register(&k).await;
    assert_eq!(s, 200, "still trusted: {v}");
    assert_eq!(v["renewed"], true, "the old registration was kept: {v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn revoking_fails_the_tasks_addressed_to_the_instance() {
    let cp = start(true).await;
    let k = InstanceKey::from_seed([90; 32]);
    let other = InstanceKey::from_seed([91; 32]);
    let token = cp.mint("edge-k", None).await;
    assert_eq!(cp.enroll(&k, &token).await.0, 200);
    assert_eq!(cp.register(&k).await.0, 200);

    let task = |to: &str| NewTask {
        from: other.id().to_string(),
        to: to.to_string(),
        playbook: PlaybookRef {
            path: "edge/hello".into(),
            sha256: None,
        },
        payload: json!({"n": 1}),
        deadline_ms: Some(60_000),
        reply: None,
    };
    let (to_k, to_other) = {
        let mut b = cp.state.board.lock().unwrap();
        (
            b.submit(task(k.id()), cp.now()).unwrap(),
            b.submit(task(other.id()), cp.now()).unwrap(),
        )
    };

    let (s, v) = cp.revoke(k.id()).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["failed_tasks"], 1, "{v}");
    {
        let b = cp.state.board.lock().unwrap();
        let t = b.get(k.id(), &to_k).unwrap();
        assert_eq!(t.state, State::Failed);
        assert!(
            t.error.as_deref().unwrap_or_default().contains("revoked"),
            "{:?}",
            t.error
        );
        assert_eq!(
            b.get(other.id(), &to_other).unwrap().state,
            State::Queued,
            "tasks for other instances are untouched"
        );
    }
    let (s, v) = cp.get("/api/runtime/instances").await;
    assert_eq!(s, 200);
    assert_eq!(v["count"], 0, "the registration was dropped: {v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn minting_over_the_token_cap_is_429() {
    let clock = new_clock();
    // `..Default::default()` cannot fill the private fields from outside the crate.
    let mut book = MemEnroll::default();
    book.max_tokens = 1;
    let book = Arc::new(book);
    let cp = serve(state_with(&clock, &[], Some(book.clone()), None), clock).await;
    cp.mint("one", None).await;
    let (s, v) = cp
        .post(
            "/api/runtime/instances/enrollments",
            &json!({"label": "two", "ttl_secs": 600}),
        )
        .await;
    assert_eq!(s, 429, "{v}");
    assert!(
        v["error"]
            .as_str()
            .unwrap()
            .contains(enroll::TOO_MANY_TOKENS),
        "{v}"
    );
    assert_eq!(book.token_count(), 1);
}

/// How [`BadSave::save_token`] misbehaves.
enum SaveFault {
    /// Never completes (a Postgres mint stuck on the advisory lock).
    Hang,
    /// Fails like an I/O error.
    Fail,
}

/// A [`MemEnroll`] whose `save_token` hangs or fails; everything else goes to `inner`.
struct BadSave {
    inner: MemEnroll,
    fault: SaveFault,
}

#[async_trait]
impl EnrollStore for BadSave {
    async fn save_token(&self, _: &str, _: &str, _: i64, _: i64, _: i64) -> Result<(), String> {
        match self.fault {
            SaveFault::Hang => std::future::pending().await,
            SaveFault::Fail => Err("disk full".into()),
        }
    }
    async fn spend(&self, hash: &str, now_ms: i64) -> Result<Option<Spent>, String> {
        self.inner.spend(hash, now_ms).await
    }
    async fn redeem(&self, h: &str, e: &Enrolled, now: i64) -> Result<Redeemed, String> {
        self.inner.redeem(h, e, now).await
    }
    async fn add(&self, e: &Enrolled, token_issued_ms: i64) -> Result<bool, String> {
        self.inner.add(e, token_issued_ms).await
    }
    async fn revoke(&self, instance_id: &str, now_ms: i64) -> Result<bool, String> {
        self.inner.revoke(instance_id, now_ms).await
    }
    async fn list(&self) -> Result<Vec<Enrolled>, String> {
        self.inner.list().await
    }
    async fn gc(&self, tombstone_ms: i64, now_ms: i64, limit: i64) -> Result<u64, String> {
        self.inner.gc(tombstone_ms, now_ms, limit).await
    }
}

async fn serve_bad_save(fault: SaveFault) -> Cp {
    let clock = new_clock();
    let book: Arc<dyn EnrollStore> = Arc::new(BadSave {
        inner: MemEnroll::default(),
        fault,
    });
    let mut state = state_with(&clock, &[], Some(book), None);
    state.store_timeout = Duration::from_millis(50);
    serve(state, clock).await
}

/// A mint whose store never answers is cut off by `store_timeout` with a 503, instead of
/// holding the request (and, with Postgres, a pool connection) forever.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn minting_against_a_hung_store_is_503_within_the_timeout() {
    let cp = serve_bad_save(SaveFault::Hang).await;
    let started = std::time::Instant::now();
    let (s, v) = within(
        "the mint to answer",
        cp.post(
            "/api/runtime/instances/enrollments",
            &json!({"label": "edge", "ttl_secs": 600}),
        ),
    )
    .await;
    assert_eq!(s, 503, "{v}");
    assert_eq!(v["error"], STORE_UNAVAILABLE, "{v}");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "took {:?}",
        started.elapsed()
    );
}

/// A store error on mint is the server's fault (503), not the client's (400). Bad input is
/// still 400 and never reaches the store.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn minting_against_a_failing_store_is_503_and_bad_input_is_400() {
    let cp = serve_bad_save(SaveFault::Fail).await;
    let (s, v) = cp
        .post(
            "/api/runtime/instances/enrollments",
            &json!({"label": "edge", "ttl_secs": 600}),
        )
        .await;
    assert_eq!(s, 503, "{v}");
    assert_eq!(v["error"], STORE_UNAVAILABLE, "{v}");
    assert!(!v.to_string().contains("disk full"), "{v}");

    for bad in [
        json!({"label": "", "ttl_secs": 600}),
        json!({"label": "   ", "ttl_secs": 600}),
        json!({"label": "edge", "ttl_secs": 10}),
        json!({"label": "edge", "ttl_secs": 600, "uses": 0}),
    ] {
        let (s, v) = cp.post("/api/runtime/instances/enrollments", &bad).await;
        assert_eq!(s, 400, "{bad} -> {v}");
    }
}

/// The enrollment admin routes (mint, list, revoke) carry their own operator-token check as a
/// route layer, mounted behind the internal auth gate exactly as `main.rs` does, in each of
/// the gate's modes (given explicitly, so no test touches the environment):
///
/// - `off` / `shadow` (the gate lets the request through): 401 from the route's own check.
/// - `enforce`: the gate refuses first, with its own 403, as on every other internal route.
/// - The right token works in every mode. Nothing is minted or revoked on a refusal.
///
/// The check runs before any extraction: a malformed JSON body without a token is refused
/// like any other unauthenticated request, never answered with a parse error.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn admin_routes_need_the_operator_token_in_every_gate_mode() {
    use noetl_server::auth_gate::{self, Mode};
    for mode in [Mode::Off, Mode::Shadow, Mode::Enforce] {
        let refused = if mode == Mode::Enforce { 403 } else { 401 };
        let clock = new_clock();
        let book = Arc::new(MemEnroll::default());
        let state = state_with(&clock, &[], Some(book.clone()), None);
        let k = InstanceKey::from_seed([130; 32]);
        state.gate.enroll_id(k.id());
        let app = admin_routes_for(state.clone()).layer(axum::middleware::from_fn_with_state(
            auth_gate::Fixed {
                group: "internal",
                mode,
                token: Some(ADMIN_TOKEN.into()),
            },
            auth_gate::gate_fixed,
        ));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });

        let anon = reqwest::Client::new();
        let mint = format!("{base}/api/runtime/instances/enrollments");
        let list = format!("{base}/api/runtime/instances/enrolled");
        let revoke = format!("{base}/api/runtime/instances/enrolled/{}", k.id());
        for auth in [None, Some("wrong-token")] {
            let with = |r: reqwest::RequestBuilder| match auth {
                Some(t) => r.bearer_auth(t),
                None => r,
            };
            let r = with(anon.post(&mint).json(&json!({"label": "x"})))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status().as_u16(), refused, "mint, {mode:?}, {auth:?}");
            if mode != Mode::Enforce {
                assert!(r.headers().contains_key("www-authenticate"));
            }
            let body = r.text().await.unwrap();
            assert!(!body.contains("\"token\""), "no token minted: {body}");
            // Malformed JSON: refused by the token check, not a 400/422 from the extractor.
            for bad in ["{not json", "{\"unknown_field\": 1}", ""] {
                let r = with(
                    anon.post(&mint)
                        .header("content-type", "application/json")
                        .body(bad),
                )
                .send()
                .await
                .unwrap();
                assert_eq!(
                    r.status().as_u16(),
                    refused,
                    "malformed mint {bad:?}, {mode:?}, {auth:?}"
                );
            }
            let r = with(anon.get(&list)).send().await.unwrap();
            assert_eq!(r.status().as_u16(), refused, "list, {mode:?}, {auth:?}");
            let r = with(anon.delete(&revoke)).send().await.unwrap();
            assert_eq!(r.status().as_u16(), refused, "revoke, {mode:?}, {auth:?}");
        }
        assert_eq!(book.token_count(), 0, "nothing was minted ({mode:?})");
        assert!(state.gate.is_trusted(k.id(), clock.load(Ordering::SeqCst)));
        assert!(
            !book.is_tombstoned(k.id()),
            "nothing was revoked ({mode:?})"
        );

        // With the token, a malformed body reaches the extractor (a client error, not 401).
        let r = anon
            .post(&mint)
            .bearer_auth(ADMIN_TOKEN)
            .header("content-type", "application/json")
            .body("{not json")
            .send()
            .await
            .unwrap();
        assert!(
            matches!(r.status().as_u16(), 400 | 422),
            "authenticated malformed mint, {mode:?}: {}",
            r.status()
        );
        assert_eq!(book.token_count(), 0);

        // The right token works on all three.
        let r = anon
            .post(&mint)
            .bearer_auth(ADMIN_TOKEN)
            .json(&json!({"label": "x"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 201, "mint, {mode:?}");
        assert_eq!(book.token_count(), 1);
        let r = anon
            .get(&list)
            .bearer_auth(ADMIN_TOKEN)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200, "list, {mode:?}");
        let r = anon
            .delete(&revoke)
            .bearer_auth(ADMIN_TOKEN)
            .send()
            .await
            .unwrap();
        assert_eq!(
            r.status().as_u16(),
            200,
            "revoked the enrolled id ({mode:?})"
        );
        assert!(!state.gate.is_trusted(k.id(), clock.load(Ordering::SeqCst)));
        assert!(book.is_tombstoned(k.id()));
    }
}

/// An inbox long poll that started while the instance was trusted does not hand it a task
/// after a revocation: trust is re-checked before every claim, not only at admission.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_long_poll_revoked_mid_wait_gets_no_task() {
    let cp = start(true).await;
    let k = InstanceKey::from_seed([131; 32]);
    let other = InstanceKey::from_seed([132; 32]);
    let token = cp.mint("edge-k", None).await;
    assert_eq!(cp.enroll(&k, &token).await.0, 200);
    assert_eq!(cp.register(&k).await.0, 200);

    let poll = {
        let env = cp.sign(&k, "inbox.claim", json!({"wait_ms": 2_000}));
        let cp = cp.clone();
        tokio::spawn(async move { cp.post("/api/instances/inbox", &env).await })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !poll.is_finished(),
        "the poll is waiting (admitted while trusted)"
    );

    assert_eq!(cp.revoke(k.id()).await.0, 200);
    // A task for k then appears on the board (as one adopted from the store would, before
    // the next sweep fails it).
    let task = cp
        .state
        .board
        .lock()
        .unwrap()
        .submit(
            NewTask {
                from: other.id().to_string(),
                to: k.id().to_string(),
                playbook: PlaybookRef {
                    path: "edge/hello".into(),
                    sha256: None,
                },
                payload: json!({"secret": 1}),
                deadline_ms: Some(60_000),
                reply: None,
            },
            cp.now(),
        )
        .unwrap();

    let (s, v) = within("the long poll", poll).await.unwrap();
    assert_eq!(s, 403, "the revoked poller gets no task: {v}");
    assert!(v.get("tasks").is_none(), "{v}");
    assert_eq!(
        cp.state
            .board
            .lock()
            .unwrap()
            .get(k.id(), &task)
            .unwrap()
            .state,
        State::Queued,
        "the task was not claimed"
    );
}

/// A [`MemEnroll`] whose `revoke` can be made to fail (a tombstone write that does not land).
#[derive(Default)]
struct FailRevoke {
    inner: MemEnroll,
    fail: AtomicBool,
}

#[async_trait]
impl EnrollStore for FailRevoke {
    async fn save_token(
        &self,
        hash: &str,
        label: &str,
        expires_ms: i64,
        uses: i64,
        now_ms: i64,
    ) -> Result<(), String> {
        self.inner
            .save_token(hash, label, expires_ms, uses, now_ms)
            .await
    }
    async fn token_live(&self, hash: &str, now_ms: i64) -> Result<bool, String> {
        self.inner.token_live(hash, now_ms).await
    }
    async fn redeem(&self, hash: &str, e: &Enrolled, now_ms: i64) -> Result<Redeemed, String> {
        self.inner.redeem(hash, e, now_ms).await
    }
    async fn spend(&self, hash: &str, now_ms: i64) -> Result<Option<Spent>, String> {
        self.inner.spend(hash, now_ms).await
    }
    async fn add(&self, e: &Enrolled, token_issued_ms: i64) -> Result<bool, String> {
        self.inner.add(e, token_issued_ms).await
    }
    async fn revoke(&self, instance_id: &str, now_ms: i64) -> Result<bool, String> {
        if self.fail.load(Ordering::SeqCst) {
            return Err("connection refused".into());
        }
        self.inner.revoke(instance_id, now_ms).await
    }
    async fn list(&self) -> Result<Vec<Enrolled>, String> {
        self.inner.list().await
    }
    async fn gc(&self, tombstone_ms: i64, now_ms: i64, limit: i64) -> Result<u64, String> {
        self.inner.gc(tombstone_ms, now_ms, limit).await
    }
}

/// A revoke whose tombstone cannot be written: 503, the id stays untrusted here, every
/// failed sweep retry is counted (`revoke_retry_failed`, the alert signal), and the
/// tombstone lands once the store is back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_revoke_retries_are_counted_until_the_tombstone_lands() {
    let clock = new_clock();
    let book = Arc::new(FailRevoke::default());
    let cp = serve(
        state_with(&clock, &[], Some(book.clone()), None),
        clock.clone(),
    )
    .await;
    let k = InstanceKey::from_seed([133; 32]);
    let token = cp.mint("edge-k", None).await;
    assert_eq!(cp.enroll(&k, &token).await.0, 200);

    book.fail.store(true, Ordering::SeqCst);
    let (s, v) = cp.revoke(k.id()).await;
    assert_eq!(s, 503, "{v}");
    assert!(!cp.state.gate.is_trusted(k.id(), cp.now()));

    let counter = || {
        noetl_server::metrics::instance_total()
            .with_label_values(&["revoke_retry_failed"])
            .get()
    };
    let before = counter();
    for _ in 0..noetl_server::instances::REVOKE_RETRY_ALERT_AFTER {
        cp.state.reconcile_enrolled().await.unwrap();
        assert!(
            !cp.state.gate.is_trusted(k.id(), cp.now()),
            "still distrusted here"
        );
    }
    assert!(
        counter() - before >= noetl_server::instances::REVOKE_RETRY_ALERT_AFTER as u64,
        "every failed retry is counted"
    );
    assert!(!book.inner.is_tombstoned(k.id()));

    book.fail.store(false, Ordering::SeqCst);
    cp.state.reconcile_enrolled().await.unwrap();
    assert!(book.inner.is_tombstoned(k.id()), "the retry landed");
    let after = counter();
    cp.state.reconcile_enrolled().await.unwrap();
    assert_eq!(counter(), after, "nothing left to retry");
}

/// What a Postgres store's error looks like: SQLSTATE text, constraint and table names.
const PG_TEXT: &str = "error returned from database: ERROR: duplicate key value violates unique constraint \"instance_enroll_tokens_pkey\"";

/// A store whose `save_token`, `list` and `revoke` fail with [`PG_TEXT`].
#[derive(Default)]
struct PgTextErrors {
    inner: MemEnroll,
}

#[async_trait]
impl EnrollStore for PgTextErrors {
    async fn save_token(&self, _: &str, _: &str, _: i64, _: i64, _: i64) -> Result<(), String> {
        Err(PG_TEXT.into())
    }
    async fn token_live(&self, hash: &str, now_ms: i64) -> Result<bool, String> {
        self.inner.token_live(hash, now_ms).await
    }
    async fn redeem(&self, hash: &str, e: &Enrolled, now_ms: i64) -> Result<Redeemed, String> {
        self.inner.redeem(hash, e, now_ms).await
    }
    async fn spend(&self, hash: &str, now_ms: i64) -> Result<Option<Spent>, String> {
        self.inner.spend(hash, now_ms).await
    }
    async fn add(&self, e: &Enrolled, token_issued_ms: i64) -> Result<bool, String> {
        self.inner.add(e, token_issued_ms).await
    }
    async fn revoke(&self, _: &str, _: i64) -> Result<bool, String> {
        Err(PG_TEXT.into())
    }
    async fn list(&self) -> Result<Vec<Enrolled>, String> {
        Err(PG_TEXT.into())
    }
    async fn gc(&self, tombstone_ms: i64, now_ms: i64, limit: i64) -> Result<u64, String> {
        self.inner.gc(tombstone_ms, now_ms, limit).await
    }
}

/// A store failure on mint, list or revoke is a 503 with a fixed message: the store's own
/// error (Postgres text, constraint and table names) is logged, never sent to the client.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn store_errors_are_503_without_the_store_text() {
    let clock = new_clock();
    let book = Arc::new(PgTextErrors::default());
    let cp = serve(
        state_with(&clock, &[], Some(book.clone()), None),
        clock.clone(),
    )
    .await;
    let k = InstanceKey::from_seed([134; 32]);
    cp.state.gate.enroll_id(k.id());

    let mint = cp
        .post(
            "/api/runtime/instances/enrollments",
            &json!({"label": "edge", "ttl_secs": 600}),
        )
        .await;
    let list = cp.get("/api/runtime/instances/enrolled").await;
    let revoke = cp.revoke(k.id()).await;
    for (what, (s, v)) in [("mint", mint), ("list", list), ("revoke", revoke)] {
        assert_eq!(s, 503, "{what}: {v}");
        assert_eq!(v["error"], STORE_UNAVAILABLE, "{what}: {v}");
        let body = v.to_string();
        for leak in [
            "duplicate key",
            "instance_enroll_tokens",
            "ERROR:",
            "error returned from database",
            PG_TEXT,
        ] {
            assert!(!body.contains(leak), "{what} leaks {leak:?}: {body}");
        }
    }
    assert!(
        !cp.state.gate.is_trusted(k.id(), cp.now()),
        "the failed tombstone write still revoked the id here"
    );
}

/// A [`MemEnroll`] whose next `revoke`, once armed, writes the tombstone, then signals
/// `entered` and waits for `release`: a revoke caught inside its handler, under the enroll
/// lock, with the tombstone stored but the local cleanup not yet done.
#[derive(Default)]
struct HeldRevoke {
    inner: MemEnroll,
    armed: AtomicBool,
    entered: Notify,
    release: Notify,
}

#[async_trait]
impl EnrollStore for HeldRevoke {
    async fn save_token(
        &self,
        hash: &str,
        label: &str,
        expires_ms: i64,
        uses: i64,
        now_ms: i64,
    ) -> Result<(), String> {
        self.inner
            .save_token(hash, label, expires_ms, uses, now_ms)
            .await
    }
    async fn token_live(&self, hash: &str, now_ms: i64) -> Result<bool, String> {
        self.inner.token_live(hash, now_ms).await
    }
    async fn redeem(&self, hash: &str, e: &Enrolled, now_ms: i64) -> Result<Redeemed, String> {
        self.inner.redeem(hash, e, now_ms).await
    }
    async fn spend(&self, hash: &str, now_ms: i64) -> Result<Option<Spent>, String> {
        self.inner.spend(hash, now_ms).await
    }
    async fn add(&self, e: &Enrolled, token_issued_ms: i64) -> Result<bool, String> {
        self.inner.add(e, token_issued_ms).await
    }
    async fn revoke(&self, instance_id: &str, now_ms: i64) -> Result<bool, String> {
        let r = self.inner.revoke(instance_id, now_ms).await;
        if self.armed.swap(false, Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        r
    }
    async fn list(&self) -> Result<Vec<Enrolled>, String> {
        self.inner.list().await
    }
    async fn gc(&self, tombstone_ms: i64, now_ms: i64, limit: i64) -> Result<u64, String> {
        self.inner.gc(tombstone_ms, now_ms, limit).await
    }
}

/// A re-enrollment (with a token minted after the tombstone) started while a revoke of the
/// same id is in its local cleanup (deregister, `fail_target`), after the store call has
/// returned, waits for that cleanup: the enroll lock is held through it. So the cleanup
/// fails only the OLD task, and the new enrollment, its registration and a task sent to it
/// afterwards survive, also across the next reconcile.
///
/// The cleanup is held by the test holding the board lock (a `std` mutex, from its own OS
/// thread) after the revoke's store call has finished, so the revoke is parked at
/// `fail_target`, past the point where it used to release the enroll lock. The state's
/// `enroll_lock_probe` reports whether the re-enroll found the lock held; code that released
/// the lock before the cleanup finds it free, and fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_re_enroll_racing_a_revoke_survives_the_revoke_cleanup() {
    let clock = new_clock();
    let book = Arc::new(HeldRevoke::default());
    // Reports every enroll-lock acquisition, and whether the lock was already held.
    let (probe_tx, mut probe) = tokio::sync::mpsc::unbounded_channel();
    let mut state = state_with(&clock, &[], Some(book.clone()), None);
    state.enroll_lock_probe = Some(probe_tx);
    let cp = serve(state, clock.clone()).await;
    let k = InstanceKey::from_seed([135; 32]);
    let other = InstanceKey::from_seed([136; 32]);
    let token = cp.mint("edge-k", None).await;
    assert_eq!(cp.enroll(&k, &token).await.0, 200);
    assert_eq!(cp.register(&k).await.0, 200);
    let task = || NewTask {
        from: other.id().to_string(),
        to: k.id().to_string(),
        playbook: PlaybookRef {
            path: "edge/hello".into(),
            sha256: None,
        },
        payload: json!({"n": 1}),
        deadline_ms: Some(60_000),
        reply: None,
    };
    let old = cp
        .state
        .board
        .lock()
        .unwrap()
        .submit(task(), cp.now())
        .unwrap();

    // The revoke stores its tombstone and is held there, still in the handler.
    book.armed.store(true, Ordering::SeqCst);
    let revoking = {
        let (cp, id) = (cp.clone(), k.id().to_string());
        tokio::spawn(async move { cp.revoke(&id).await })
    };
    within("the revoke to store its tombstone", book.entered.notified()).await;
    assert!(book.inner.is_tombstoned(k.id()));

    // Hold the board lock on a plain OS thread (it is a std mutex), then let the store call
    // finish: the revoke's cleanup deregisters, then parks on the board lock in `fail_target`.
    let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
    let (free_tx, free_rx) = std::sync::mpsc::channel::<()>();
    let holder = {
        let board = cp.state.board.clone();
        std::thread::spawn(move || {
            let _g = board.lock().unwrap();
            held_tx.send(()).unwrap();
            let _ = free_rx.recv_timeout(Duration::from_secs(30));
        })
    };
    held_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    book.release.notify_one();
    let registered = || cp.state.registry.lock().unwrap().ids().any(|i| i == k.id());
    within("the revoke's cleanup to start (deregistered)", async {
        while registered() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(
        !revoking.is_finished(),
        "the revoke is parked in its cleanup"
    );

    // A token minted after the tombstone, redeemed while the revoke's cleanup is held.
    cp.advance(1_000);
    let fresh = cp.mint("edge-k-again", None).await;
    // Forget the acquisitions so far (the first enroll, the revoke).
    while probe.try_recv().is_ok() {}
    let enrolling = {
        let (cp, k, fresh) = (cp.clone(), InstanceKey::from_seed([135; 32]), fresh.clone());
        tokio::spawn(async move { cp.enroll(&k, &fresh).await })
    };
    // The re-enroll reaches the enroll lock and finds it held: by the revoke, the only other
    // holder, which is parked in its cleanup. No sleep: code that released the lock before
    // the cleanup reports `false` here (the lock was free) and fails.
    let (site, contended) = within("the re-enroll to reach the enroll lock", probe.recv())
        .await
        .expect("probe open");
    assert_eq!(site, "enroll");
    assert!(
        contended,
        "the re-enroll found the enroll lock held by the revoke's cleanup"
    );
    // It is now queued on that lock, which the revoke holds until the board is released.
    assert!(
        !enrolling.is_finished(),
        "the re-enroll waits for the revoke's cleanup (enroll lock held through it)"
    );
    assert!(!cp.state.gate.is_enrolled(k.id()));

    free_tx.send(()).unwrap();
    holder.join().unwrap();
    let (s, v) = within("the revoke", revoking).await.unwrap();
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["failed_tasks"], 1, "only the old task: {v}");
    let (s, v) = within("the re-enroll", enrolling).await.unwrap();
    assert_eq!(s, 200, "a token minted after the revoke enrolls again: {v}");

    assert_eq!(cp.register(&k).await.0, 200, "registers again");
    let new = cp
        .state
        .board
        .lock()
        .unwrap()
        .submit(task(), cp.now())
        .unwrap();
    let check = |when: &str| {
        let b = cp.state.board.lock().unwrap();
        assert_eq!(b.get(k.id(), &old).unwrap().state, State::Failed, "{when}");
        assert_eq!(
            b.get(k.id(), &new).unwrap().state,
            State::Queued,
            "the new enrollment's task is not failed ({when})"
        );
    };
    check("after the revoke");
    let (s, v) = cp.get("/api/runtime/instances").await;
    assert_eq!(s, 200);
    assert_eq!(v["count"], 1, "the new registration stands: {v}");

    cp.state.reconcile_enrolled().await.unwrap();
    check("after a reconcile");
    assert!(cp.state.gate.is_trusted(k.id(), cp.now()));
    let (_, v) = cp.get("/api/runtime/instances").await;
    assert_eq!(v["count"], 1, "still registered after a reconcile: {v}");
}
