//! Durable inbox (build plan item 9, `NOETL_INSTANCE_STORE=postgres`): the task board is
//! written through to a store and rebuilt from it, so a control-plane restart loses no queued
//! task, keeps a claim valid, and keeps a finished result readable. Exercised against the real
//! router on a TCP port with [`MemStore`], which has the Postgres store's contract (rev guard,
//! deletes). The Postgres SQL itself (`PgTaskStore`) is not exercised here; it needs a
//! database, which this suite does not have.

use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use noetl_server::instances::gate::{payload, Gate, Trust};
use noetl_server::instances::identity::InstanceKey;
use noetl_server::instances::registry::Registry;
use noetl_server::instances::store::{Loaded, MemStore, TaskStore};
use noetl_server::instances::tasks::{Board, Changes, NewTask, PlaybookRef, Stored};
use noetl_server::instances::{admin_routes_for, routes_for, InstanceState};
use serde_json::{json, Value};

const AUDIENCE: &str = "noetl";

struct Cp {
    base: String,
    http: reqwest::Client,
    clock: Arc<AtomicI64>,
    state: InstanceState,
}

/// One control-plane "process": fresh registry and board, the given store, restored first.
async fn start(trusted: &[&InstanceKey], store: Arc<dyn TaskStore>, clock: Arc<AtomicI64>) -> Cp {
    let ids = trusted.iter().map(|k| k.id().to_string()).collect();
    let mut state = InstanceState::new(
        Gate::new(Trust::Allowlist(ids), AUDIENCE, 120_000),
        Registry::new(60_000, 100),
        Board::new(30_000),
    );
    let c = clock.clone();
    state.clock = Arc::new(move || c.load(Ordering::SeqCst));
    state.store = Some(store);
    state.restore().await.unwrap();
    let app = routes_for(state.clone()).merge(admin_routes_for(state.clone()));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    Cp {
        base,
        http: reqwest::Client::new(),
        clock,
        state,
    }
}

impl Cp {
    async fn call(&self, k: &InstanceKey, route: &str, purpose: &str, body: Value) -> (u16, Value) {
        let env = k.sign(payload(
            purpose,
            k.id(),
            AUDIENCE,
            self.clock.load(Ordering::SeqCst),
            &noetl_server::instances::tasks::new_id("n"),
            body,
        ));
        let r = self
            .http
            .post(format!("{}{route}", self.base))
            .json(&env)
            .send()
            .await
            .unwrap();
        let s = r.status().as_u16();
        (s, r.json().await.unwrap_or(Value::Null))
    }

    async fn register(&self, k: &InstanceKey, accepts: bool) {
        let (s, v) = self
            .call(
                k,
                "/api/instances/register",
                "register",
                json!({"runtime_kind": "daemon", "version": "noetl-cli/6.0.0", "site": "home",
                    "playbooks": ["edge/*"], "accepts_tasks": accepts}),
            )
            .await;
        assert_eq!(s, 200, "{v}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restart_keeps_queued_and_claimed_tasks_and_results() {
    let a = InstanceKey::from_seed([30; 32]);
    let b = InstanceKey::from_seed([31; 32]);
    let store: Arc<MemStore> = Arc::default();
    let clock = Arc::new(AtomicI64::new(noetl_server::instances::now_ms()));

    // Process 1: two tasks for B; B claims the first.
    let cp1 = start(&[&a, &b], store.clone(), clock.clone()).await;
    cp1.register(&a, false).await;
    cp1.register(&b, true).await;
    let mut ids = Vec::new();
    for who in ["one", "two"] {
        let (s, v) = cp1
            .call(
                &a,
                "/api/instances/tasks/submit",
                "task.submit",
                json!({"target": {"instance_id": b.id()}, "playbook": {"path": "edge/hello"}, "payload": {"who": who}}),
            )
            .await;
        assert_eq!(s, 202, "{v}");
        ids.push(v["task_id"].as_str().unwrap().to_string());
    }
    let (_, v) = cp1
        .call(&b, "/api/instances/inbox", "inbox.claim", json!({"max": 1}))
        .await;
    let first = v["tasks"][0].clone();
    assert_eq!(first["task_id"], ids[0].as_str());
    let claim1 = first["claim_id"].as_str().unwrap().to_string();
    assert_eq!(
        store.load().await.unwrap().len(),
        2,
        "both rows written through"
    );
    drop(cp1); // the old process's routes keep serving on their port, but nothing uses them

    // Process 2: same store, empty memory. Instances re-register (their heartbeat).
    let cp2 = start(&[&a, &b], store.clone(), clock.clone()).await;
    cp2.register(&a, false).await;
    cp2.register(&b, true).await;

    // The claim made before the restart is still the current one: B's result lands.
    let (s, v) = cp2
        .call(
            &b,
            "/api/instances/tasks/result",
            "task.result",
            json!({"task_id": ids[0], "claim_id": claim1, "state": "completed", "result": {"ok": 1}}),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["recorded"], true);

    // The second task is still queued and is claimable now.
    let (_, v) = cp2
        .call(&b, "/api/instances/inbox", "inbox.claim", json!({"max": 4}))
        .await;
    let claimed: Vec<&str> = v["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["task_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        claimed,
        vec![ids[1].as_str()],
        "only the queued task, not the finished one"
    );

    // A restart again: the result of the first task is still readable by the submitter.
    let cp3 = start(&[&a, &b], store.clone(), clock.clone()).await;
    cp3.register(&a, false).await;
    let (s, v) = cp3
        .call(
            &a,
            "/api/instances/tasks/status",
            "task.status",
            json!({"task_id": ids[0]}),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["state"], "completed");
    assert_eq!(v["result"]["ok"], 1);
    assert!(
        v.get("claim_id").is_none(),
        "the submitter never sees the claim id"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_submit_that_cannot_be_stored_is_refused_and_not_queued() {
    let a = InstanceKey::from_seed([32; 32]);
    let b = InstanceKey::from_seed([33; 32]);
    let store: Arc<MemStore> = Arc::default();
    let clock = Arc::new(AtomicI64::new(noetl_server::instances::now_ms()));
    let cp = start(&[&a, &b], store.clone(), clock).await;
    cp.register(&a, false).await;
    cp.register(&b, true).await;
    store.fail.store(true, Ordering::SeqCst);
    let (s, v) = cp
        .call(
            &a,
            "/api/instances/tasks/submit",
            "task.submit",
            json!({"target": {"instance_id": b.id()}, "playbook": {"path": "edge/hello"}, "payload": {}}),
        )
        .await;
    assert_eq!(s, 503, "{v}");
    store.fail.store(false, Ordering::SeqCst);
    let (_, v) = cp
        .call(&b, "/api/instances/inbox", "inbox.claim", json!({"max": 4}))
        .await;
    assert_eq!(
        v["tasks"].as_array().unwrap().len(),
        0,
        "nothing half-accepted"
    );
    assert!(store.load().await.unwrap().is_empty());
}

/// A store whose writes can be slowed, held at a gate, made to fail, or made to "lose the
/// acknowledgement" (write the rows, then report failure), on top of [`MemStore`].
#[derive(Default)]
struct TestStore {
    inner: MemStore,
    calls: AtomicUsize,
    /// Each write sleeps this long first.
    delay_ms: AtomicU64,
    /// The first write waits for this before it finishes.
    gate: Option<Arc<tokio::sync::Notify>>,
    /// Fail the next N writes without storing anything.
    fail_next: AtomicUsize,
    /// Store the rows of the next N writes, then report failure.
    lose_ack_next: AtomicUsize,
    /// Store the rows of write number N (1-based, counted from when it is set) and then
    /// report failure; 0 = off.
    lose_ack_at: AtomicUsize,
}

fn take_one(n: &AtomicUsize) -> bool {
    let mut cur = n.load(Ordering::SeqCst);
    while cur > 0 {
        match n.compare_exchange(cur, cur - 1, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return true,
            Err(now) => cur = now,
        }
    }
    false
}

#[async_trait::async_trait]
impl TaskStore for TestStore {
    async fn write(&self, changes: &Changes) -> Result<(), String> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let d = self.delay_ms.load(Ordering::SeqCst);
        if d > 0 {
            tokio::time::sleep(Duration::from_millis(d)).await;
        }
        if call == 0 {
            if let Some(g) = &self.gate {
                g.notified().await;
            }
        }
        if take_one(&self.fail_next) {
            return Err("injected store failure".into());
        }
        let at = self.lose_ack_at.load(Ordering::SeqCst);
        if at > 0 {
            if at == 1 {
                self.lose_ack_at.store(0, Ordering::SeqCst);
                self.inner.write(changes).await?;
                return Err("injected lost acknowledgement".into());
            }
            self.lose_ack_at.store(at - 1, Ordering::SeqCst);
        }
        if take_one(&self.lose_ack_next) {
            self.inner.write(changes).await?;
            return Err("injected lost acknowledgement".into());
        }
        self.inner.write(changes).await
    }

    async fn load(&self) -> Result<Vec<Stored>, String> {
        self.inner.load().await
    }

    async fn load_since(&self, since_ms: Option<i64>) -> Result<Loaded, String> {
        self.inner.load_since(since_ms).await
    }

    async fn gc(&self, pending_ms: i64, tombstone_ms: i64, limit: i64) -> Result<u64, String> {
        self.inner.gc(pending_ms, tombstone_ms, limit).await
    }
}

impl TestStore {
    /// Ids of rows that are not tombstones, pending ones included.
    fn raw_ids(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .inner
            .rows
            .lock()
            .unwrap()
            .values()
            .filter(|r| r.deleted_ms.is_none())
            .map(|r| r.stored.task_id.clone())
            .collect();
        v.sort();
        v
    }
}

fn submit_body(b: &InstanceKey) -> Value {
    json!({"target": {"instance_id": b.id()}, "playbook": {"path": "edge/hello"}, "payload": {}})
}

fn task_count(v: &Value) -> usize {
    v["tasks"].as_array().map(|a| a.len()).unwrap_or(usize::MAX)
}

/// Finding 1: while a submit's write is in flight its task is not claimable, so a write that
/// then fails can never have been handed to the target (a new claim and an armed long poll
/// both come back empty).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_task_is_not_claimable_while_its_failing_write_is_in_flight() {
    let (sa, sb) = ([34u8; 32], [35u8; 32]);
    let a = InstanceKey::from_seed(sa);
    let b = InstanceKey::from_seed(sb);
    let store: Arc<TestStore> = Arc::default();
    let clock = Arc::new(AtomicI64::new(noetl_server::instances::now_ms()));
    let cp = Arc::new(start(&[&a, &b], store.clone(), clock).await);
    cp.register(&a, false).await;
    cp.register(&b, true).await;

    // B is long-polling before the submit arrives.
    let cpp = cp.clone();
    let poller = tokio::spawn(async move {
        let bk = InstanceKey::from_seed(sb);
        cpp.call(
            &bk,
            "/api/instances/inbox",
            "inbox.claim",
            json!({"max": 4, "wait_ms": 1500}),
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(100)).await;

    store.delay_ms.store(600, Ordering::SeqCst);
    store.fail_next.store(1, Ordering::SeqCst);
    let cps = cp.clone();
    let submit = tokio::spawn(async move {
        let (ak, bk) = (InstanceKey::from_seed(sa), InstanceKey::from_seed(sb));
        cps.call(
            &ak,
            "/api/instances/tasks/submit",
            "task.submit",
            submit_body(&bk),
        )
        .await
    });
    // Mid-write: a fresh claim must not see the task.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (_, v) = cp
        .call(&b, "/api/instances/inbox", "inbox.claim", json!({"max": 4}))
        .await;
    assert_eq!(task_count(&v), 0, "claimed mid-write: {v}");

    let (s, v) = submit.await.unwrap();
    assert_eq!(s, 503, "{v}");
    store.delay_ms.store(0, Ordering::SeqCst);
    let (_, v) = poller.await.unwrap();
    assert_eq!(task_count(&v), 0, "the long poll got it: {v}");
    assert!(cp.state.flush().await);
    assert!(store.load().await.unwrap().is_empty(), "no row left behind");
}

/// Finding 1, orphans: a write that lands but whose acknowledgement is lost refuses the
/// submit, and the row is deleted by the next write, so a restart does not bring back a task
/// the submitter was told to retry.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_submit_leaves_no_orphan_row_across_a_restart() {
    let a = InstanceKey::from_seed([36; 32]);
    let b = InstanceKey::from_seed([37; 32]);
    let store: Arc<TestStore> = Arc::default();
    let clock = Arc::new(AtomicI64::new(noetl_server::instances::now_ms()));
    let cp1 = start(&[&a, &b], store.clone(), clock.clone()).await;
    cp1.register(&a, false).await;
    cp1.register(&b, true).await;
    store.lose_ack_next.store(1, Ordering::SeqCst);
    let (s, v) = cp1
        .call(
            &a,
            "/api/instances/tasks/submit",
            "task.submit",
            submit_body(&b),
        )
        .await;
    assert_eq!(s, 503, "{v}");
    assert_eq!(store.raw_ids().len(), 1, "the lost-ack write did land");
    assert!(
        store.load().await.unwrap().is_empty(),
        "but only as a pending row, which nobody restores"
    );
    assert!(cp1.state.flush().await, "the next write carries the delete");
    assert!(store.load().await.unwrap().is_empty());

    let cp2 = start(&[&a, &b], store.clone(), clock).await;
    cp2.register(&a, false).await;
    cp2.register(&b, true).await;
    let (_, v) = cp2
        .call(&b, "/api/instances/inbox", "inbox.claim", json!({"max": 4}))
        .await;
    assert_eq!(task_count(&v), 0, "orphan came back: {v}");
}

fn bare_state() -> InstanceState {
    InstanceState::new(
        Gate::new(Trust::Allowlist(Default::default()), AUDIENCE, 120_000),
        Registry::new(60_000, 100),
        Board::new(30_000),
    )
}

fn held_task(state: &InstanceState, to: &str) -> String {
    state
        .board
        .lock()
        .unwrap()
        .submit_held(
            NewTask {
                from: "ni-0000000000000000000000000000000a".into(),
                to: to.into(),
                playbook: PlaybookRef {
                    path: "edge/hello".into(),
                    sha256: None,
                },
                payload: json!({}),
                deadline_ms: None,
                reply: None,
            },
            noetl_server::instances::now_ms(),
        )
        .unwrap()
}

/// Finding 2: a flush that finds nothing to take while another flush is still writing (and
/// then fails) must not report success. Flushes are serialised, so the second one waits,
/// writes the put-back changes, and only then returns, with the rows really stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_concurrent_flush_does_not_confirm_a_write_still_in_flight() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let store = Arc::new(TestStore {
        gate: Some(gate.clone()),
        fail_next: AtomicUsize::new(1),
        ..Default::default()
    });
    let mut state = bare_state();
    state.store = Some(store.clone());
    let to = "ni-0000000000000000000000000000000b";
    let t1 = held_task(&state, to);
    let t2 = held_task(&state, to);

    // Flush 1 takes both changes and blocks in its write.
    let s1 = state.clone();
    let f1 = tokio::spawn(async move { s1.flush().await });
    while store.calls.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // Flush 2 has nothing to take; it must still wait for flush 1.
    let s2 = state.clone();
    let (t1c, t2c) = (t1.clone(), t2.clone());
    let f2 = tokio::spawn(async move {
        s2.flush_then(move |b| (b.needs_write(&t1c), b.needs_write(&t2c)))
            .await
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !f2.is_finished(),
        "flush 2 confirmed while flush 1 was still writing"
    );

    // Flush 1's write fails: its changes go back, and flush 2 writes them.
    gate.notify_one();
    assert!(!f1.await.unwrap());
    let (ok, pending) = f2.await.unwrap();
    assert!(ok);
    assert_eq!(
        pending,
        (false, false),
        "both rows durable when flush 2 returns"
    );
    let mut want = vec![t1, t2];
    want.sort();
    assert_eq!(store.raw_ids(), want);
}

/// Finding 2, end to end: submits whose writes overlap are each acknowledged only once their
/// own row is stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_submits_are_acknowledged_only_once_stored() {
    let (sa, sb) = ([38u8; 32], [39u8; 32]);
    let a = InstanceKey::from_seed(sa);
    let b = InstanceKey::from_seed(sb);
    let store: Arc<TestStore> = Arc::default();
    let clock = Arc::new(AtomicI64::new(noetl_server::instances::now_ms()));
    let cp = Arc::new(start(&[&a, &b], store.clone(), clock).await);
    cp.register(&a, false).await;
    cp.register(&b, true).await;
    store.delay_ms.store(150, Ordering::SeqCst);
    // The first two writes fail, so some flushes put changes back for a later one.
    store.fail_next.store(2, Ordering::SeqCst);
    let mut hs = Vec::new();
    for _ in 0..6 {
        let cp = cp.clone();
        hs.push(tokio::spawn(async move {
            let (ak, bk) = (InstanceKey::from_seed(sa), InstanceKey::from_seed(sb));
            cp.call(
                &ak,
                "/api/instances/tasks/submit",
                "task.submit",
                submit_body(&bk),
            )
            .await
        }));
    }
    let mut accepted = 0;
    for h in hs {
        let (s, v) = h.await.unwrap();
        match s {
            202 => {
                accepted += 1;
                let id = v["task_id"].as_str().unwrap();
                assert!(
                    store.load().await.unwrap().iter().any(|r| r.task_id == id),
                    "{id} acknowledged but not stored"
                );
            }
            503 => {}
            other => panic!("unexpected {other}: {v}"),
        }
    }
    assert!(accepted > 0, "some submits went through");
    // Everything acknowledged is claimable; nothing refused is.
    store.delay_ms.store(0, Ordering::SeqCst);
    assert!(cp.state.flush().await);
    let (_, v) = cp
        .call(
            &b,
            "/api/instances/inbox",
            "inbox.claim",
            json!({"max": 16}),
        )
        .await;
    assert_eq!(task_count(&v), accepted, "{v}");
    assert_eq!(
        store.load().await.unwrap().len(),
        accepted,
        "no orphan rows"
    );
}

/// Finding 3: with no store, the change tracking is dropped on every flush rather than
/// growing with every task ever pruned.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_a_store_change_tracking_stays_bounded() {
    let state = bare_state();
    let to = "ni-0000000000000000000000000000000b";
    for _ in 0..50 {
        held_task(&state, to);
    }
    assert!(state.board.lock().unwrap().pending_changes() >= 50);
    assert!(state.flush().await);
    assert_eq!(state.board.lock().unwrap().pending_changes(), 0);
}

/// Round 5, cancellation: a flush whose caller is dropped mid-write (a client disconnect)
/// still finishes, so the changes it took are stored or put back, and a submit waiting
/// behind it is never told "durable" for a row that was not written.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_flush_whose_caller_is_aborted_mid_write_loses_nothing() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let store = Arc::new(TestStore {
        gate: Some(gate.clone()),
        fail_next: AtomicUsize::new(1),
        ..Default::default()
    });
    let mut state = bare_state();
    state.store = Some(store.clone());
    let t1 = held_task(&state, "ni-0000000000000000000000000000000b");

    // A request takes t1's change, blocks in the write, and is then cancelled.
    let s1 = state.clone();
    let caller = tokio::spawn(async move { s1.flush().await });
    while store.calls.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());

    // t1's own submit now flushes and asks whether its row is durable.
    let s2 = state.clone();
    let id = t1.clone();
    let waiter = tokio::spawn(async move { s2.flush_then(move |b| b.needs_write(&id)).await });
    gate.notify_one(); // the abandoned write fails; its changes must go back
    let (ok, pending) = waiter.await.unwrap();
    assert!(ok);
    assert!(!pending, "durable only because the row really was written");
    assert_eq!(store.raw_ids(), vec![t1]);
}

/// Round 5, cancellation end to end: a submit whose client disconnects mid-write does not
/// leave its task held forever; the write finishes and the task is claimable.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_submit_aborted_mid_write_does_not_leave_its_task_held() {
    let a = InstanceKey::from_seed([40; 32]);
    let b = InstanceKey::from_seed([41; 32]);
    let store: Arc<TestStore> = Arc::default();
    let clock = Arc::new(AtomicI64::new(noetl_server::instances::now_ms()));
    let cp = start(&[&a, &b], store.clone(), clock.clone()).await;
    cp.register(&a, false).await;
    cp.register(&b, true).await;
    store.delay_ms.store(1_500, Ordering::SeqCst);
    // A client that gives up after 500 ms: the server drops the handler mid-write.
    let env = a.sign(payload(
        "task.submit",
        a.id(),
        AUDIENCE,
        clock.load(Ordering::SeqCst),
        &noetl_server::instances::tasks::new_id("n"),
        submit_body(&b),
    ));
    let impatient = reqwest::Client::builder()
        .timeout(Duration::from_millis(500))
        .build()
        .unwrap();
    let sent = impatient
        .post(format!("{}/api/instances/tasks/submit", cp.base))
        .json(&env)
        .send()
        .await;
    assert!(sent.is_err(), "the client timed out");
    assert_eq!(store.calls.load(Ordering::SeqCst), 1, "it was mid-write");
    // Two writes (pending, then accepted), 1.5 s each.
    tokio::time::sleep(Duration::from_millis(3_500)).await;
    store.delay_ms.store(0, Ordering::SeqCst);
    assert_eq!(store.load().await.unwrap().len(), 1, "the write finished");
    let (_, v) = cp
        .call(&b, "/api/instances/inbox", "inbox.claim", json!({"max": 4}))
        .await;
    assert_eq!(task_count(&v), 1, "not stuck held: {v}");
}

/// Round 5: a submit whose deadline passes while it waits for its write is refused
/// (retryable), not acknowledged as queued work nobody can claim.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_submit_whose_deadline_passes_during_its_write_is_refused() {
    let a = InstanceKey::from_seed([42; 32]);
    let b = InstanceKey::from_seed([43; 32]);
    let store: Arc<TestStore> = Arc::default();
    let clock = Arc::new(AtomicI64::new(noetl_server::instances::now_ms()));
    let cp = Arc::new(start(&[&a, &b], store.clone(), clock.clone()).await);
    cp.register(&a, false).await;
    cp.register(&b, true).await;
    store.delay_ms.store(400, Ordering::SeqCst);
    let cps = cp.clone();
    let submit = tokio::spawn(async move {
        let (ak, bk) = (
            InstanceKey::from_seed([42; 32]),
            InstanceKey::from_seed([43; 32]),
        );
        cps.call(
            &ak,
            "/api/instances/tasks/submit",
            "task.submit",
            json!({"target": {"instance_id": bk.id()}, "playbook": {"path": "edge/hello"},
                   "payload": {}, "deadline_ms": 1000}),
        )
        .await
    });
    // Wait until the submit's write has really started (not a fixed sleep: CI is slow).
    while store.calls.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // The clock passes the deadline and the sweeper runs while the write is in flight.
    clock.fetch_add(5_000, Ordering::SeqCst);
    let expired = cp
        .state
        .board
        .lock()
        .unwrap()
        .expire(clock.load(Ordering::SeqCst));
    assert!(
        expired.is_empty(),
        "a held task is not expired by the sweeper"
    );
    let (s, v) = submit.await.unwrap();
    assert_eq!(s, 503, "{v}");
    store.delay_ms.store(0, Ordering::SeqCst);
    assert!(cp.state.flush().await);
    assert!(store.load().await.unwrap().is_empty(), "its row is deleted");
}

/// Round 5, P3: a hung store write times out (the flush lock is not held forever) and
/// its changes are kept for the next write.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hung_store_write_times_out_and_keeps_its_changes() {
    let store: Arc<TestStore> = Arc::default();
    store.delay_ms.store(5_000, Ordering::SeqCst);
    let mut state = bare_state();
    state.store = Some(store.clone());
    state.store_timeout = Duration::from_millis(200);
    let t = held_task(&state, "ni-0000000000000000000000000000000b");
    let started = std::time::Instant::now();
    assert!(!state.flush().await);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "bounded by the timeout"
    );
    assert!(
        state.board.lock().unwrap().needs_write(&t),
        "kept for the next write"
    );
    store.delay_ms.store(0, Ordering::SeqCst);
    assert!(state.flush().await);
    assert_eq!(store.raw_ids().len(), 1);
}

/// Round 5, rolling replacement: the new process restored before the old one accepted a
/// task (and later finished one). Its reconcile picks both up, so the task is claimable on
/// the new process and the finished result is readable there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reconcile_picks_up_what_the_old_process_wrote_after_the_new_one_restored() {
    let a = InstanceKey::from_seed([44; 32]);
    let b = InstanceKey::from_seed([45; 32]);
    let store: Arc<MemStore> = Arc::default();
    let clock = Arc::new(AtomicI64::new(noetl_server::instances::now_ms()));
    let old = start(&[&a, &b], store.clone(), clock.clone()).await;
    old.register(&a, false).await;
    old.register(&b, true).await;
    let (s, v) = old
        .call(
            &a,
            "/api/instances/tasks/submit",
            "task.submit",
            submit_body(&b),
        )
        .await;
    assert_eq!(s, 202, "{v}");
    let first = v["task_id"].as_str().unwrap().to_string();

    // The new pod starts and restores now.
    let new = start(&[&a, &b], store.clone(), clock.clone()).await;
    new.register(&a, false).await;
    new.register(&b, true).await;

    // Traffic still reaches the old pod: one more task, and the first one finishes there.
    let (s, v) = old
        .call(
            &a,
            "/api/instances/tasks/submit",
            "task.submit",
            submit_body(&b),
        )
        .await;
    assert_eq!(s, 202, "{v}");
    let second = v["task_id"].as_str().unwrap().to_string();
    let (_, v) = old
        .call(&b, "/api/instances/inbox", "inbox.claim", json!({"max": 1}))
        .await;
    assert_eq!(v["tasks"][0]["task_id"], first.as_str());
    let claim = v["tasks"][0]["claim_id"].as_str().unwrap().to_string();
    let (s, _) = old
        .call(
            &b,
            "/api/instances/tasks/result",
            "task.result",
            json!({"task_id": first, "claim_id": claim, "state": "completed", "result": {"ok": 1}}),
        )
        .await;
    assert_eq!(s, 200);

    // Before a reconcile the new pod knows nothing of the second task.
    let (s, _) = new
        .call(
            &a,
            "/api/instances/tasks/status",
            "task.status",
            json!({"task_id": second}),
        )
        .await;
    assert_eq!(s, 404);
    assert_eq!(
        new.state.reconcile().await.unwrap(),
        2,
        "one adopted, one refreshed"
    );
    let (_, v) = new
        .call(&b, "/api/instances/inbox", "inbox.claim", json!({"max": 4}))
        .await;
    let ids: Vec<&str> = v["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["task_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec![second.as_str()], "only the queued task");
    let (s, v) = new
        .call(
            &a,
            "/api/instances/tasks/status",
            "task.status",
            json!({"task_id": first}),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["state"], "completed");
    assert_eq!(v["result"]["ok"], 1);
}

/// Round 6: a submit whose first write committed but reported an error is refused (503).
/// Another process reconciling at any point never adopts it: the row is pending until
/// accepted, and then tombstoned. A restart does not bring it back either.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_submit_whose_write_committed_never_runs_on_another_process() {
    let a = InstanceKey::from_seed([50; 32]);
    let b = InstanceKey::from_seed([51; 32]);
    let store: Arc<TestStore> = Arc::default();
    let clock = Arc::new(AtomicI64::new(noetl_server::instances::now_ms()));
    let old = start(&[&a, &b], store.clone(), clock.clone()).await;
    let new = start(&[&a, &b], store.clone(), clock.clone()).await;
    for cp in [&old, &new] {
        cp.register(&a, false).await;
        cp.register(&b, true).await;
    }
    store.lose_ack_next.store(1, Ordering::SeqCst);
    let (s, v) = old
        .call(
            &a,
            "/api/instances/tasks/submit",
            "task.submit",
            submit_body(&b),
        )
        .await;
    assert_eq!(s, 503, "{v}");
    assert_eq!(
        store.raw_ids().len(),
        1,
        "the write did commit (as pending)"
    );

    // The other process reconciles before the refusing one has written its tombstone.
    assert_eq!(
        new.state.reconcile().await.unwrap(),
        0,
        "a pending row is not adopted"
    );
    let (_, v) = new
        .call(&b, "/api/instances/inbox", "inbox.claim", json!({"max": 4}))
        .await;
    assert_eq!(task_count(&v), 0, "{v}");

    // The tombstone lands; reconcile, a restart: still nothing to run anywhere.
    assert!(old.state.flush().await);
    assert!(store.raw_ids().is_empty(), "tombstoned");
    new.state.reconcile().await.unwrap();
    let third = start(&[&a, &b], store.clone(), clock).await;
    third.register(&a, false).await;
    third.register(&b, true).await;
    for cp in [&old, &new, &third] {
        let (_, v) = cp
            .call(&b, "/api/instances/inbox", "inbox.claim", json!({"max": 4}))
            .await;
        assert_eq!(task_count(&v), 0, "{v}");
    }
}

/// Round 6: if the accepting write committed but reported an error, its retry confirms it
/// (same revision, idempotent), so the submit is acknowledged and the task runs once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_accepting_write_with_a_lost_ack_is_confirmed_by_its_retry() {
    let a = InstanceKey::from_seed([52; 32]);
    let b = InstanceKey::from_seed([53; 32]);
    let store: Arc<TestStore> = Arc::default();
    let clock = Arc::new(AtomicI64::new(noetl_server::instances::now_ms()));
    let cp = start(&[&a, &b], store.clone(), clock).await;
    cp.register(&a, false).await;
    cp.register(&b, true).await;
    store.lose_ack_at.store(2, Ordering::SeqCst); // the pending write lands; the accept "fails"
    let (s, v) = cp
        .call(
            &a,
            "/api/instances/tasks/submit",
            "task.submit",
            submit_body(&b),
        )
        .await;
    assert_eq!(s, 202, "{v}");
    let rows = store.load().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert!(!rows[0].pending);
    let (_, v) = cp
        .call(&b, "/api/instances/inbox", "inbox.claim", json!({"max": 4}))
        .await;
    assert_eq!(task_count(&v), 1, "{v}");
}

/// Round 6: a tombstone written by one process removes the task from another process's
/// board on its next reconcile, and no later upsert (from a process that still has the
/// task) writes over it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tombstone_propagates_and_is_never_written_over() {
    let a = InstanceKey::from_seed([54; 32]);
    let b = InstanceKey::from_seed([55; 32]);
    let store: Arc<TestStore> = Arc::default();
    let clock = Arc::new(AtomicI64::new(noetl_server::instances::now_ms()));
    let one = start(&[&a, &b], store.clone(), clock.clone()).await;
    let two = start(&[&a, &b], store.clone(), clock.clone()).await;
    for cp in [&one, &two] {
        cp.register(&a, false).await;
        cp.register(&b, true).await;
    }
    let (s, v) = one
        .call(
            &a,
            "/api/instances/tasks/submit",
            "task.submit",
            submit_body(&b),
        )
        .await;
    assert_eq!(s, 202, "{v}");
    let id = v["task_id"].as_str().unwrap().to_string();
    assert_eq!(two.state.reconcile().await.unwrap(), 1, "adopted");

    // Process one retires it (refusal or prune: both are a discard + tombstone).
    one.state.board.lock().unwrap().discard(&id);
    assert!(one.state.flush().await);
    assert!(store.load().await.unwrap().is_empty());

    // Process two still has it and claims it: that write must not resurrect the row.
    let (_, v) = two
        .call(&b, "/api/instances/inbox", "inbox.claim", json!({"max": 4}))
        .await;
    assert_eq!(task_count(&v), 1, "two had not reconciled yet: {v}");
    assert!(two.state.flush().await);
    assert!(store.load().await.unwrap().is_empty(), "the tombstone held");
    let row = store.inner.row(&id).unwrap();
    assert!(row.deleted_ms.is_some());

    // Two's reconcile drops it: unknown there now.
    assert!(two.state.reconcile().await.unwrap() >= 1);
    let (s, _) = two
        .call(
            &a,
            "/api/instances/tasks/status",
            "task.status",
            json!({"task_id": id}),
        )
        .await;
    assert_eq!(s, 404);
}

/// Round 6: a pending row never accepted (its process died mid-submit) is never restored or
/// adopted and is collected after `PENDING_GC_MS`; tombstones are collected after
/// `TOMBSTONE_GC_MS`, at most `GC_BATCH` rows per pass.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stale_pending_rows_and_old_tombstones_are_collected_in_bounded_batches() {
    use noetl_server::instances::store::{GC_BATCH, PENDING_GC_MS, TOMBSTONE_GC_MS};
    let store: Arc<MemStore> = Arc::default();
    let t0 = 1_000_000_000_000i64;
    store.clock_ms.store(t0, Ordering::SeqCst);

    // A process writes a pending submit and dies before accepting it.
    let mut dead = bare_state();
    dead.store = Some(store.clone());
    let orphan = held_task(&dead, "ni-0000000000000000000000000000000b");
    assert!(dead.flush().await);
    assert!(store.row(&orphan).unwrap().stored.pending);
    drop(dead);

    let mut live = bare_state();
    live.store = Some(store.clone());
    assert_eq!(live.restore().await.unwrap(), 0, "not restored");
    assert_eq!(live.reconcile().await.unwrap(), 0, "not adopted");
    assert_eq!(live.collect_garbage().await.unwrap(), 0, "too young");
    store
        .clock_ms
        .store(t0 + PENDING_GC_MS + 1, Ordering::SeqCst);
    assert_eq!(live.collect_garbage().await.unwrap(), 1);
    assert!(store.row(&orphan).is_none(), "collected, never run");

    // Tombstones: more than one batch of them.
    let n = GC_BATCH as usize + 5;
    for i in 0..n {
        live.board.lock().unwrap().discard(&format!("rt-gone-{i}"));
    }
    assert!(live.flush().await);
    assert_eq!(store.rows.lock().unwrap().len(), n);
    assert_eq!(live.collect_garbage().await.unwrap(), 0, "too young");
    store
        .clock_ms
        .store(t0 + PENDING_GC_MS + TOMBSTONE_GC_MS + 2, Ordering::SeqCst);
    assert_eq!(
        live.collect_garbage().await.unwrap(),
        GC_BATCH as u64,
        "bounded"
    );
    assert_eq!(live.collect_garbage().await.unwrap(), 5);
    assert!(store.rows.lock().unwrap().is_empty());
}
