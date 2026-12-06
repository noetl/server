//! The re-enroll vs revoke-cleanup race, which needs the `#[cfg(test)]` enroll-lock probe
//! (so it lives here, not in `tests/`). Real router on TCP, real ML-DSA-87 envelopes.

use super::*;
use async_trait::async_trait;
use enroll::{EnrollStore, Enrolled, MemEnroll, Redeemed, Spent};
use identity::InstanceKey;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

const AUDIENCE: &str = "noetl";
const ADMIN_TOKEN: &str = "test-operator-token";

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

#[derive(Clone)]
struct Cp {
    base: String,
    http: reqwest::Client,
    clock: Arc<AtomicI64>,
    state: InstanceState,
}

impl Cp {
    async fn serve(state: InstanceState, clock: Arc<AtomicI64>) -> Cp {
        let app = routes_for(state.clone()).merge(admin_routes_for(state.clone()));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        let mut h = reqwest::header::HeaderMap::new();
        h.insert(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {ADMIN_TOKEN}").parse().unwrap(),
        );
        let http = reqwest::Client::builder()
            .default_headers(h)
            .build()
            .unwrap();
        Cp {
            base,
            http,
            clock,
            state,
        }
    }
    fn now(&self) -> i64 {
        self.clock.load(Ordering::SeqCst)
    }
    fn advance(&self, ms: i64) {
        self.clock.fetch_add(ms, Ordering::SeqCst);
    }
    fn sign(&self, k: &InstanceKey, purpose: &str, body: Value) -> SignedEnvelope {
        k.sign(gate::payload(
            purpose,
            k.id(),
            AUDIENCE,
            self.now(),
            &tasks::new_id("n"),
            body,
        ))
    }
    async fn send(r: reqwest::RequestBuilder) -> (u16, Value) {
        let r = r.send().await.unwrap();
        let s = r.status().as_u16();
        (s, r.json().await.unwrap_or(Value::Null))
    }
    async fn post<T: serde::Serialize>(&self, route: &str, b: &T) -> (u16, Value) {
        Self::send(self.http.post(format!("{}{route}", self.base)).json(b)).await
    }
    async fn get(&self, route: &str) -> (u16, Value) {
        Self::send(self.http.get(format!("{}{route}", self.base))).await
    }
    async fn revoke(&self, id: &str) -> (u16, Value) {
        Self::send(
            self.http
                .delete(format!("{}/api/runtime/instances/enrolled/{id}", self.base)),
        )
        .await
    }
    async fn register(&self, k: &InstanceKey) -> (u16, Value) {
        let env = self.sign(
            k,
            "register",
            json!({"runtime_kind": "cli", "version": "noetl-cli/6.0.0", "site": "lab"}),
        );
        self.post("/api/instances/register", &env).await
    }
    async fn mint(&self, label: &str) -> String {
        let (s, v) = self
            .post(
                "/api/runtime/instances/enrollments",
                &json!({"label": label, "ttl_secs": 600}),
            )
            .await;
        assert_eq!(s, 201, "{v}");
        v["token"].as_str().unwrap().to_string()
    }
    async fn enroll(&self, k: &InstanceKey, token: &str) -> (u16, Value) {
        let env = self.sign(k, "enroll", json!({"token": token}));
        self.post("/api/instances/enroll", &env).await
    }
}

/// Wait for a signal, but never hang the suite.
async fn within<T>(what: &str, f: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), f)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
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
    let clock = Arc::new(AtomicI64::new(now_ms()));
    let book = Arc::new(HeldRevoke::default());
    // Reports every enroll-lock acquisition, and whether the lock was already held.
    let (probe_tx, mut probe) = tokio::sync::mpsc::unbounded_channel();
    let mut g = Gate::new(
        gate::Trust::Allowlist(Default::default()),
        AUDIENCE,
        120_000,
    );
    g.enroll = true;
    let mut state = InstanceState::new(g, Registry::new(60_000, 100), Board::new(30_000));
    let c = clock.clone();
    state.clock = Arc::new(move || c.load(Ordering::SeqCst));
    state.enrollments = Some(book.clone());
    state.admin_token = Some(ADMIN_TOKEN.into());
    state.enroll_lock_probe = Some(probe_tx);
    let cp = Cp::serve(state, clock.clone()).await;
    let k = InstanceKey::from_seed([135; 32]);
    let other = InstanceKey::from_seed([136; 32]);
    let token = cp.mint("edge-k").await;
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
    let fresh = cp.mint("edge-k-again").await;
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
        assert_eq!(
            b.get(k.id(), &old).unwrap().state,
            tasks::State::Failed,
            "{when}"
        );
        assert_eq!(
            b.get(k.id(), &new).unwrap().state,
            tasks::State::Queued,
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
