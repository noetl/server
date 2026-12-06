//! **NoETL instances: register, discover, hand off work** (noetl/ai-meta#544 item 9; RFC
//! ai-meta#539 Phases 3-4).
//!
//! A NoETL *instance* is any NoETL that runs playbooks: a laptop `noetl` CLI, an edge
//! `noetl subscribe` daemon, or a whole server + worker cluster (through a sidecar). Each has
//! an ML-DSA-87 key and an id derived from it ([`identity`]). This module lets them:
//!
//! 1. **register** with a control plane, outbound, on a timer that doubles as the heartbeat;
//! 2. **discover** each other by capability, pool, site, label, playbook or liveness;
//! 3. **hand off** a playbook run to a peer, which **pulls** it from its inbox, runs it and
//!    posts the result back, so the peer needs no inbound connectivity.
//!
//! The control plane also projects who registered, what each can run and who handed work to
//! whom into ehgraph `noetl-cluster` ([`graph`]), when that writer is armed.
//!
//! # Routes
//!
//! Every instance route is a `POST` of a [`identity::SignedEnvelope`]. The signature is the
//! authentication, and the signed payload names the route's purpose, this control plane's
//! audience, a timestamp and a nonce, so a captured request cannot be replayed, re-aimed at
//! another route or sent to another control plane ([`gate`]).
//!
//! | Route | Purpose | Who |
//! |---|---|---|
//! | `POST /api/instances/register` | `register` | any trusted instance |
//! | `POST /api/instances/deregister` | `deregister` | itself |
//! | `POST /api/instances/discover` | `discover` | a live registered instance |
//! | `POST /api/instances/tasks/submit` | `task.submit` | a live registered instance |
//! | `POST /api/instances/inbox` | `inbox.claim` | the target, long-polling |
//! | `POST /api/instances/tasks/result` | `task.result` | the target |
//! | `POST /api/instances/tasks/status` | `task.status` | the submitter or the target |
//! | `GET /api/runtime/instances` | — | operators and the orchestrator, behind the internal-token gate |
//!
//! # Default OFF
//!
//! Nothing is mounted unless [`REGISTRY_ENV`] is exactly `true`. When it is, the default
//! trust admits **nobody** until their ids are listed in `NOETL_INSTANCE_TRUSTED_IDS`
//! (or `NOETL_INSTANCE_TRUST=open`, for kind and local development).
//!
//! The task board survives a restart only with `NOETL_INSTANCE_STORE=postgres` ([`store`]).
//! `NOETL_INSTANCE_TRUST=enroll` adds one-time enrollment tokens to the allowlist ([`enroll`]).
//! `NOETL_INSTANCE_PUSH=true` pushes new tasks to `reach: push` instances ([`InstanceState::push_task`]).

// The handlers return an early `Response` as their error, which is what axum hands back
// anyway; boxing it would only add an allocation per refusal.
#![allow(clippy::result_large_err)]

pub mod enroll;
pub mod gate;
pub mod graph;
pub mod identity;
pub mod registry;
pub mod store;
pub mod tasks;

#[cfg(test)]
mod enroll_race_tests;
#[cfg(test)]
mod trust_filter_tests;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path, Query as QueryParams, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::Notify;

use crate::handlers::agent_endpoint::{
    deliver_callback, new_callback_token, CallbackPolicy, WatchTiming,
};
use gate::{Admitted, Gate, Refusal};
use graph::GraphSink;
use identity::SignedEnvelope;
use registry::{Capabilities, Query, Registry, Upsert};
use tasks::{Board, Completion, NewTask, PlaybookRef};

/// Mounts the instance routes. Strict `== "true"`.
pub const REGISTRY_ENV: &str = noetl_orchestrate_core::dsl::INSTANCE_REGISTRY_ENV;
/// Push delivery to `reach: push` instances. Strict `== "true"`.
pub const PUSH_ENV: &str = "NOETL_INSTANCE_PUSH";
/// Origins (`scheme://host[:port]`, comma-separated) a push may go to. Empty = none.
pub const PUSH_ORIGINS_ENV: &str = "NOETL_INSTANCE_PUSH_ORIGINS";
/// Most pushes in flight at once, server-wide (1..=1024, default
/// [`DEFAULT_PUSH_CONCURRENCY`]). A submit that finds them all busy is not pushed; its task
/// waits in the pull inbox.
pub const PUSH_CONCURRENCY_ENV: &str = "NOETL_INSTANCE_PUSH_CONCURRENCY";
pub const DEFAULT_PUSH_CONCURRENCY: usize = 32;

/// [`PUSH_CONCURRENCY_ENV`]'s value: unset or unparsable is the default, otherwise clamped
/// to 1..=1024.
pub fn push_concurrency(value: Option<&str>) -> usize {
    value
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_PUSH_CONCURRENCY)
        .clamp(1, 1024)
}

/// Allowed push origins that are plain `http://` to a host other than loopback: the push
/// bearer and the task payload would cross the network unencrypted.
pub fn cleartext_push_origins(policy: &CallbackPolicy) -> Vec<String> {
    policy
        .origins()
        .iter()
        .filter(|o| {
            let Ok(u) = reqwest::Url::parse(o) else {
                return false;
            };
            let host = u.host_str().unwrap_or("").trim_matches(['[', ']']);
            let loopback = host.eq_ignore_ascii_case("localhost")
                || host
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback());
            u.scheme() == "http" && !loopback
        })
        .cloned()
        .collect()
}

/// The push endpoint check: [`CallbackPolicy`]'s rules, diagnostics naming
/// [`PUSH_ORIGINS_ENV`].
pub fn check_push_endpoint(
    policy: &CallbackPolicy,
    endpoint: &str,
) -> Result<reqwest::Url, String> {
    policy.check_named(endpoint, "push endpoint", PUSH_ORIGINS_ENV)
}
/// Longest inbox long-poll the server will hold open.
pub const MAX_WAIT_MS: u64 = 25_000;
/// How often expiries, forgetting, the store reconcile and the graph sweep run.
pub const SWEEP_EVERY: Duration = Duration::from_secs(15);
/// Default [`InstanceState::store_timeout`].
pub const STORE_TIMEOUT: Duration = Duration::from_secs(10);
/// The body of every 503 the enrollment admin routes answer for a store failure (mint, list,
/// a revoke whose tombstone did not land). Fixed on purpose: the store's own error (Postgres
/// text, constraint and table names, SQLSTATEs) is logged server-side, never sent back.
pub const STORE_UNAVAILABLE: &str = "instance store unavailable; retry";
/// A revocation tombstone that has failed to write this many sweeps in a row (one minute at
/// [`SWEEP_EVERY`]) is logged once at ERROR; every failed retry is also counted as
/// `noetl_instance_total{outcome="revoke_retry_failed"}`.
pub const REVOKE_RETRY_ALERT_AFTER: u32 = 4;

pub fn registry_enabled() -> bool {
    std::env::var(REGISTRY_ENV).ok().as_deref() == Some("true")
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Everything the routes share. Cheap to clone.
#[derive(Clone)]
pub struct InstanceState {
    pub gate: Arc<Gate>,
    pub registry: Arc<Mutex<Registry>>,
    pub board: Arc<Mutex<Board>>,
    wakers: Arc<Mutex<HashMap<String, Arc<Notify>>>>,
    pub graph: Option<(Arc<dyn GraphSink>, String)>,
    /// This control plane's id in the graph.
    pub control_id: String,
    pub callbacks: CallbackPolicy,
    pub timing: WatchTiming,
    pub http: reqwest::Client,
    /// Overridable clock, for tests.
    pub clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    /// The durable inbox, when `NOETL_INSTANCE_STORE=postgres`.
    pub store: Option<Arc<dyn store::TaskStore>>,
    /// Enrollment tokens and enrolled ids, when `NOETL_INSTANCE_TRUST=enroll`.
    pub enrollments: Option<Arc<dyn enroll::EnrollStore>>,
    /// Push delivery: the origins a push may reach. `None` = push off.
    pub push: Option<CallbackPolicy>,
    /// Pushes in flight, server-wide ([`PUSH_CONCURRENCY_ENV`]). A submit takes a permit
    /// without waiting before it spawns its push, and the push holds it to the end.
    pub push_permits: Arc<tokio::sync::Semaphore>,
    /// Serialises [`InstanceState::flush`]: take, write and put-back run as one step, so
    /// a flush that finds nothing to take knows every earlier write has finished.
    flush_lock: Arc<tokio::sync::Mutex<()>>,
    /// Longest a single store write (or reconcile read) may take while the flush lock is
    /// held; past it the write counts as failed and its changes are kept for the next one.
    pub store_timeout: Duration,
    /// The store's clock at the last restore or reconcile (ms), so the next reconcile reads
    /// only rows updated since. `i64::MIN` until the first read.
    reconciled_at: Arc<std::sync::atomic::AtomicI64>,
    /// Serialises enroll, revoke and the enrolled-set reconcile in this process, so a
    /// reconcile cannot put back an id a revoke has just removed, and an enroll's store
    /// write and its gate insert are one step against a revoke.
    enroll_lock: Arc<tokio::sync::Mutex<()>>,
    /// Ids revoked here whose tombstone the store has not confirmed, each with how many
    /// sweep retries in a row have failed to write it. They stay untrusted here whatever the
    /// store says, and the sweep retries the tombstone until it lands (alerting after
    /// [`REVOKE_RETRY_ALERT_AFTER`] failures).
    unconfirmed_revokes: Arc<Mutex<HashMap<String, u32>>>,
    /// The operator bearer (`NOETL_INTERNAL_API_TOKEN`) the enrollment admin routes require
    /// **whatever the internal auth gate's mode** (see [`require_admin`]). `None` or blank:
    /// those routes answer 503. Held here rather than read per request so tests can set it
    /// without touching the process environment. Never logged.
    pub admin_token: Option<String>,
    /// `Some(ms)` when the enrolled set is shared with other servers (Postgres): enrolled
    /// ids are trusted only within `ms` of the last successful read of the set. `None`
    /// (one process, memory) never goes stale.
    pub enroll_stale_ms: Option<i64>,
    /// Test hook (unit tests only; not in a production build). When set, every acquisition
    /// of the enroll lock sends `(site, contended)`: `contended` is `true` when the first
    /// poll of the lock future returned `Pending` (the caller is already queued behind the
    /// holder; sent before it waits), `false` when the lock was taken at once. Lets a test
    /// prove an enroll waited on a revoke without sleeping.
    #[cfg(test)]
    enroll_lock_probe: Option<tokio::sync::mpsc::UnboundedSender<(&'static str, bool)>>,
}

impl InstanceState {
    pub fn new(gate: Gate, registry: Registry, board: Board) -> Self {
        InstanceState {
            gate: Arc::new(gate),
            registry: Arc::new(Mutex::new(registry)),
            board: Arc::new(Mutex::new(board)),
            wakers: Arc::default(),
            graph: None,
            control_id: crate::runtime_registry::self_id(),
            callbacks: CallbackPolicy::default(),
            timing: WatchTiming::default(),
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(10))
                .build()
                .unwrap_or_default(),
            clock: Arc::new(now_ms),
            store: None,
            enrollments: None,
            flush_lock: Arc::default(),
            store_timeout: STORE_TIMEOUT,
            reconciled_at: Arc::new(std::sync::atomic::AtomicI64::new(i64::MIN)),
            push: None,
            push_permits: Arc::new(tokio::sync::Semaphore::new(DEFAULT_PUSH_CONCURRENCY)),
            enroll_lock: Arc::default(),
            unconfirmed_revokes: Arc::default(),
            admin_token: None,
            enroll_stale_ms: None,
            #[cfg(test)]
            enroll_lock_probe: None,
        }
    }

    /// Is `id` trusted right now: statically (allowlist or `open`), or enrolled while the
    /// enrolled set is fresh? Every reader of the registry that lists an instance or picks
    /// one to talk to filters by this, so a registration outliving its trust (a stale
    /// enrolled set, or a revoke not yet swept) is neither discoverable nor contacted.
    /// The registration itself is kept: once the set is read again the id is visible again
    /// without re-registering.
    pub fn is_trusted(&self, id: &str) -> bool {
        self.gate.is_trusted(id, self.now())
    }

    /// Take the enroll lock. `site` names the caller for the unit-test probe.
    #[cfg(not(test))]
    async fn lock_enroll(&self, _site: &'static str) -> tokio::sync::OwnedMutexGuard<()> {
        self.enroll_lock.clone().lock_owned().await
    }

    /// Take the enroll lock, reporting `(site, contended)` to the probe when one is set.
    #[cfg(test)]
    async fn lock_enroll(&self, site: &'static str) -> tokio::sync::OwnedMutexGuard<()> {
        let fut = self.enroll_lock.clone().lock_owned();
        let Some(probe) = &self.enroll_lock_probe else {
            return fut.await;
        };
        // Poll the lock future once so `contended = true` is reported only after this caller
        // is queued on the mutex (tokio's mutex is fair: a waiter registered here gets the
        // lock before any later `lock`), then wait on that same future.
        let mut fut = std::pin::pin!(fut);
        let first = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(match std::future::Future::poll(fut.as_mut(), cx) {
                std::task::Poll::Ready(g) => Some(g),
                std::task::Poll::Pending => None,
            })
        })
        .await;
        match first {
            Some(g) => {
                let _ = probe.send((site, false));
                g
            }
            None => {
                let _ = probe.send((site, true));
                fut.await
            }
        }
    }

    /// Push one queued task to its `reach: push` target. Best effort: the task is claimed,
    /// POSTed to the target's endpoint with its push bearer, and released back to the inbox
    /// if the target does not answer 2xx. The target's result arrives the usual way.
    pub async fn push_task(&self, to: &str, task_id: &str) {
        let Some(policy) = &self.push else {
            return;
        };
        // A revoked (or, with a stale enrolled set, unconfirmed) target gets nothing pushed,
        // even if this server still holds its registration until the next sweep.
        if !self.gate.is_trusted(to, self.now()) {
            return;
        }
        let Some((endpoint, token)) = self.push_target(to) else {
            return;
        };
        let url = match check_push_endpoint(policy, &endpoint) {
            Ok(u) => u,
            Err(e) => {
                tracing::info!(instance_id = %to, error = %e, "push skipped: endpoint origin not allowed; the task waits in the inbox");
                return;
            }
        };
        let claimed = self
            .board
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .claim_one(to, task_id, self.now());
        let Some(c) = claimed else {
            return; // pulled already
        };
        self.flush().await;
        // The flush awaited the store, and a revoke, a deregister or a renewal with another
        // endpoint or reach may have run meanwhile. So everything is checked again here,
        // with no await between this and the send: trust (under the board lock, the same
        // pairing as `inbox`: a revoke takes trust first, then fails the id's tasks under
        // this lock), that our claim is still the task's, and that the target is still a
        // live push registration with the same endpoint and bearer.
        let still = {
            let board = self.board.lock().unwrap_or_else(|p| p.into_inner());
            self.gate.is_trusted(to, self.now()) && board.claim_is_current(task_id, &c.claim_id)
        } && self.push_target(to).as_ref() == Some(&(endpoint.clone(), token.clone()));
        if !still {
            crate::metrics::record_instance("push_deferred");
            tracing::info!(%task_id, instance_id = %to, "push not sent: the target was revoked, deregistered or changed while the claim was stored; the task is back in the inbox");
            self.board
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .release(task_id, &c.claim_id);
            self.flush().await;
            self.waker(to).notify_waiters();
            return;
        }
        let sent = self
            .http
            .post(url)
            .bearer_auth(&token)
            .json(&json!({"tasks": [c]}))
            .send()
            .await;
        match sent {
            Ok(r) if r.status().is_success() => {
                crate::metrics::record_instance("task_pushed");
                tracing::info!(%task_id, instance_id = %to, "instance task pushed");
            }
            other => {
                let why = match other {
                    Ok(r) => format!("HTTP {}", r.status()),
                    Err(e) => e.to_string(),
                };
                crate::metrics::record_instance("push_failed");
                tracing::info!(%task_id, instance_id = %to, error = %why, "push failed; the task is back in the inbox");
                self.board
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .release(task_id, &c.claim_id);
                self.flush().await;
                self.waker(to).notify_waiters();
            }
        }
    }

    /// `(endpoint, push bearer)` of `to` when it holds a live `reach: push` registration.
    fn push_target(&self, to: &str) -> Option<(String, String)> {
        let r = self.registry.lock().unwrap_or_else(|p| p.into_inner());
        if !r.is_live(to, self.now()) || !self.is_trusted(to) {
            return None;
        }
        let rec = r.get(to)?;
        let ep = rec.capabilities.endpoint.clone()?;
        let tok = rec.push_token.clone()?;
        (rec.capabilities.reach == registry::Reach::Push).then_some((ep, tok))
    }

    /// Bound a store call by [`InstanceState::store_timeout`].
    async fn timed<T>(
        &self,
        what: &str,
        f: impl std::future::Future<Output = Result<T, String>>,
    ) -> Result<T, String> {
        match tokio::time::timeout(self.store_timeout, f).await {
            Ok(r) => r,
            Err(_) => Err(format!(
                "{what} timed out after {} ms",
                self.store_timeout.as_millis()
            )),
        }
    }

    /// Make the gate's enrolled set match the store: start-up, then every sweep. First
    /// retries tombstones for revocations the store has not confirmed; then reads the live
    /// enrollments and replaces the set (minus any revocation still unconfirmed), so ids
    /// enrolled on another server become trusted here and ids revoked there stop being
    /// trusted. On success, extends how long the set is trusted
    /// ([`InstanceState::enroll_stale_ms`]). Returns how many ids are enrolled.
    ///
    /// Every id this server holds a registration or an unfinished task for that is trusted
    /// neither by the static allowlist nor by the set just read (revoked, here or on another
    /// server, now or earlier) gets what `revoke_route` does locally: its registration is
    /// dropped and its unfinished tasks here fail, with callbacks. This runs on every
    /// successful read (level-triggered), not only for ids that just left the set. The trust
    /// goes first (the set is replaced before the board is touched, see `submit`), and the
    /// flush and callbacks run after the enroll lock is released so a slow callback cannot
    /// hold up enrollments.
    pub async fn reconcile_enrolled(&self) -> Result<usize, String> {
        let Some(book) = self.enrollments.clone() else {
            return Ok(0);
        };
        let (n, failed) = self.reconcile_enrolled_locked(book).await?;
        self.finish_failed(failed).await;
        Ok(n)
    }

    async fn reconcile_enrolled_locked(
        &self,
        book: Arc<dyn enroll::EnrollStore>,
    ) -> Result<(usize, Vec<tasks::Task>), String> {
        let _serial = self.lock_enroll("reconcile").await;
        let pending: Vec<String> = self
            .unconfirmed_revokes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .keys()
            .cloned()
            .collect();
        for id in pending {
            match self
                .timed("writing a revocation", book.revoke(&id, self.now()))
                .await
            {
                Ok(_) => {
                    self.unconfirmed_revokes
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .remove(&id);
                    tracing::info!(instance_id = %id, "instance enrollment: revocation now stored");
                }
                Err(e) => {
                    // Until this lands, every OTHER server keeps trusting the id, so this is
                    // the alert signal: a counter per failed retry (rate-alertable), and one
                    // ERROR once the same revoke has failed several sweeps in a row.
                    crate::metrics::record_instance("revoke_retry_failed");
                    let failures = {
                        let mut u = self
                            .unconfirmed_revokes
                            .lock()
                            .unwrap_or_else(|p| p.into_inner());
                        let n = u.entry(id.clone()).or_insert(0);
                        *n += 1;
                        *n
                    };
                    if failures == REVOKE_RETRY_ALERT_AFTER {
                        tracing::error!(instance_id = %id, error = %e, consecutive_failures = failures,
                            "instance enrollment: revocation still not stored after repeated sweeps; other servers keep trusting this id until it lands");
                    } else {
                        tracing::warn!(instance_id = %id, error = %e, consecutive_failures = failures,
                            "instance enrollment: revocation still not stored; retrying next sweep")
                    }
                }
            }
        }
        let read_at = self.now();
        let all = self
            .timed("reading the enrolled instances", book.list())
            .await?;
        let n = all.len();
        let mut ids: std::collections::HashSet<String> =
            all.into_iter().map(|e| e.instance_id).collect();
        for id in self
            .unconfirmed_revokes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .keys()
        {
            ids.remove(id);
        }
        self.gate.set_enrolled(ids.clone());
        if let Some(ms) = self.enroll_stale_ms {
            self.gate.enrolled_fresh_until(read_at.saturating_add(ms));
        }
        // Level-triggered, not just the ids that left the set since the last read: every id
        // this server holds work or a registration for that is trusted neither statically
        // nor by the set just read is dropped. That also catches a task adopted from the
        // task store after its target's revocation was already seen here (see `sweep_once`),
        // and a registration that slipped past a revoke.
        //
        // Not covered: a task adopted between two sweeps for an id that was revoked and
        // enrolled again (with a token minted after the revoke) inside that window is not
        // failed, and its target may run it, since by then the id is trusted again.
        let mut failed = Vec::new();
        for id in self.held_ids() {
            if self.gate.trust.admits(&id) || ids.contains(&id) {
                continue;
            }
            let f = self.drop_revoked(&id);
            tracing::info!(instance_id = %id, failed_tasks = f.len(), "instance not trusted (revoked): registration dropped and tasks failed here");
            failed.extend(f);
        }
        Ok((n, failed))
    }

    /// Every id this server holds a registration for or an unfinished task addressed to.
    fn held_ids(&self) -> std::collections::BTreeSet<String> {
        let mut out: std::collections::BTreeSet<String> = self
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .ids()
            .collect();
        out.extend(
            self.board
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .unfinished_targets(),
        );
        out
    }

    /// A revoked id (its trust already gone from the gate): drop its registration and fail
    /// its unfinished tasks. Returns the failed tasks for [`InstanceState::finish_failed`].
    fn drop_revoked(&self, id: &str) -> Vec<tasks::Task> {
        self.registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .deregister(id);
        self.board
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .fail_target(id, &format!("instance {id} was revoked"), self.now())
    }

    /// Store the failures [`InstanceState::drop_revoked`] made and send their callbacks. Not
    /// under the enroll lock.
    async fn finish_failed(&self, failed: Vec<tasks::Task>) {
        if failed.is_empty() {
            return;
        }
        self.flush().await;
        for t in failed {
            self.send_callback(&t.task_id).await;
        }
    }

    /// Collect old revocation tombstones and dead tokens (bounded). Every sweep.
    pub async fn collect_enroll_garbage(&self) -> Result<u64, String> {
        let Some(book) = self.enrollments.clone() else {
            return Ok(0);
        };
        self.timed(
            "collecting enrollment rows",
            book.gc(enroll::REVOKE_GC_MS, self.now(), enroll::ENROLL_GC_BATCH),
        )
        .await
    }

    /// Write the board's changes through to the durable store. True when there is no store,
    /// nothing changed, or the write landed; on failure the changes are kept for the next
    /// write.
    ///
    /// Flushes are serialised. Without that, one flush could take a task's change and still
    /// be writing it when a second flush found nothing to take and reported success, so a
    /// submit was acknowledged before (or without) its row being stored. Holding the lock
    /// across take, write and put-back means: when a flush returns, every change taken
    /// before it is either stored or back on the board ([`Board::needs_write`]).
    pub async fn flush(&self) -> bool {
        self.flush_then(|_| ()).await.0
    }

    /// [`InstanceState::flush`], then `after` on the board while the flush lock is still
    /// held, so no other write can take or put back a change in between. The submit handler
    /// uses it to decide, per task, whether its row is durable.
    ///
    /// Cancellation-safe: the take, write, put-back and `after` run on their own task,
    /// spawned before this returns, so a caller dropped mid-write (a client disconnect)
    /// neither loses the changes it took nor leaves its submit held; the spawned task runs
    /// to the end either way.
    pub fn flush_then<R, F>(&self, after: F) -> impl std::future::Future<Output = (bool, R)>
    where
        F: FnOnce(&mut Board) -> R + Send + 'static,
        R: Send + 'static,
    {
        let s = self.clone();
        let h = tokio::spawn(async move { s.flush_then_now(after).await });
        async move {
            match h.await {
                Ok(v) => v,
                Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
                Err(e) => panic!("instance store flush task did not finish: {e}"),
            }
        }
    }

    async fn flush_then_now<R>(&self, after: impl FnOnce(&mut Board) -> R) -> (bool, R) {
        let Some(store) = self.store.clone() else {
            // Nobody takes the changes without a store: drop them so they cannot pile up.
            let mut board = self.board.lock().unwrap_or_else(|p| p.into_inner());
            board.clear_changes();
            return (true, after(&mut board));
        };
        let _serial = self.flush_lock.lock().await;
        let changes = self
            .board
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take_changes();
        let ok = if changes.is_empty() {
            true
        } else {
            let written =
                match tokio::time::timeout(self.store_timeout, store.write(&changes)).await {
                    Ok(r) => r,
                    Err(_) => Err(format!(
                        "timed out after {} ms",
                        self.store_timeout.as_millis()
                    )),
                };
            match written {
                Ok(()) => true,
                Err(e) => {
                    crate::metrics::record_instance("store_failed");
                    tracing::warn!(error = %e, "instance task store write failed; retrying with the next write");
                    self.board
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .retry_changes(&changes);
                    false
                }
            }
        };
        let r = after(&mut self.board.lock().unwrap_or_else(|p| p.into_inner()));
        (ok, r)
    }

    /// Pick up rows another process wrote since the last read: tasks this board has never
    /// seen are adopted (queued ones become claimable here), and tasks it has with an older
    /// revision and no unwritten change of its own are refreshed. Runs every sweep, so a
    /// rolling replacement's old pod and new pod converge on the table within
    /// [`SWEEP_EVERY`]. Holds the flush lock, so no write of ours interleaves with it.
    /// Returns how many tasks it adopted or refreshed.
    pub async fn reconcile(&self) -> Result<usize, String> {
        let Some(store) = self.store.clone() else {
            return Ok(0);
        };
        let _serial = self.flush_lock.lock().await;
        let since = self.reconciled_at.load(std::sync::atomic::Ordering::SeqCst);
        let since = (since != i64::MIN).then_some(since);
        let loaded = match tokio::time::timeout(self.store_timeout, store.load_since(since)).await {
            Ok(r) => r?,
            Err(_) => return Err("reading noetl.instance_tasks timed out".into()),
        };
        let db_now = loaded.now_ms;
        let (n, wake) = self
            .board
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .reconcile(loaded.rows, &loaded.deleted);
        if db_now > 0 {
            self.reconciled_at
                .store(db_now, std::sync::atomic::Ordering::SeqCst);
        }
        for to in wake {
            self.waker(&to).notify_waiters();
        }
        if n > 0 {
            crate::metrics::instance_total()
                .with_label_values(&["store_reconciled"])
                .inc_by(n as u64);
            tracing::info!(
                tasks = n,
                "instance inbox: picked up tasks another process wrote"
            );
        }
        Ok(n)
    }

    /// Collect old tombstones and pending rows never accepted (bounded: at most
    /// [`store::GC_BATCH`] rows). Runs every sweep. Returns how many rows went.
    pub async fn collect_garbage(&self) -> Result<u64, String> {
        let Some(store) = self.store.clone() else {
            return Ok(0);
        };
        let gc = store.gc(
            store::PENDING_GC_MS,
            store::TOMBSTONE_GC_MS,
            store::GC_BATCH,
        );
        match tokio::time::timeout(self.store_timeout, gc).await {
            Ok(r) => r,
            Err(_) => Err("collecting noetl.instance_tasks timed out".into()),
        }
    }

    /// Rebuild the board from the durable store. Returns how many tasks came back.
    pub async fn restore(&self) -> Result<usize, String> {
        let Some(store) = self.store.clone() else {
            return Ok(0);
        };
        let loaded = match tokio::time::timeout(self.store_timeout, store.load_since(None)).await {
            Ok(r) => r?,
            Err(_) => {
                return Err(format!(
                    "reading noetl.instance_tasks timed out after {} ms",
                    self.store_timeout.as_millis()
                ))
            }
        };
        if loaded.now_ms > 0 {
            self.reconciled_at
                .store(loaded.now_ms, std::sync::atomic::Ordering::SeqCst);
        }
        let n = self
            .board
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .restore(loaded.rows);
        if n > 0 {
            crate::metrics::instance_total()
                .with_label_values(&["store_restored"])
                .inc_by(n as u64);
        }
        Ok(n)
    }

    pub fn from_env() -> Self {
        let mut s = InstanceState::new(
            Gate::from_env(),
            Registry::from_env(),
            Board::new(tasks::DEFAULT_VISIBILITY_MS),
        );
        s.callbacks = CallbackPolicy::from_env();
        if std::env::var(PUSH_ENV).ok().as_deref() == Some("true") {
            let policy =
                CallbackPolicy::parse(&std::env::var(PUSH_ORIGINS_ENV).unwrap_or_default());
            for origin in cleartext_push_origins(&policy) {
                tracing::warn!(%origin, "{PUSH_ORIGINS_ENV} allows a plain http:// origin that is not loopback: push bearers and task payloads to it travel unencrypted");
            }
            s.push = Some(policy);
            let n = push_concurrency(std::env::var(PUSH_CONCURRENCY_ENV).ok().as_deref());
            s.push_permits = Arc::new(tokio::sync::Semaphore::new(n));
        }
        s.admin_token = std::env::var(crate::auth_gate::TOKEN_ENV).ok();
        s.graph = graph::writer_from_env().map(|(sink, ns)| (Arc::from(sink), ns));
        s
    }

    /// The state's clock (ms); [`now_ms`] in production.
    pub fn now(&self) -> i64 {
        (self.clock)()
    }

    fn waker(&self, id: &str) -> Arc<Notify> {
        let mut w = self.wakers.lock().unwrap_or_else(|p| p.into_inner());
        w.entry(id.to_string()).or_default().clone()
    }

    fn admit(&self, env: &SignedEnvelope, purpose: &str) -> Result<Admitted, Response> {
        self.gate.admit(env, purpose, self.now()).map_err(|r| {
            crate::metrics::record_instance("refused");
            tracing::info!(purpose, status = r.status, reason = %r.reason, "instance request refused");
            refusal(r)
        })
    }

    /// Admit, and require the caller to hold a live registration.
    fn admit_live(&self, env: &SignedEnvelope, purpose: &str) -> Result<Admitted, Response> {
        let a = self.admit(env, purpose)?;
        let live = self
            .registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_live(&a.instance_id, self.now());
        if !live {
            return Err(error(
                StatusCode::FORBIDDEN,
                "register (and keep heartbeating) before using this route",
            ));
        }
        Ok(a)
    }

    fn write_graph(&self, batches: Vec<Value>) {
        let Some((sink, _)) = self.graph.clone() else {
            return;
        };
        tokio::spawn(async move {
            for b in batches {
                match sink.call("graph.upsert", b).await {
                    Ok(_) => crate::metrics::record_instance("graph_written"),
                    Err(e) => {
                        crate::metrics::record_instance("graph_failed");
                        tracing::warn!(error = %e, "instance graph write failed; the registry is unaffected");
                    }
                }
            }
        });
    }

    /// One sweep: expire overdue tasks (and send their callbacks), forget long-gone instances,
    /// and deactivate lapsed ones in the graph.
    pub async fn sweep_once(&self) {
        let now = self.now();
        let expired = self
            .board
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .expire(now);
        for t in expired {
            crate::metrics::record_instance("task_expired");
            self.send_callback(&t.task_id).await;
        }
        self.board
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .prune(now);
        self.flush().await;
        if let Err(e) = self.reconcile().await {
            crate::metrics::record_instance("store_failed");
            tracing::warn!(error = %e, "instance task store reconcile failed; retrying next sweep");
        }
        match self.collect_garbage().await {
            Ok(0) => {}
            Ok(n) => tracing::debug!(
                rows = n,
                "instance task store: collected old tombstones and pending rows"
            ),
            Err(e) => {
                tracing::warn!(error = %e, "instance task store GC failed; retrying next sweep")
            }
        }
        // After the task-store reconcile, so a task adopted from the store in this sweep for
        // a target that is no longer trusted is failed in this same sweep.
        if let Err(e) = self.reconcile_enrolled().await {
            crate::metrics::record_instance("store_failed");
            tracing::warn!(error = %e, "instance enrollment: could not re-read the enrolled set; retrying next sweep (enrolled ids stop being trusted if this persists)");
        }
        if let Err(e) = self.collect_enroll_garbage().await {
            tracing::warn!(error = %e, "instance enrollment GC failed; retrying next sweep");
        }
        let ttl = {
            let mut r = self.registry.lock().unwrap_or_else(|p| p.into_inner());
            r.forget_expired(now);
            r.ttl_ms
        };
        // Deactivation is by lease age only, not trust: a peer hidden because the enrolled set
        // is stale (or revoked) keeps an active graph node until it is unseen for a full TTL.
        if let Some((sink, ns)) = &self.graph {
            if let Err(e) = sink
                .call("graph.deactivate", graph::sweep(ns, now - ttl, now))
                .await
            {
                if sweep_found_nothing(&e) {
                    // The namespace appears with the first registration's projection; until
                    // then there is nothing to deactivate.
                    tracing::debug!("instance graph sweep: no topology namespace yet");
                } else {
                    tracing::warn!(error = %e, "instance graph sweep failed");
                }
            }
        }
    }

    async fn send_callback(&self, task_id: &str) {
        let due = self
            .board
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take_reply(task_id);
        if let Some(((url, token), view)) = due {
            let ok = deliver_callback(&self.http, &url, &token, task_id, &view, &self.timing).await;
            crate::metrics::record_instance(if ok {
                "callback_delivered"
            } else {
                "callback_failed"
            });
        }
    }
}

/// A sweep error that only means "nothing has been written here yet": ehgraph answers
/// `NOT_FOUND` for a namespace no upsert has created. Not a failure, so not a WARN every
/// sweep (2026-11-10: prod logged one per 15 s while no instance had registered).
fn sweep_found_nothing(e: &str) -> bool {
    serde_json::from_str::<Value>(e).is_ok_and(|v| {
        v["code"] == "NOT_FOUND"
            && v["message"]
                .as_str()
                .is_some_and(|m| m.starts_with("namespace ") && m.ends_with(" not found"))
    })
}

#[cfg(test)]
mod sweep_tests {
    use super::sweep_found_nothing;

    #[test]
    fn a_missing_namespace_is_not_a_sweep_failure_but_other_errors_are() {
        assert!(sweep_found_nothing(
            r#"{"code":"NOT_FOUND","message":"namespace topology not found"}"#
        ));
        assert!(!sweep_found_nothing(
            r#"{"code":"NOT_FOUND","message":"node instance:x not found"}"#
        ));
        assert!(!sweep_found_nothing(
            r#"{"code":"UNAUTHORIZED","message":"unknown credential"}"#
        ));
        assert!(!sweep_found_nothing("connection reset"));
    }
}

#[cfg(test)]
mod register_tests {
    use super::*;

    fn enrolled_state(id: &str) -> InstanceState {
        let mut gate = Gate::new(gate::Trust::Allowlist(Default::default()), "noetl", 120_000);
        gate.enroll = true;
        let mut s = InstanceState::new(gate, Registry::new(60_000, 100), Board::new(30_000));
        s.enrollments = Some(Arc::new(enroll::MemEnroll::default()));
        s.gate.enroll_id(id);
        s
    }

    fn admitted(id: &str) -> Admitted {
        Admitted {
            instance_id: id.into(),
            public_key_b64: "pk".into(),
            body: json!({"runtime_kind": "cli", "version": "noetl-cli/6.0.0", "site": "lab"}),
        }
    }

    /// The interleaving the gate check alone misses: admitted while trusted, then a revoke
    /// runs completely (gate, then deregister) before the registry upsert. The re-check
    /// under the registry lock refuses it and leaves no record.
    #[tokio::test]
    async fn a_register_admitted_before_a_revoke_does_not_survive_it() {
        let id = "ni-r1";
        let s = enrolled_state(id);
        assert_eq!(register_admitted(&s, admitted(id)).status(), StatusCode::OK);
        assert!(s.registry.lock().unwrap().get(id).is_some());

        // A second register is admitted (trusted at the gate)...
        let a = admitted(id);
        // ...then the revoke: gate first, then the registry.
        assert!(s.gate.revoke_id(id));
        s.drop_revoked(id);
        assert_eq!(register_admitted(&s, a).status(), StatusCode::FORBIDDEN);
        assert!(
            s.registry.lock().unwrap().get(id).is_none(),
            "the re-check undid the upsert"
        );
    }
}

#[cfg(test)]
mod push_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    const A: &str = "ni-push-a";
    const B: &str = "ni-push-b";

    /// A [`store::MemStore`] whose next write, once armed, stops until the test lets it go.
    #[derive(Default)]
    struct GatedStore {
        inner: store::MemStore,
        armed: AtomicBool,
        entered: Notify,
        proceed: Notify,
    }

    #[async_trait::async_trait]
    impl store::TaskStore for GatedStore {
        async fn write(&self, changes: &tasks::Changes) -> Result<(), String> {
            if self.armed.swap(false, Ordering::SeqCst) {
                self.entered.notify_one();
                self.proceed.notified().await;
            }
            self.inner.write(changes).await
        }
        async fn load(&self) -> Result<Vec<tasks::Stored>, String> {
            self.inner.load().await
        }
        async fn load_since(&self, since: Option<i64>) -> Result<store::Loaded, String> {
            self.inner.load_since(since).await
        }
        async fn gc(&self, p: i64, t: i64, l: i64) -> Result<u64, String> {
            self.inner.gc(p, t, l).await
        }
    }

    /// A push receiver that counts requests.
    async fn receiver() -> (String, Arc<AtomicUsize>) {
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        let app = Router::new().route(
            "/push",
            post(move || {
                let h = h.clone();
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    StatusCode::OK
                }
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        (base, hits)
    }

    fn register_push(s: &InstanceState, endpoint: &str) {
        let caps: Capabilities = serde_json::from_value(json!({
            "runtime_kind": "daemon", "version": "noetl-cli/6.0.0", "site": "home",
            "playbooks": ["edge/*"], "accepts_tasks": true,
            "reach": "push", "endpoint": endpoint,
        }))
        .unwrap();
        s.registry
            .lock()
            .unwrap()
            .upsert(B, "pk", caps, s.now())
            .unwrap();
    }

    async fn state(origins: &str) -> (InstanceState, Arc<GatedStore>, String) {
        let mut gate = Gate::new(gate::Trust::Allowlist(Default::default()), "noetl", 120_000);
        gate.enroll = true;
        let mut s = InstanceState::new(gate, Registry::new(60_000, 100), Board::new(30_000));
        s.gate.enroll_id(B);
        let st = Arc::new(GatedStore::default());
        s.store = Some(st.clone());
        s.push = Some(CallbackPolicy::parse(origins));
        let id = s
            .board
            .lock()
            .unwrap()
            .submit(
                NewTask {
                    from: A.into(),
                    to: B.into(),
                    playbook: PlaybookRef {
                        path: "edge/hello".into(),
                        sha256: None,
                    },
                    payload: json!({}),
                    deadline_ms: Some(60_000),
                    reply: None,
                },
                s.now(),
            )
            .unwrap();
        assert!(s.flush().await);
        (s, st, id)
    }

    /// Run `push_task` with its claim flush stopped, do `during`, then let it finish.
    async fn push_with(s: &InstanceState, st: &GatedStore, id: &str, during: impl FnOnce()) {
        st.armed.store(true, Ordering::SeqCst);
        let (s2, id2) = (s.clone(), id.to_string());
        let push = tokio::spawn(async move { s2.push_task(B, &id2).await });
        st.entered.notified().await;
        during();
        st.proceed.notify_one();
        push.await.unwrap();
    }

    #[tokio::test]
    async fn a_revoke_during_the_claim_flush_stops_the_push() {
        let (rx, hits) = receiver().await;
        let (s, st, id) = state(&rx).await;
        register_push(&s, &format!("{rx}/push"));
        push_with(&s, &st, &id, || {
            assert!(s.gate.revoke_id(B));
            s.drop_revoked(B);
        })
        .await;
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "nothing reached the receiver"
        );
        let board = s.board.lock().unwrap();
        assert_eq!(board.get(B, &id).unwrap().state, tasks::State::Failed);
    }

    #[tokio::test]
    async fn a_deregister_during_the_claim_flush_stops_the_push() {
        let (rx, hits) = receiver().await;
        let (s, st, id) = state(&rx).await;
        register_push(&s, &format!("{rx}/push"));
        push_with(&s, &st, &id, || {
            s.registry.lock().unwrap().deregister(B);
        })
        .await;
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        let pulled = s.board.lock().unwrap().claim(B, 4, s.now());
        assert_eq!(pulled.len(), 1, "released back to the inbox");
        assert_eq!(pulled[0].task_id, id);
    }

    #[tokio::test]
    async fn an_endpoint_change_during_the_claim_flush_sends_nothing_to_the_old_one() {
        let (old, old_hits) = receiver().await;
        let (new, new_hits) = receiver().await;
        let (s, st, id) = state(&format!("{old}, {new}")).await;
        register_push(&s, &format!("{old}/push"));
        push_with(&s, &st, &id, || register_push(&s, &format!("{new}/push"))).await;
        assert_eq!(
            old_hits.load(Ordering::SeqCst),
            0,
            "nothing to the old endpoint"
        );
        assert_eq!(
            new_hits.load(Ordering::SeqCst),
            0,
            "this push was for the old one"
        );
        let pulled = s.board.lock().unwrap().claim(B, 4, s.now());
        assert_eq!(pulled.len(), 1, "released back to the inbox");
    }

    /// Control: with nothing changing during the flush, the push goes out.
    #[tokio::test]
    async fn an_unchanged_target_is_pushed_after_the_flush() {
        let (rx, hits) = receiver().await;
        let (s, st, id) = state(&rx).await;
        register_push(&s, &format!("{rx}/push"));
        push_with(&s, &st, &id, || {}).await;
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(s.board.lock().unwrap().claim(B, 4, s.now()).is_empty());
    }

    #[test]
    fn push_policy_errors_name_the_push_variable() {
        let p = CallbackPolicy::parse("https://push.example");
        let e = check_push_endpoint(&p, "https://other.example/push").unwrap_err();
        assert!(e.contains(PUSH_ORIGINS_ENV), "{e}");
        assert!(!e.contains("NOETL_AGENT_CALLBACK_ORIGINS"), "{e}");
        let e = check_push_endpoint(&CallbackPolicy::default(), "https://x.example").unwrap_err();
        assert!(e.contains(PUSH_ORIGINS_ENV), "{e}");
        assert!(!e.contains("NOETL_AGENT_CALLBACK_ORIGINS"), "{e}");
        // The agent-callback wording is unchanged.
        let e = p.check("https://other.example/cb").unwrap_err();
        assert!(e.contains("NOETL_AGENT_CALLBACK_ORIGINS"), "{e}");
        assert!(e.starts_with("callback_url origin"), "{e}");
    }

    #[test]
    fn push_concurrency_defaults_and_clamps() {
        assert_eq!(push_concurrency(None), DEFAULT_PUSH_CONCURRENCY);
        assert_eq!(push_concurrency(Some("nope")), DEFAULT_PUSH_CONCURRENCY);
        assert_eq!(push_concurrency(Some("0")), 1);
        assert_eq!(push_concurrency(Some(" 8 ")), 8);
        assert_eq!(push_concurrency(Some("99999")), 1024);
    }

    #[test]
    fn cleartext_origins_are_plain_http_off_loopback() {
        let p = CallbackPolicy::parse(
            "https://a.example, http://b.example:8080, http://127.0.0.1:9000, http://localhost:1, http://[::1]:2, http://10.0.0.5",
        );
        assert_eq!(
            cleartext_push_origins(&p),
            vec![
                "http://b.example:8080".to_string(),
                "http://10.0.0.5".to_string()
            ]
        );
    }
}

#[cfg(test)]
mod admin_auth_tests {
    use super::*;
    use crate::auth_gate::Mode;

    #[test]
    fn enroll_starts_only_with_enforce_and_a_token() {
        assert!(enroll_auth_ok(Mode::Enforce, Some("s3cret")).is_ok());
        for (mode, token) in [
            (Mode::Shadow, Some("s3cret")),
            (Mode::Off, Some("s3cret")),
            (Mode::Enforce, None),
            (Mode::Enforce, Some("")),
            (Mode::Enforce, Some("   ")),
            (Mode::Shadow, None),
        ] {
            let e = enroll_auth_ok(mode, token).expect_err("must refuse");
            assert!(!e.contains("s3cret"), "never echoes the token: {e}");
        }
    }

    fn headers(auth: Option<&str>) -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        if let Some(a) = auth {
            h.insert(axum::http::header::AUTHORIZATION, a.parse().unwrap());
        }
        h
    }

    #[test]
    fn admin_routes_need_the_exact_bearer() {
        let mut s = InstanceState::new(
            Gate::new(gate::Trust::Allowlist(Default::default()), "noetl", 120_000),
            Registry::new(60_000, 100),
            Board::new(30_000),
        );
        s.admin_token = Some("s3cret".into());
        assert!(require_admin(&s, &headers(Some("Bearer s3cret"))).is_ok());
        for bad in [
            None,
            Some("Bearer nope"),
            Some("s3cret"),
            Some("Basic s3cret"),
        ] {
            let r = require_admin(&s, &headers(bad)).expect_err("refused");
            assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{bad:?}");
        }
        s.admin_token = None;
        let r = require_admin(&s, &headers(Some("Bearer s3cret"))).expect_err("unconfigured");
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
}

fn error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({"error": message.into()}))).into_response()
}

fn refusal(r: Refusal) -> Response {
    error(
        StatusCode::from_u16(r.status).unwrap_or(StatusCode::BAD_REQUEST),
        r.reason,
    )
}

fn body<T: for<'de> Deserialize<'de>>(a: &Admitted) -> Result<T, Response> {
    let v = if a.body.is_null() {
        json!({})
    } else {
        a.body.clone()
    };
    serde_json::from_value(v).map_err(|e| error(StatusCode::BAD_REQUEST, format!("body: {e}")))
}

macro_rules! tri {
    ($e:expr) => {
        match $e {
            Ok(v) => v,
            Err(r) => return r,
        }
    };
}

async fn register(State(s): State<InstanceState>, Json(env): Json<SignedEnvelope>) -> Response {
    let a = tri!(s.admit(&env, "register"));
    register_admitted(&s, a)
}

/// The register handler after the gate. Split out so a test can revoke between the two.
fn register_admitted(s: &InstanceState, a: Admitted) -> Response {
    let caps: Capabilities = tri!(body(&a));
    let now = s.now();
    let (outcome, rec, live_peers, ttl) = {
        let mut r = s.registry.lock().unwrap_or_else(|p| p.into_inner());
        let outcome = match r.upsert(&a.instance_id, &a.public_key_b64, caps, now) {
            Ok(o) => o,
            Err(e) => return error(StatusCode::BAD_REQUEST, e),
        };
        // The gate admitted this request before the registry lock was taken, and a revoke
        // may have run in between: it takes the id's trust away in the gate first, then
        // deregisters under this lock. So trust is checked again here, after the upsert and
        // under the same lock: if the revoke's gate step came first, this sees it and undoes
        // the upsert; if not, its deregister comes after this lock and removes the record.
        // Either way no registration of a revoked id survives (and nothing is projected).
        if !s.gate.is_trusted(&a.instance_id, s.now()) {
            r.deregister(&a.instance_id);
            drop(r);
            crate::metrics::record_instance("refused");
            tracing::info!(instance_id = %a.instance_id, "instance register refused: trust revoked while it was admitted");
            return error(
                StatusCode::FORBIDDEN,
                format!("instance {} is not trusted (revoked)", a.instance_id),
            );
        }
        let rec = r.get(&a.instance_id).cloned().expect("just upserted");
        // `knows` edges go only to live, trusted peers. A peer hidden by trust is not removed
        // from the graph here, though: its own node (and edges written earlier) stay active
        // until its lease lapses and the sweep's `graph.deactivate` (by `not_seen_since`)
        // catches it, or it is revoked and deregistered and then ages out the same way.
        let live: Vec<String> = rec
            .capabilities
            .known_peers
            .iter()
            .filter(|p| r.is_live(p, now) && s.gate.is_trusted(p, now))
            .cloned()
            .collect();
        (outcome, rec, live, r.ttl_ms)
    };
    crate::metrics::record_instance(match outcome {
        Upsert::Registered => "registered",
        Upsert::Renewed => "renewed",
    });
    if outcome == Upsert::Registered {
        tracing::info!(instance_id = %a.instance_id, kind = ?rec.capabilities.runtime_kind,
            version = %rec.capabilities.version, "instance registered");
    }
    if let Some((_, ns)) = &s.graph {
        s.write_graph(graph::projection(ns, &s.control_id, &rec, &live_peers, now));
    }
    Json(json!({
        "instance_id": a.instance_id,
        "registered": outcome == Upsert::Registered,
        "renewed": outcome == Upsert::Renewed,
        "ttl_secs": ttl / 1000,
        // Renew at a third of the lease, the D8 rule, so two missed beats still leave margin.
        "heartbeat_secs": (ttl / 3000).max(1),
        "control_plane": s.control_id,
        // Only for a `reach: push` registration while push is on: the bearer every push to
        // this instance carries. Returned to the instance itself, never in discovery.
        "push_token": if s.push.is_some() { rec.push_token.clone() } else { None },
    }))
    .into_response()
}

async fn deregister(State(s): State<InstanceState>, Json(env): Json<SignedEnvelope>) -> Response {
    let a = tri!(s.admit(&env, "deregister"));
    let gone = s
        .registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .deregister(&a.instance_id);
    if gone {
        crate::metrics::record_instance("deregistered");
    }
    Json(json!({"instance_id": a.instance_id, "deregistered": gone})).into_response()
}

/// Registrations matching `q` whose id is trusted now (see [`InstanceState::is_trusted`]): an
/// enrolled id drops out while the enrolled set is stale or after a revoke, and comes back
/// with the next successful read of the set. `include_stale` adds lapsed leases only; an
/// untrusted id stays hidden either way (there is no flag to list it).
fn discovery(s: &InstanceState, q: &Query) -> Value {
    let now = s.now();
    let found: Vec<_> = s
        .registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .query(q, now)
        .into_iter()
        .filter(|f| s.gate.is_trusted(&f.record.instance_id, now))
        .collect();
    crate::metrics::record_instance("discover");
    json!({"count": found.len(), "instances": found})
}

async fn discover(State(s): State<InstanceState>, Json(env): Json<SignedEnvelope>) -> Response {
    let a = tri!(s.admit_live(&env, "discover"));
    let q: Query = tri!(body(&a));
    Json(discovery(&s, &q)).into_response()
}

/// `GET /api/runtime/instances?tool_kind=shell&label=site=home&playbook=edge/probe&...`
async fn list(
    State(s): State<InstanceState>,
    QueryParams(pairs): QueryParams<Vec<(String, String)>>,
) -> Response {
    let mut q = Query::default();
    for (k, v) in pairs {
        match k.as_str() {
            "runtime_kind" => match serde_json::from_value(json!(v)) {
                Ok(kind) => q.runtime_kind = Some(kind),
                Err(_) => {
                    return error(
                        StatusCode::BAD_REQUEST,
                        "runtime_kind: cli | daemon | distributed",
                    )
                }
            },
            "tool_kind" => q.tool_kind.push(v),
            "pool" => q.pool = Some(v),
            "site" => q.site = Some(v),
            "label" => q.label.push(v),
            "playbook" => q.playbook = Some(v),
            "accepts_tasks" => q.accepts_tasks = Some(v == "true"),
            "include_stale" => q.include_stale = v == "true",
            other => return error(StatusCode::BAD_REQUEST, format!("unknown filter `{other}`")),
        }
    }
    Json(discovery(&s, &q)).into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SubmitBody {
    target: Target,
    playbook: PlaybookRef,
    #[serde(default)]
    payload: Value,
    #[serde(default)]
    deadline_ms: Option<i64>,
    #[serde(default)]
    callback_url: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Target {
    InstanceId(String),
    /// The freshest live instance matching the query that accepts tasks and lists the playbook.
    Selector(Query),
}

async fn submit(State(s): State<InstanceState>, Json(env): Json<SignedEnvelope>) -> Response {
    let a = tri!(s.admit_live(&env, "task.submit"));
    let b: SubmitBody = tri!(body(&a));
    let now = s.now();
    let refused = |code: StatusCode, m: String| {
        crate::metrics::record_instance("task_refused");
        error(code, m)
    };
    let to = {
        let r = s.registry.lock().unwrap_or_else(|p| p.into_inner());
        let ok_for = |id: &str| -> Result<(), String> {
            let rec = r
                .get(id)
                .filter(|_| r.is_live(id, now))
                .ok_or(format!("{id} is not a live instance"))?;
            if !rec.capabilities.accepts_tasks {
                return Err(format!("{id} does not accept tasks"));
            }
            if !rec
                .capabilities
                .playbooks
                .iter()
                .any(|g| registry::glob_match(g, &b.playbook.path))
            {
                return Err(format!("{id} does not run `{}`", b.playbook.path));
            }
            Ok(())
        };
        match &b.target {
            Target::InstanceId(id) => match ok_for(id) {
                Ok(()) => id.clone(),
                Err(e) => return refused(StatusCode::CONFLICT, e),
            },
            Target::Selector(q) => {
                let mut q = q.clone();
                q.include_stale = false;
                q.accepts_tasks = Some(true);
                q.playbook = Some(b.playbook.path.clone());
                // Only trusted targets: an untrusted match (stale enrolled set, revoke not
                // yet swept) is passed over for the next one rather than refused below.
                match r.query(&q, now).into_iter().find(|f| {
                    f.record.instance_id != a.instance_id
                        && s.gate.is_trusted(&f.record.instance_id, now)
                }) {
                    Some(f) => f.record.instance_id,
                    None => {
                        return refused(
                            StatusCode::CONFLICT,
                            "no live instance matches the selector".into(),
                        )
                    }
                }
            }
        }
    };
    let reply = match &b.callback_url {
        None => None,
        Some(u) => match s.callbacks.check(u) {
            Ok(url) => Some((url, new_callback_token())),
            Err(e) => return refused(StatusCode::BAD_REQUEST, e),
        },
    };
    let token = reply.as_ref().map(|(_, t)| t.clone());
    let untrusted = |to: &str| {
        refused(
            StatusCode::FORBIDDEN,
            format!("target {to} is not trusted (revoked)"),
        )
    };
    // A live registration of an id that is no longer trusted: revoked (and not yet
    // dropped here), or the enrolled set is stale (fail closed).
    if !s.gate.is_trusted(&to, now) {
        return untrusted(&to);
    }
    // Held: not claimable until its row is durable (or at once, with no store).
    //
    // A revoke (here, or seen by `reconcile_enrolled`) first takes the id's trust away in
    // the gate, then fails its tasks under the board lock. So the trust is checked again
    // after the insert, under the same board lock: if the revoke's gate step came first,
    // the check sees it and the task is discarded; if not, its `fail_target` comes after
    // this lock and fails the task. Either way no task for a revoked target survives.
    // (The gate takes its own lock only briefly; never the board lock inside it.)
    let submitted = {
        let mut board = s.board.lock().unwrap_or_else(|p| p.into_inner());
        board
            .submit_held(
                NewTask {
                    from: a.instance_id.clone(),
                    to: to.clone(),
                    playbook: b.playbook.clone(),
                    payload: b.payload,
                    deadline_ms: b.deadline_ms,
                    reply,
                },
                now,
            )
            .map(|id| {
                if s.gate.is_trusted(&to, s.now()) {
                    Some(id)
                } else {
                    board.discard(&id);
                    None
                }
            })
    };
    let task_id = match submitted {
        Ok(Some(id)) => id,
        Ok(None) => return untrusted(&to),
        Err(e) => {
            return refused(
                StatusCode::from_u16(e.status).unwrap_or(StatusCode::BAD_REQUEST),
                e.reason,
            )
        }
    };
    // Accept in two writes (see `accept_submit`), on its own task so a client that
    // disconnects mid-way cannot leave the task held or half-accepted.
    let s2 = s.clone();
    let id = task_id.clone();
    let durable = tokio::spawn(async move { accept_submit(&s2, id).await })
        .await
        .unwrap_or(false);
    if !durable {
        return refused(
            StatusCode::SERVICE_UNAVAILABLE,
            "the task could not be stored; retry".into(),
        );
    }
    crate::metrics::record_instance("task_submitted");
    tracing::info!(%task_id, from = %a.instance_id, %to, playbook = %b.playbook.path, "instance task queued");
    s.waker(&to).notify_waiters();
    if s.push.is_some() {
        // Bounded: with every permit taken, nothing is spawned and the task waits for a pull.
        match s.push_permits.clone().try_acquire_owned() {
            Ok(permit) => {
                let (s2, to2, id2) = (s.clone(), to.clone(), task_id.clone());
                tokio::spawn(async move {
                    s2.push_task(&to2, &id2).await;
                    drop(permit);
                });
            }
            Err(_) => {
                crate::metrics::record_instance("push_deferred");
                tracing::debug!(%task_id, %to, "push deferred: every push slot is busy; the task waits in the inbox");
            }
        }
    }
    if let Some((_, ns)) = &s.graph {
        s.write_graph(vec![graph::delegation(
            ns,
            &a.instance_id,
            &to,
            &task_id,
            &b.playbook.path,
            now,
        )]);
    }
    let mut reply = json!({"task_id": task_id, "to": to, "state": "queued"});
    if let Some(t) = token {
        // The bearer the callback will carry, so the submitter can tell it from a forgery.
        reply["callback_token"] = json!(t);
    }
    (StatusCode::ACCEPTED, Json(reply)).into_response()
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct ClaimBody {
    #[serde(default)]
    max: Option<usize>,
    #[serde(default)]
    wait_ms: Option<u64>,
}

async fn inbox(State(s): State<InstanceState>, Json(env): Json<SignedEnvelope>) -> Response {
    let a = tri!(s.admit_live(&env, "inbox.claim"));
    let b: ClaimBody = tri!(body(&a));
    let max = b.max.unwrap_or(1).clamp(1, 16);
    let wait = Duration::from_millis(b.wait_ms.unwrap_or(0).min(MAX_WAIT_MS));
    let until = tokio::time::Instant::now() + wait;
    let waker = s.waker(&a.instance_id);
    loop {
        // Arm the wake-up before looking, so a submit between the look and the wait is not lost.
        let notified = waker.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        // Trust was checked at admission, but a poll can wait up to MAX_WAIT_MS, during
        // which the id may be revoked (here or, via the sweep, elsewhere) or the enrolled
        // set may go stale. So trust is checked again before every claim, under the board
        // lock, the same pairing as `submit`: a revoke takes trust away in the gate first,
        // then fails the id's tasks under this lock, so either this check sees the revoke
        // or the claim ran before it began.
        let claimed = {
            let mut board = s.board.lock().unwrap_or_else(|p| p.into_inner());
            let now = s.now();
            if !s.gate.is_trusted(&a.instance_id, now) {
                None
            } else {
                Some(board.claim(&a.instance_id, max, now))
            }
        };
        let Some(claimed) = claimed else {
            crate::metrics::record_instance("refused");
            tracing::info!(instance_id = %a.instance_id, "instance inbox poll ended: no longer trusted");
            return error(
                StatusCode::FORBIDDEN,
                format!("instance {} is not trusted (revoked)", a.instance_id),
            );
        };
        if !claimed.is_empty() || tokio::time::Instant::now() >= until {
            if !claimed.is_empty() {
                s.flush().await;
            }
            for _ in &claimed {
                crate::metrics::record_instance("task_claimed");
            }
            return Json(json!({"tasks": claimed})).into_response();
        }
        // Wake on a submit, at the deadline, or every few seconds to pick up a lapsed lease.
        let tick = (until - tokio::time::Instant::now()).min(Duration::from_secs(5));
        let _ = tokio::time::timeout(tick, notified).await;
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResultBody {
    task_id: String,
    claim_id: String,
    state: String,
    #[serde(default)]
    result: Value,
    #[serde(default)]
    error: Option<String>,
}

/// How many times the accepting write of a submit is tried before the submit is refused.
const ACCEPT_ATTEMPTS: usize = 3;

/// Make a held submit durable and claimable, or refuse it.
///
/// 1. Its pending row must be stored. Per task, not per write: a concurrent flush may have
///    stored it already (then ours finds nothing to take), or ours may fail on someone
///    else's row after this one landed, so the board is asked under the flush lock. Then
///    it is marked accepted (a new revision without the pending flag).
/// 2. The accepted row must be stored; its write is retried (idempotent by `rev`, so a
///    write that committed but reported an error just confirms). Only then is the task
///    released to claims and the submit acknowledged.
///
/// On any refusal the task is dropped and tombstoned: a pending row is never adopted by
/// another process, and the tombstone retires any accepted copy everywhere.
async fn accept_submit(s: &InstanceState, id: String) -> bool {
    let clock = s.clock.clone();
    let (i, c) = (id.clone(), clock.clone());
    let (_, staged) = s
        .flush_then(move |b| {
            if !b.needs_write(&i) && b.accept(&i, c()) {
                true
            } else {
                // Not stored, or its deadline passed while it waited: refuse it.
                b.discard(&i);
                false
            }
        })
        .await;
    if !staged {
        return false;
    }
    for attempt in 1..=ACCEPT_ATTEMPTS {
        let last = attempt == ACCEPT_ATTEMPTS;
        let (i, c) = (id.clone(), clock.clone());
        let (_, done) = s
            .flush_then(move |b| {
                if !b.needs_write(&i) {
                    if b.unhold(&i, c()) {
                        return Some(true);
                    }
                    b.discard(&i);
                    return Some(false);
                }
                if last {
                    b.discard(&i);
                    return Some(false);
                }
                None
            })
            .await;
        if let Some(v) = done {
            return v;
        }
    }
    false
}

/// Record a target's result. Delivery is at-least-once: the result is answered `recorded`
/// once it is on the board, even if its store write failed (the write is retried with the
/// next one). If the server restarts before that retry lands, the task comes back claimed,
/// its lease lapses and it is redelivered, and the first attempt's late result is `stale`;
/// that is the same contract as a target dying mid-run.
async fn result(State(s): State<InstanceState>, Json(env): Json<SignedEnvelope>) -> Response {
    let a = tri!(s.admit(&env, "task.result"));
    let b: ResultBody = tri!(body(&a));
    let outcome = match b.state.as_str() {
        "completed" => Ok(b.result),
        "failed" => Err(b
            .error
            .unwrap_or_else(|| "the target reported failure".into())),
        other => {
            return error(
                StatusCode::BAD_REQUEST,
                format!("state `{other}`: completed | failed"),
            )
        }
    };
    let failed = outcome.is_err();
    let done = s.board.lock().unwrap_or_else(|p| p.into_inner()).complete(
        &a.instance_id,
        &b.task_id,
        &b.claim_id,
        outcome,
        s.now(),
    );
    match done {
        Ok(Completion::Recorded) => {
            s.flush().await;
            crate::metrics::record_instance(if failed {
                "task_failed"
            } else {
                "task_completed"
            });
            let s2 = s.clone();
            let id = b.task_id.clone();
            tokio::spawn(async move { s2.send_callback(&id).await });
            Json(json!({"task_id": b.task_id, "recorded": true})).into_response()
        }
        Ok(c) => {
            crate::metrics::record_instance("task_stale");
            let why = if c == Completion::Stale {
                "stale"
            } else {
                "duplicate"
            };
            (
                StatusCode::ACCEPTED,
                Json(json!({"task_id": b.task_id, "recorded": false, "reason": why})),
            )
                .into_response()
        }
        Err(e) => error(
            StatusCode::from_u16(e.status).unwrap_or(StatusCode::NOT_FOUND),
            e.reason,
        ),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StatusBody {
    task_id: String,
}

async fn status(State(s): State<InstanceState>, Json(env): Json<SignedEnvelope>) -> Response {
    let a = tri!(s.admit(&env, "task.status"));
    let b: StatusBody = tri!(body(&a));
    let board = s.board.lock().unwrap_or_else(|p| p.into_inner());
    match board.get(&a.instance_id, &b.task_id) {
        Ok(t) => Json(t.view()).into_response(),
        Err(e) => error(StatusCode::NOT_FOUND, e.reason),
    }
}

/// `NOETL_INSTANCE_STORE` asked for durability the server cannot give. Starting anyway would
/// accept tasks that a restart loses (and hide the tasks already stored), so refuse to start.
fn store_startup_failed(why: &str) -> ! {
    tracing::error!(
        error = %why,
        "instance inbox: {}=postgres is set but the durable store is unavailable; refusing to start (unset it to run the inbox in memory)",
        store::STORE_ENV
    );
    eprintln!(
        "noetl-server: {}: {why}; refusing to start (unset it to run the instance inbox in memory)",
        store::STORE_ENV
    );
    std::process::exit(1)
}

/// The signed instance routes. Their own authentication; see the module docs.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnrollBody {
    token: String,
}

/// `POST /api/instances/enroll`: an untrusted instance redeems a token for its own key.
async fn enroll_route(State(s): State<InstanceState>, Json(env): Json<SignedEnvelope>) -> Response {
    let Some(book) = s.enrollments.clone() else {
        return error(
            StatusCode::FORBIDDEN,
            "enrollment is off here (NOETL_INSTANCE_TRUST is not `enroll`)",
        );
    };
    let a = match s.gate.admit_untrusted(&env, "enroll", s.now()) {
        Ok(a) => a,
        Err(r) => {
            crate::metrics::record_instance("refused");
            return refusal(r);
        }
    };
    let b: EnrollBody = tri!(body(&a));
    let hash = enroll::token_hash(b.token.trim());
    // Cheap, read-only screen BEFORE the enroll lock, so a flood of self-signed envelopes
    // with bad tokens is turned away without queueing ahead of the sweep's
    // `reconcile_enrolled` (which takes the same lock; past ENROLL_STALE_MS every enrolled
    // id on this server would get 503). It spends nothing and decides nothing: a token it
    // passes still has to survive the atomic `redeem` below. A store error here falls
    // through to that authoritative path rather than refusing.
    if let Ok(false) = s
        .timed(
            "checking an enrollment token",
            book.token_live(&hash, s.now()),
        )
        .await
    {
        crate::metrics::record_instance("refused");
        tracing::info!(instance_id = %a.instance_id, "enrollment refused: token invalid, expired or spent");
        return error(
            StatusCode::FORBIDDEN,
            "the enrollment token is invalid, expired or already used",
        );
    }
    // One step against a revoke here: redeem (spend + store, atomically), trust. Across
    // servers the store's tombstone decides (see `EnrollStore::redeem`).
    let _serial = s.lock_enroll("enroll").await;
    if s.unconfirmed_revokes
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .contains_key(&a.instance_id)
    {
        crate::metrics::record_instance("refused");
        return error(
            StatusCode::FORBIDDEN,
            "this instance was revoked; it cannot enroll again yet",
        );
    }
    let rec = enroll::Enrolled {
        instance_id: a.instance_id.clone(),
        // The store records the token's label.
        label: String::new(),
        enrolled_ms: s.now(),
    };
    let label = match s
        .timed(
            "redeeming an enrollment token",
            book.redeem(&hash, &rec, s.now()),
        )
        .await
    {
        Ok(enroll::Redeemed::Enrolled { label }) => label,
        Ok(enroll::Redeemed::InvalidToken) => {
            crate::metrics::record_instance("refused");
            tracing::info!(instance_id = %a.instance_id, "enrollment refused: token invalid, expired or spent");
            return error(
                StatusCode::FORBIDDEN,
                "the enrollment token is invalid, expired or already used",
            );
        }
        Ok(enroll::Redeemed::Revoked) => {
            crate::metrics::record_instance("refused");
            tracing::warn!(instance_id = %a.instance_id, "enrollment refused: the instance was revoked after this token was minted (tombstone); the token use is spent");
            return error(
                StatusCode::FORBIDDEN,
                "this instance was revoked; enroll again with a token minted after the revocation",
            );
        }
        Err(e) => {
            // Redemption is one step: an error leaves the token unspent (unless the commit
            // itself was lost in flight), so a retry may succeed.
            tracing::warn!(error = %e, "enrollment store failed");
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                "enrollment is unavailable; retry",
            );
        }
    };
    s.gate.enroll_id(&a.instance_id);
    crate::metrics::record_instance("enrolled");
    tracing::info!(instance_id = %a.instance_id, %label, "instance enrolled");
    Json(json!({"instance_id": a.instance_id, "enrolled": true, "label": label})).into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MintBody {
    label: String,
    #[serde(default)]
    ttl_secs: Option<i64>,
    #[serde(default)]
    uses: Option<i64>,
}

/// The enrollment admin routes (mint, list, revoke) require the operator bearer
/// themselves, **whatever `NOETL_INTERNAL_AUTH_MODE` is**. They are also mounted behind
/// `auth_gate::gate("internal")`, but that gate defaults to shadow mode, which logs and lets
/// the request through; minting a token there would let any in-cluster caller (a user
/// playbook) enroll its own key, so these routes cannot rely on it.
///
/// Uses the gate's own pure classifier ([`crate::auth_gate::decide`]: `Bearer` scheme,
/// constant-time compare). 401 on a missing, malformed or wrong token; 503 when this server
/// has no token configured (startup refuses `enroll` without one, see [`enroll_auth_ok`]).
/// The presented token is never logged.
///
/// Applied as a route layer ([`operator_token`]), so it runs before any body or path
/// extraction: an unauthenticated request gets 401, never a JSON parse error.
///
/// Status by gate mode: **401 from this route's own check in `off`/`shadow` mode; in
/// `enforce` mode the internal gate refuses first (403)**, as on every other internal route.
fn require_admin(s: &InstanceState, headers: &axum::http::HeaderMap) -> Result<(), Response> {
    use crate::auth_gate::{decide, Outcome};
    let presented = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    match decide(s.admin_token.as_deref(), presented) {
        Outcome::Valid => Ok(()),
        Outcome::Unconfigured => Err(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "internal API token not configured on this server",
        )),
        o => {
            crate::metrics::record_instance("refused");
            tracing::warn!(
                outcome = o.as_str(),
                "instance enrollment admin request refused: operator token required"
            );
            let mut r = error(StatusCode::UNAUTHORIZED, "operator token required");
            r.headers_mut().insert(
                axum::http::header::WWW_AUTHENTICATE,
                axum::http::HeaderValue::from_static("Bearer"),
            );
            Err(r)
        }
    }
}

/// Route-layer middleware enforcing [`require_admin`] on the enrollment admin routes. Runs
/// before the handler's extractors (JSON body, path), so a request without the operator
/// token is refused (401) before anything of it is parsed.
async fn operator_token(
    State(s): State<InstanceState>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    match require_admin(&s, req.headers()) {
        Ok(()) => next.run(req).await,
        Err(r) => r,
    }
}

/// May `NOETL_INSTANCE_TRUST=enroll` start under this internal auth configuration? Only when
/// the internal gate enforces (`NOETL_INTERNAL_AUTH_MODE=enforce`) **and** a non-blank
/// `NOETL_INTERNAL_API_TOKEN` is set. The admin routes check the token themselves anyway
/// ([`require_admin`]); this makes a deployment that has not turned enforcement on fail
/// loudly at startup instead of running enrollment beside a shadow-mode gate. Pure, so
/// every combination is unit-tested.
pub fn enroll_auth_ok(mode: crate::auth_gate::Mode, token: Option<&str>) -> Result<(), String> {
    use crate::auth_gate::{Mode, MODE_ENV, TOKEN_ENV};
    if mode != Mode::Enforce {
        return Err(format!(
            "{MODE_ENV} is `{}`; enrollment needs `enforce`",
            mode.as_str()
        ));
    }
    if token.is_none_or(|t| t.trim().is_empty()) {
        return Err(format!("{TOKEN_ENV} is not set; enrollment needs it"));
    }
    Ok(())
}

/// `NOETL_INSTANCE_TRUST=enroll` without enforced operator auth: refuse to start, in the
/// style of [`store_startup_failed`].
fn enroll_startup_failed(why: &str) -> ! {
    tracing::error!(
        error = %why,
        "instance enrollment: {}=enroll is set but the operator routes would not be protected; refusing to start",
        gate::TRUST_ENV
    );
    eprintln!(
        "noetl-server: {}=enroll: {why}; refusing to start (set {}=enforce and {}, or drop `enroll`)",
        gate::TRUST_ENV,
        crate::auth_gate::MODE_ENV,
        crate::auth_gate::TOKEN_ENV
    );
    std::process::exit(1)
}

/// `POST /api/runtime/instances/enrollments` (operator token, [`operator_token`]): mint a
/// token.
///
/// - 201: minted and stored.
/// - 400: bad input (label, `ttl_secs`, `uses`).
/// - 429: at the outstanding-token cap.
/// - 503 ([`STORE_UNAVAILABLE`]; the store's error is logged, not returned): the store
///   failed or did not answer within [`InstanceState::store_timeout`]. The Postgres store
///   serializes mints on an advisory lock and bounds that wait on the server
///   (`PgEnroll::lock_timeout`, a little shorter, see [`enroll::lock_timeout_for`]): that is
///   what frees the pool connection when the lock is stuck. The Tokio timeout here is the
///   backstop bounding the request; on its own it drops the future but leaves the query
///   waiting on the lock.
async fn mint_route(State(s): State<InstanceState>, Json(b): Json<MintBody>) -> Response {
    let Some(book) = s.enrollments.clone() else {
        return error(
            StatusCode::CONFLICT,
            "enrollment is off here (NOETL_INSTANCE_TRUST is not `enroll`)",
        );
    };
    let plan = match enroll::plan_mint(&b.label, b.ttl_secs, b.uses, s.now()) {
        Ok(p) => p,
        Err(e) => return error(StatusCode::BAD_REQUEST, e),
    };
    match s
        .timed("storing an enrollment token", plan.save(book.as_ref()))
        .await
    {
        Ok(m) => {
            tracing::info!(label = %m.label, uses = m.uses, expires_ms = m.expires_ms, "enrollment token minted");
            (StatusCode::CREATED, Json(json!(m))).into_response()
        }
        Err(e) if e == enroll::TOO_MANY_TOKENS => error(
            StatusCode::TOO_MANY_REQUESTS,
            format!(
                "{e} (at most {}); let some expire or spend them",
                enroll::MAX_OUTSTANDING_TOKENS
            ),
        ),
        Err(e) => {
            tracing::warn!(error = %e, "enrollment token not minted: store failed");
            error(StatusCode::SERVICE_UNAVAILABLE, STORE_UNAVAILABLE)
        }
    }
}

/// `GET /api/runtime/instances/enrolled` (operator token, [`operator_token`]). 503
/// ([`STORE_UNAVAILABLE`]) when the store cannot be read.
async fn enrolled_route(State(s): State<InstanceState>) -> Response {
    let Some(book) = s.enrollments.clone() else {
        return Json(json!({"enroll": false, "enrolled": []})).into_response();
    };
    match s.timed("reading the enrolled instances", book.list()).await {
        Ok(v) => Json(json!({"enroll": true, "enrolled": v})).into_response(),
        Err(e) => {
            tracing::warn!(error = %e, "enrolled instances not listed: store failed");
            error(StatusCode::SERVICE_UNAVAILABLE, STORE_UNAVAILABLE)
        }
    }
}

/// `DELETE /api/runtime/instances/enrolled/{id}` (operator token, [`operator_token`]): revoke.
///
/// This server stops trusting the id at once, before the store is asked; the tombstone
/// then reaches every other server nominally on its next sweep (15 s); the hard ceiling is
/// the fail-closed stale-trust expiry ([`enroll::ENROLL_STALE_MS`], 60 s). The id's registration is dropped and
/// the unfinished tasks addressed to it are failed (their submitters get callbacks); the
/// other servers do the same for their own registration and tasks when their sweep sees
/// the id gone (`InstanceState::reconcile_enrolled`).
///
/// The tombstone is dated now, and only a token minted after it can enroll the id again:
/// every token minted before the revocation, multi-use ones included, is refused. Revoking
/// an already revoked id moves its tombstone forward (so tokens minted since the first
/// revoke are refused too) and answers 404.
///
/// - 200: revoked and stored.
/// - 404: the id was not enrolled. A tombstone is written (or moved forward) anyway, so an
///   enrollment still in flight for it, or a token minted before now, cannot land afterwards.
/// - 409: the id is trusted by the static allowlist (or `NOETL_INSTANCE_TRUST=open`);
///   revoking an enrollment would not take its trust away. Nothing is changed.
/// - 503 ([`STORE_UNAVAILABLE`]; the store's error is logged, not returned): revoked on
///   this server (registration dropped, tasks failed), but the tombstone write failed. It
///   is retried every sweep; until it lands, other servers keep trusting the id.
///
/// The enroll lock is held from the trust change through the local cleanup (deregister and
/// `fail_target`), so a re-enrollment of the same id (with a token minted after the
/// tombstone) cannot start until that cleanup is done, and the cleanup can never drop the
/// new enrollment's registration or fail its tasks. Only the slow part (the board flush and
/// the submitters' callbacks) runs after the lock is released, and it touches only the tasks
/// failed under the lock.
async fn revoke_route(State(s): State<InstanceState>, Path(id): Path<String>) -> Response {
    let Some(book) = s.enrollments.clone() else {
        return error(StatusCode::CONFLICT, "enrollment is off here");
    };
    if s.gate.trust.admits(&id) {
        return error(
            StatusCode::CONFLICT,
            format!(
                "instance {id} is trusted by {} (or NOETL_INSTANCE_TRUST=open); revoking an enrollment would not take its trust away. Remove it there.",
                gate::TRUSTED_IDS_ENV
            ),
        );
    }
    let _serial = s.lock_enroll("revoke").await;
    // Fail closed first: untrusted here before the store is asked.
    let live = s.gate.revoke_id(&id);
    // Keep the failure count if this id is already pending (a second revoke).
    s.unconfirmed_revokes
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .entry(id.clone())
        .or_insert(0);
    let stored = s
        .timed("writing a revocation", book.revoke(&id, s.now()))
        .await;
    if stored.is_ok() {
        s.unconfirmed_revokes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&id);
    }
    let was = live || matches!(stored, Ok(true));
    if !was && stored.is_ok() {
        // Not enrolled here or in the store: no registration or task of this enrollment can
        // be on this server, so there is nothing for `drop_revoked` to clean up. The
        // tombstone was still written, so a concurrent enroll of this id (here, after this
        // lock, or on another server) with a token minted before now is refused by it.
        return error(StatusCode::NOT_FOUND, "not enrolled");
    }
    // Still under the enroll lock: the id is untrusted here and no enroll can run, so this
    // drops only what belonged to the revoked enrollment. `drop_revoked` takes the registry
    // and board `std` mutexes (deregister, `fail_target`). A contended `std` mutex can block
    // this Tokio worker while it waits; what keeps that short is that no mutex is held across
    // an `.await`. The flush and the callbacks, which do await, run after the enroll lock is
    // released.
    let failed = s.drop_revoked(&id);
    drop(_serial);
    let n_failed = failed.len();
    s.finish_failed(failed).await;
    crate::metrics::record_instance("revoked");
    match stored {
        Ok(_) => {
            tracing::info!(instance_id = %id, failed_tasks = n_failed, "instance enrollment revoked");
            Json(json!({"instance_id": id, "revoked": true, "failed_tasks": n_failed}))
                .into_response()
        }
        Err(e) => {
            crate::metrics::record_instance("store_failed");
            tracing::warn!(instance_id = %id, error = %e, "instance enrollment revoked here, but the tombstone was not stored; retrying every sweep");
            error(StatusCode::SERVICE_UNAVAILABLE, STORE_UNAVAILABLE)
        }
    }
}

pub fn routes_for(state: InstanceState) -> Router {
    Router::new()
        .route("/api/instances/register", post(register))
        .route("/api/instances/deregister", post(deregister))
        .route("/api/instances/discover", post(discover))
        .route("/api/instances/tasks/submit", post(submit))
        .route("/api/instances/inbox", post(inbox))
        .route("/api/instances/tasks/result", post(result))
        .route("/api/instances/tasks/status", post(status))
        .route("/api/instances/enroll", post(enroll_route))
        .with_state(state)
}

/// The operator listing. Enumerates instances, so it goes behind the internal-token gate.
///
/// The enrollment admin routes (mint, list, revoke) additionally carry their own operator
/// token check as a route layer ([`operator_token`]), which runs before any extraction.
/// Status on a missing or wrong token: **401 from this route's own check in `off`/`shadow`
/// mode; in `enforce` mode the internal gate refuses first (403)**.
pub fn admin_routes_for(state: InstanceState) -> Router {
    let enrollment_admin = Router::new()
        .route("/api/runtime/instances/enrollments", post(mint_route))
        .route("/api/runtime/instances/enrolled", get(enrolled_route))
        .route("/api/runtime/instances/enrolled/{id}", delete(revoke_route))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            operator_token,
        ));
    Router::new()
        .route("/api/runtime/instances", get(list))
        .merge(enrollment_admin)
        .with_state(state)
}

/// Spawn the periodic sweep. Needs a tokio runtime.
pub fn spawn_sweeper(state: InstanceState) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(SWEEP_EVERY);
        loop {
            tick.tick().await;
            state.sweep_once().await;
        }
    });
}

/// `(signed routes, gated routes, state)` when [`REGISTRY_ENV`] is on, else two
/// empty routers and no state. The state is handed to catalog discovery
/// (noetl/ai-meta#548), which reuses this gate and this registry.
/// With `NOETL_INSTANCE_STORE=postgres` the board is restored from `noetl.instance_tasks`
/// before the routes are returned, so the first claim already sees the old tasks. Needs the
/// multi-threaded runtime (the server's `#[tokio::main]`).
pub fn routes(pool: &crate::db::DbPool) -> (Router, Router, Option<InstanceState>) {
    if !registry_enabled() {
        return (Router::new(), Router::new(), None);
    }
    let mut state = InstanceState::from_env();
    let mode = match store::store_mode(std::env::var(store::STORE_ENV).ok().as_deref()) {
        Ok(m) => m,
        Err(e) => store_startup_failed(&e),
    };
    if mode == store::StoreMode::Postgres {
        let pool = pool.clone();
        let opened = tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(store::PgTaskStore::new(pool))
        });
        let st = match opened {
            Ok(st) => st,
            Err(e) => store_startup_failed(&format!("the table could not be prepared: {e}")),
        };
        state.store = Some(Arc::new(st));
        let s2 = state.clone();
        match tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(s2.restore())
        }) {
            Ok(n) => tracing::info!(
                restored = n,
                "instance inbox: durable (noetl.instance_tasks)"
            ),
            Err(e) => store_startup_failed(&format!("noetl.instance_tasks could not be read: {e}")),
        }
    }
    if state.gate.enroll {
        // Minting a token is how an instance becomes trusted, so `enroll` never runs beside
        // operator routes that a shadow-mode gate would let anyone call.
        if let Err(why) = enroll_auth_ok(crate::auth_gate::mode(), state.admin_token.as_deref()) {
            enroll_startup_failed(&why);
        }
        if mode != store::StoreMode::Postgres {
            tracing::warn!(
                "instance enrollment: {}=enroll without {}=postgres keeps tokens and enrolled ids in this process only: a token minted on one replica cannot be redeemed on another, and a restart forgets every enrollment",
                gate::TRUST_ENV,
                store::STORE_ENV
            );
        }
        let book: Arc<dyn enroll::EnrollStore> = if mode == store::StoreMode::Postgres {
            let pool = pool.clone();
            match tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(enroll::PgEnroll::new(pool))
            }) {
                Ok(mut p) => {
                    // The DB-side bound on lock waits (mint, redeem, revoke) is a little
                    // shorter than the route's Tokio timeout, so PostgreSQL gives up (and
                    // frees the connection) before the route does.
                    p.lock_timeout = enroll::lock_timeout_for(state.store_timeout);
                    Arc::new(p)
                }
                // Same rule as the task store: postgres was asked for, so no silent
                // fall-back to memory (enrolled ids would vanish on the next restart).
                Err(e) => store_startup_failed(&format!(
                    "the enrollment tables could not be prepared: {e}"
                )),
            }
        } else {
            Arc::new(enroll::MemEnroll::default())
        };
        state.enrollments = Some(book);
        if mode == store::StoreMode::Postgres {
            // Shared with the other servers: re-read every sweep, and fail closed when stale.
            state.enroll_stale_ms = Some(enroll::ENROLL_STALE_MS);
        }
        let s2 = state.clone();
        match tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(s2.reconcile_enrolled())
        }) {
            Ok(n) => tracing::info!(
                enrolled = n,
                "instance enrollment on (NOETL_INSTANCE_TRUST=enroll)"
            ),
            // Same rule as the task store: starting with an empty set would refuse every
            // enrolled instance until the first sweep, and hide a broken store.
            Err(e) if mode == store::StoreMode::Postgres => {
                store_startup_failed(&format!("noetl.instance_enrolled could not be read: {e}"))
            }
            Err(e) => {
                tracing::error!(error = %e, "instance enrollment: could not load enrolled ids")
            }
        }
    }
    if matches!(state.gate.trust, gate::Trust::Open) {
        tracing::warn!("NOETL_INSTANCE_TRUST=open: any instance with a valid key can register. Development only.");
    }
    spawn_sweeper(state.clone());
    tracing::info!(
        graph = state.graph.is_some(),
        "instance registry serving at /api/instances"
    );
    (
        routes_for(state.clone()),
        admin_routes_for(state.clone()),
        Some(state),
    )
}
