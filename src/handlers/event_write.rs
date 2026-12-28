//! CQRS write-path chokepoint (noetl/ai-meta#103 phase 2d-3).
//!
//! Every **server-originated** `noetl.event` write goes through [`emit_event`] /
//! [`emit_events`].  Two modes, selected by
//! [`crate::config::AppConfig::event_ingest_publish_only`]:
//!
//! - **gate OFF (default):** the row is `INSERT`ed synchronously — byte-identical
//!   to the inline INSERTs these call sites used before (the canonical INSERT
//!   binds the full column superset; columns a site didn't set are `None` →
//!   bound `NULL`, which equals the DB default those sites relied on).
//! - **gate ON (`NOETL_EVENT_INGEST_PUBLISH_ONLY`):** the row is **published** to
//!   the EHDB events feed (the `noetl_events` stream) in the same
//!   `to_jsonb(noetl.event row)` shape the 2a tailer published (with
//!   `created_at`), and **not** inserted.  A redelivered row is dropped by the
//!   projector's untargeted `ON CONFLICT DO NOTHING`; the key it hits is
//!   `(execution_id, event_id)`, since `event_id` alone is not unique across
//!   partitions.  The worker-side `noetl_materializer` drains the stream and
//!   posts batches to `/api/internal/events/project`, which writes the rows.
//!   Exceptions that still INSERT synchronously: `system/` executions, and every
//!   event when no event transport is usable (see [`should_publish`]).  For
//!   published rows the orchestrator trigger then fires from that write
//!   endpoint (see `handlers::internal::events_project`) rather than the
//!   synchronous ingest, so the drive still advances when writes are async.
//!
//! The two **sink** writers — `handlers::internal::events_materialize` and
//! `services::internal::project_events` — are NOT routed here: they ARE the
//! materializer, the path that writes the published rows when the gate is on.
//!
//! Gate-on requires **a usable event transport** — the EHDB events feed, with
//! writers configured.  Without one the chokepoint falls back to the
//! synchronous INSERT so a misconfiguration degrades to the gate-off behaviour
//! rather than dropping events.  See [`has_event_transport`]: this check used to be
//! NATS-only, which turned the whole publish path inert the moment NATS was
//! removed from the cluster (noetl/ai-meta#212).

use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use crate::db::DbPool;
use crate::error::AppResult;
use crate::state::AppState;

/// A full `noetl.event` row to write.  Column superset across every producer
/// site; a field left `None` is bound `NULL` (byte-identical to the inline
/// sites that omitted the column and let it default to `NULL`).  `tenant_id` /
/// `organization_id` are intentionally absent — like the inline sites, the
/// canonical INSERT does not bind them, so their `'default'` DB default fires.
#[derive(Clone, Debug)]
pub struct EventRow {
    pub event_id: i64,
    pub execution_id: i64,
    pub catalog_id: i64,
    pub event_type: String,
    pub status: String,
    pub created_at: DateTime<Utc>,
    /// One-level event-chain link (RFC #115 Phase 2, noetl/ai-meta#115 §4): the
    /// immediately-previous event in this execution's causal order.  Normally
    /// left `None` by the producer site and filled in by [`emit_events`] from
    /// the per-execution chain head ([`crate::state::ChainHeads`]) so every
    /// server-emitted row carries a link without each call site threading it.
    /// A producer that already knows the precise predecessor may set it
    /// explicitly; [`emit_events`] then respects it.  `None` after stamping
    /// means this is the execution's root event.
    pub prev_event_id: Option<i64>,
    pub node_id: Option<String>,
    pub node_name: Option<String>,
    pub node_type: Option<String>,
    pub parent_event_id: Option<i64>,
    pub parent_execution_id: Option<i64>,
    pub context: Option<Value>,
    pub result: Option<Value>,
    pub meta: Option<Value>,
    pub error: Option<String>,
    pub worker_id: Option<String>,
}

/// Reduce an instant to the precision `noetl.event.created_at` can hold,
/// **before** it reaches any writer.
///
/// # The divergence this removes (noetl/ai-meta#307)
///
/// The column is `timestamp` — microseconds. A `DateTime<Utc>` is nanoseconds.
/// Something therefore reduces, and until now it was whichever writer ran,
/// because the two disagree:
///
/// * **Binary bind** (`push_bind(r.created_at)`, here and in
///   `handlers::internal`) — sqlx encodes to microseconds by TRUNCATING.
/// * **SQL text cast** (`row->>'created_at'::timestamp` in
///   `services::internal::project_events`) — PostgreSQL's text parser ROUNDS.
///
/// Meanwhile the mirror payload serialises the *unreduced* nanosecond value, so
/// the tier held a different number from Postgres by up to 1 µs, in a direction
/// set by which producer wrote the row. Measured on prod 2026-08-31 across 11
/// executions: 9 looked like rounding, 1 like truncation, 1 mixed — which is
/// why no fold-side rule could be right for all of them.
///
/// Reducing HERE makes the question moot: once the sub-microsecond remainder is
/// zero, truncation and rounding are the SAME operation, so every writer stores
/// the identical number and the mirror carries it unchanged. Authoritative and
/// tier agree by construction rather than by a normalisation that has to guess.
///
/// Truncation is chosen because it is what the binary-bind path — the dominant
/// authoritative writer — has always done, so new events stay consistent with
/// the existing log instead of shifting by a microsecond on the day this ships.
pub fn to_storage_precision(ts: DateTime<Utc>) -> DateTime<Utc> {
    use chrono::TimeZone;
    match ts.timestamp_nanos_opt() {
        // `div_euclid` floors, which for the positive instants this platform
        // produces is truncation toward the epoch.
        Some(nanos) => Utc
            .timestamp_micros(nanos.div_euclid(1_000))
            .single()
            .unwrap_or(ts),
        // Outside the nanosecond-representable window (~1677-2262): leave it
        // rather than mangle a timestamp we cannot reason about.
        None => ts,
    }
}

impl EventRow {
    /// Minimal constructor; chain the `with_*` setters for the optional columns.
    pub fn new(
        event_id: i64,
        execution_id: i64,
        catalog_id: i64,
        event_type: impl Into<String>,
        status: impl Into<String>,
        created_at: DateTime<Utc>,
    ) -> Self {
        Self {
            event_id,
            execution_id,
            catalog_id,
            event_type: event_type.into(),
            status: status.into(),
            // Reduced at construction: this is the one chokepoint every row
            // passes through, and reducing here is what makes the writers agree.
            created_at: to_storage_precision(created_at),
            prev_event_id: None,
            node_id: None,
            node_name: None,
            node_type: None,
            parent_event_id: None,
            parent_execution_id: None,
            context: None,
            result: None,
            meta: None,
            error: None,
            worker_id: None,
        }
    }

    /// Set `node_id` + `node_name` to the same value (the common case — the
    /// step name takes both columns).
    pub fn with_node(mut self, name: impl Into<String>) -> Self {
        let name = name.into();
        self.node_id = Some(name.clone());
        self.node_name = Some(name);
        self
    }
    /// Set `node_id` and `node_name` separately (e.g. `node_id="playbook"`,
    /// `node_name=<path>` for `playbook_started`).
    pub fn with_nodes(mut self, node_id: impl Into<String>, node_name: impl Into<String>) -> Self {
        self.node_id = Some(node_id.into());
        self.node_name = Some(node_name.into());
        self
    }
    pub fn with_node_type(mut self, t: impl Into<String>) -> Self {
        self.node_type = Some(t.into());
        self
    }
    pub fn with_parent_event_id(mut self, id: i64) -> Self {
        self.parent_event_id = Some(id);
        self
    }
    /// Explicitly set the chain link (RFC #115 §4).  Rarely needed — the
    /// chokepoint fills it from the per-execution head — but available when a
    /// producer knows the exact predecessor.
    pub fn with_prev_event_id(mut self, id: Option<i64>) -> Self {
        self.prev_event_id = id;
        self
    }
    pub fn with_parent_execution_id(mut self, id: Option<i64>) -> Self {
        self.parent_execution_id = id;
        self
    }
    pub fn with_context(mut self, v: Value) -> Self {
        self.context = Some(v);
        self
    }
    pub fn with_result(mut self, v: Value) -> Self {
        self.result = Some(v);
        self
    }
    pub fn with_meta(mut self, v: Value) -> Self {
        self.meta = Some(v);
        self
    }
    pub fn with_error(mut self, e: Option<String>) -> Self {
        self.error = e;
        self
    }
    pub fn with_worker_id(mut self, w: Option<String>) -> Self {
        self.worker_id = w;
        self
    }

    /// The `to_jsonb(noetl.event row)` shape the 2a tailer publishes — the
    /// `system/event_materializer` playbook maps `created_at → timestamp` and
    /// posts it to `/api/internal/events/project`.  Keep the DB column names +
    /// `created_at` (NOT `timestamp`) so the materialized row is byte-identical
    /// to the synchronous INSERT.
    // noetl/ai-meta#332 step 5: the embedded shadow serialises rows with the
    // SAME function the networked publish path uses, so a shadow record is shaped
    // exactly like a published one.  A shadow storing a different shape would
    // prove nothing about the engine's fitness to replace that path.
    pub(crate) fn to_stream_json(&self) -> Value {
        json!({
            "event_id": self.event_id,
            "execution_id": self.execution_id,
            "catalog_id": self.catalog_id,
            "event_type": self.event_type,
            "status": self.status,
            "created_at": self.created_at,
            "node_id": self.node_id,
            "node_name": self.node_name,
            "node_type": self.node_type,
            "parent_event_id": self.parent_event_id,
            "prev_event_id": self.prev_event_id,
            "parent_execution_id": self.parent_execution_id,
            "context": self.context,
            "result": self.result,
            "meta": self.meta,
            "error": self.error,
            "worker_id": self.worker_id,
        })
    }
}

/// Cache of `catalog_id → is a `system/*` playbook`.  `catalog_id → path` is
/// immutable, so this is populated once per catalog and read lock-free after.
static SYSTEM_CATALOG: std::sync::LazyLock<
    std::sync::RwLock<std::collections::HashMap<i64, bool>>,
> = std::sync::LazyLock::new(|| std::sync::RwLock::new(std::collections::HashMap::new()));

/// Is this execution a **system-pool playbook** (`system/*`)?  System playbooks —
/// the `system/event_materializer` + `system/projector` that DRAIN the stream —
/// must be **exempt** from the publish gate: if their own events published, they
/// could never bootstrap (the drainer would deadlock waiting for itself to
/// drain). So they always write synchronously, even under the gate.
/// Record `catalog_id -> is_system` from a path the caller has ALREADY read.
///
/// [`is_system_execution`] below memoises the same fact, but only after paying a
/// `SELECT path FROM noetl.catalog` to learn it. `execute_one` has that path in
/// hand from resolution, so it seeds the memo directly and the read never happens
/// (noetl/ai-meta#319 P2).
///
/// ⚠ The caller must pass the catalog's `path` COLUMN, not the path the request
/// spelled. `is_system_path` is a `system/` prefix test and this memo is what the
/// publish gate consults, so seeding a request-supplied string would let a caller
/// choose which side of that gate its execution lands on.
pub(crate) fn memoize_system_path(catalog_id: i64, path: &str) {
    if let Ok(mut m) = SYSTEM_CATALOG.write() {
        m.insert(catalog_id, is_system_path(path));
    }
}

async fn is_system_execution(state: &AppState, catalog_id: i64) -> bool {
    if let Some(v) = SYSTEM_CATALOG
        .read()
        .ok()
        .and_then(|m| m.get(&catalog_id).copied())
    {
        return v;
    }
    let path: Option<String> =
        sqlx::query_scalar("SELECT path FROM noetl.catalog WHERE catalog_id = $1")
            .bind(catalog_id)
            .fetch_optional(state.pools.cluster())
            .await
            .ok()
            .flatten();
    let is_sys = path.as_deref().map(is_system_path).unwrap_or(false);
    if let Ok(mut m) = SYSTEM_CATALOG.write() {
        m.insert(catalog_id, is_sys);
    }
    is_sys
}

/// A catalog path identifies a **system-pool** playbook iff it lives under the
/// `system/` namespace.  Pulled out of [`is_system_execution`] so the predicate
/// — the thing the off-server-drive gate in `events.rs` ultimately turns on
/// (noetl/ai-meta#121) — is unit-testable without a live catalog row.
fn is_system_path(path: &str) -> bool {
    path.starts_with("system/")
}

/// True when this execution's events should be PUBLISHED rather than INSERTed:
/// the gate is on, an event transport is usable, AND the execution is not a system-pool
/// playbook (those drain the stream — see [`is_system_execution`]).  This is the
/// single decision the chokepoint and the relocated trigger both consult.
///
/// Every `false` also records **which** condition produced it
/// (`noetl_event_ingest_publish_skipped_total{reason}`).  The publish counter
/// alone cannot express this: it has no series until the first publish, so a
/// server that publishes nothing looks identical whether the gate is off, the
/// transport is missing (noetl/ai-meta#212), or it is simply carrying only
/// system traffic — and only the middle one is a fault.
pub async fn should_publish(state: &AppState, catalog_id: i64) -> bool {
    if !state.config.event_ingest_publish_only {
        crate::metrics::record_event_ingest_publish_skipped("gate_off");
        return false;
    }
    if !has_event_transport(state) {
        crate::metrics::record_event_ingest_publish_skipped("no_transport");
        return false;
    }
    if is_system_execution(state, catalog_id).await {
        crate::metrics::record_event_ingest_publish_skipped("system_execution");
        return false;
    }
    true
}

/// Is *some* event transport available to publish on?
///
/// This used to be `state.nats.is_some()`, which silently became "never" the
/// moment NATS was removed from the cluster: `should_publish` went false for
/// every event, the chokepoint fell through to `insert_rows`, and the server
/// quietly resumed writing `noetl.event` rows synchronously. Nothing errored —
/// executions still completed — but the whole CQRS publish path was inert and
/// the EHDB events feed sat at a flat cursor. Found exactly that way on the
/// prod EHDB-only cutover (noetl/ai-meta#212).
///
/// The honest gate is "does the configured bus have a usable transport",
/// not "is NATS connected", so the absence of NATS no longer disables publishing.
fn has_event_transport(state: &AppState) -> bool {
    // EHDB is the only transport now. The NATS arm is gone with the rest of the
    // NATS code (noetl/ai-meta#212), and a stale `NOETL_EVENT_BUS=nats` is refused
    // at startup (noetl/ai-meta#243). So this is false only when no EHDB events
    // writers are configured, which `should_publish` counts as `no_transport`.
    state.event_bus_mode.publishes_ehdb() && state.ehdb_event_publisher.is_some()
}

/// Is this a terminal execution event?  Both the dotted (`playbook.completed`)
/// and underscore (`playbook_completed`) spellings exist in the codebase — the
/// cancel/finalize chokepoint emits the underscore form, the orchestrator emits
/// the dotted form — so match both.  Mirror of `ExecutionState`'s terminal
/// detection in `orchestrate-core::state` (`from_str` + `apply_event`).  Used to
/// stamp the stateless-drive terminal flag at the [`emit_events`] chokepoint.
fn is_terminal_event_type(event_type: &str) -> bool {
    matches!(
        event_type,
        "playbook.completed"
            | "playbook_completed"
            | "playbook.failed"
            | "playbook_failed"
            | "playbook.cancelled"
            | "playbook_cancelled"
    )
}

/// Write one `noetl.event` row through the chokepoint.
///
/// `pool` is the per-execution pool the caller would have inserted into
/// (`state.pools.pool_for(execution_id)`); it is used only on the gate-off
/// INSERT path.
pub async fn emit_event(state: &AppState, pool: &DbPool, row: EventRow) -> AppResult<()> {
    emit_events(state, pool, std::slice::from_ref(&row)).await
}

/// Write a batch of `noetl.event` rows through the chokepoint.  Gate-off does a
/// single multi-row INSERT, as does gate-on when [`should_publish`] says no (a
/// `system/` execution, or no EHDB writers).  Otherwise gate-on publishes each
/// row, retrying, so a row can be appended twice; the projector's `ON CONFLICT
/// DO NOTHING` drops a repeat of the same `(execution_id, event_id)`.  In `ehdb`
/// mode an unconfirmed append is an error; in `shadow` mode it is logged and
/// swallowed, so `Ok` does not prove the append.  An empty batch is a no-op.
pub async fn emit_events(state: &AppState, pool: &DbPool, rows: &[EventRow]) -> AppResult<()> {
    if rows.is_empty() {
        return Ok(());
    }

    // One-level event chain (RFC #115 Phase 2, noetl/ai-meta#115 §4): stamp each
    // row's `prev_event_id` from the per-execution chain head before it is
    // written, so the per-execution events form a walkable singly-linked list
    // (`prev_event_id` → predecessor) without a `noetl.event` scan.  This is the
    // one server-side chokepoint every server-originated event passes through
    // (drive events, command.issued, and worker-lifecycle events via
    // `handle_event`), so stamping here covers the whole chain on both the
    // gate-off INSERT and gate-on publish paths — the materializer then persists
    // the link verbatim.  All rows in a batch share one execution (the batch is
    // built per execution), so a single linkage call covers them in order.
    let rows: Vec<EventRow> = {
        let execution_id = rows[0].execution_id;
        let terminal_in_batch = rows.iter().any(|r| is_terminal_event_type(&r.event_type));
        // Idempotent terminal (noetl/ai-meta#118): enforce exactly one terminal
        // event per execution.  A DUPLICATE finalize (a straggler/duplicate drive
        // under off-server + PUBLISH_ONLY materializer-lag on a single replica)
        // must be suppressed *before* it reaches the chain linker — otherwise it
        // arrives after the first terminal evicted the chain head, links to a
        // `None` head (`prev_event_id = NULL`), and forks the per-execution chain
        // into a second root (the off-server spine walk then can't reach it → a
        // benign `event_scan` fallback).  `mark()` returns true for the FIRST
        // terminal (write it) and false for any later one (drop it).  Multi-replica
        // execution-affinity (noetl/ai-meta#116) already serialises finalize to the
        // owner, so this is the single-replica safety net.  Terminal events are
        // emitted one-at-a-time today, so a suppressed-terminal batch drops to
        // empty (handled below); filtering rather than early-returning keeps a
        // hypothetical mixed batch correct.
        let drop_terminal = terminal_in_batch && !state.finalized_guard.mark(execution_id);
        if drop_terminal {
            crate::metrics::record_terminal_dedup("suppressed");
            tracing::debug!(
                execution_id,
                "emit: suppressed duplicate terminal event (execution already finalized; \
                 noetl/ai-meta#118)"
            );
        } else if terminal_in_batch {
            // Stateless off-server drive edge (RFC #115 Phase 4 remainder): stamp
            // the execute-time descriptor's terminal flag when the FIRST terminal
            // event passes through this chokepoint (cancel via
            // `services::execution::cancel`, finalize, the orchestrator's own
            // `playbook.completed`/`.failed`).  The stateless drive reads this flag
            // to stop re-dispatching a terminal execution WITHOUT rebuilding
            // `WorkflowState` to call `is_terminal()`.
            state.exec_descriptors.mark_terminal(execution_id).await;
        }
        // A suppressed duplicate terminal must not advance the chain head, so drop
        // it before `link_batch` consumes the batch's ids.
        let kept: Vec<&EventRow> = rows
            .iter()
            .filter(|r| !(drop_terminal && is_terminal_event_type(&r.event_type)))
            .collect();
        let ids: Vec<i64> = kept.iter().map(|r| r.event_id).collect();
        let prevs = state.chain_heads.link_batch(execution_id, &ids).await;
        kept.into_iter()
            .zip(prevs)
            .map(|(r, prev)| {
                // Respect an explicit prev a producer already set; otherwise
                // take the chain-head link.
                if r.prev_event_id.is_some() {
                    r.clone()
                } else {
                    let mut r = r.clone();
                    r.prev_event_id = prev;
                    r
                }
            })
            .collect()
    };
    // The whole batch was a suppressed duplicate terminal → nothing to write.
    if rows.is_empty() {
        return Ok(());
    }
    let rows = rows.as_slice();

    // noetl/ai-meta#258 — mirror the COMPLETE authoritative set into the EHDB
    // event-log tier.
    //
    // Placed here, and the position is the whole point. It is after terminal
    // dedup and after chain stamping, so `rows` is exactly the set that becomes
    // authoritative: a suppressed duplicate terminal is not mirrored, and a
    // mirrored record carries the same `prev_event_id` the log will carry.
    //
    // It is also *before* the publish/insert fork, so both branches are covered
    // by one call site. Mirroring inside the branches would have meant two
    // implementations of the same guarantee, and the gate-off branch is the one
    // nobody exercises in prod — the classic place for the second copy to rot.
    //
    // No-op unless `NOETL_EHDB_EVENTLOG_MIRROR_SOURCE=server`; best-effort and
    // isolated, so no failure here can affect the authoritative write below.
    // noetl/ai-meta#155 — timing only.  The mirror itself is untouched.
    let __t = std::time::Instant::now();
    crate::handlers::ehdb_eventlog_mirror::mirror_rows(state, rows).await;
    crate::metrics::record_event_ingest_phase("emit_mirror", __t.elapsed().as_secs_f64());

    // noetl/ai-meta#332 — embedded EHDB engine, SHADOW ONLY.
    //
    // Deliberately HERE, sharing the mirror's position for the same reasons: it
    // is after terminal dedup and chain stamping, so `rows` is exactly the set
    // that becomes authoritative, and it is *before* the publish/insert fork, so
    // one call site covers both branches.
    //
    // ⚠ It used to live in `services::internal::project_events` — the
    // materializer — and that made it unreachable in production. `should_publish`
    // excludes system executions by design, and prod's scheduled traffic is
    // `system/orchestrate`, so those events never reached the materializer at
    // all: measured 2026-09-08, 25 minutes and a full execution with every shadow
    // series at 0. The failure was invisible because an unreachable shadow
    // reports `agreed=0, diverged=0` — indistinguishable from a healthy one on a
    // quiet system. `opened` is the only series that tells them apart.
    //
    // ⚠ Pre-fork means the shadow appends before the authoritative write is
    // known to have succeeded, so a batch whose INSERT/publish then fails is
    // counted by the shadow and not by the log. That is the same property
    // `mirror_rows` has one line above, accepted for the same reason: covering
    // both branches from one site is worth more than exactness on a path that
    // returns `Err` to the caller anyway.
    //
    // ⚠ Errors are recorded and swallowed ON PURPOSE. A shadow that can fail a
    // real write is a liability, not evidence. `append_failed` is how a
    // silently-degraded shadow stays visible.
    crate::handlers::ehdb_embedded::shadow_append(rows);

    // noetl/ai-meta#455 P4 — an execution's terminal event removes it from discovery
    // immediately rather than leaving it to expire.
    //
    // ⚠ Placed at the SAME chokepoint as the embedded shadow above, deliberately. That
    // call site was itself the noetl/ai-meta#326 mistake: it lived on the materializer,
    // which prod's scheduled traffic never reaches, so it sat armed and unexercised for a
    // full window reporting the same all-zero series a healthy shadow reports. Every
    // server-originated event passes through here, on both sides of the CQRS gate.
    //
    // ⚠ The TTL remains the guarantee. An execution that crashes without emitting a
    // terminal event is removed by its lease lapsing, so correctness does not depend on
    // this firing — the same reasoning the fleet's deregister carries.
    for row in rows {
        if crate::runtime_registry::is_terminal_event(&row.event_type) {
            crate::runtime_registry::mirror_execution_finished(row.execution_id);
        }
    }

    // All rows in a batch share the same execution + catalog, so one decision
    // covers the batch.
    let __t = std::time::Instant::now();
    let __should_publish = should_publish(state, rows[0].catalog_id).await;
    crate::metrics::record_event_ingest_phase("emit_should_publish", __t.elapsed().as_secs_f64());
    if __should_publish {
        // noetl/ai-meta#212 L1 T3 — which transports are live for this batch.
        //
        // EHDB is the only transport. Resolved here (rather than assumed) so a
        // batch with no usable transport falls through to `insert_rows` instead
        // of publishing into the void.
        let ehdb_live =
            state.event_bus_mode.publishes_ehdb() && state.ehdb_event_publisher.is_some();
        if ehdb_live {
            // noetl/ai-meta#156: when the tail-attach accelerator is on, keep the
            // `to_stream_json()` payloads we publish in the per-execution ring so
            // the off-server drive dispatch can carry the new tail to the worker
            // directly — letting it advance its WAL index without waiting on the
            // global-stream drain.  This is the SAME bytes we publish (the chain
            // link is already stamped above), so the attached tail is byte-identical
            // to what the worker would have drained off `noetl_events`.
            let mut tail_payloads: Vec<serde_json::Value> = Vec::new();
            // noetl/ai-meta#561 fused ingest: one pipelined burst for the batch.
            let batched = state.config.event_publish_batch && rows.len() > 1;
            if batched {
                let mut encoded: Vec<(serde_json::Value, Vec<u8>)> = Vec::with_capacity(rows.len());
                for row in rows {
                    let stream_json = row.to_stream_json();
                    let bytes = serde_json::to_vec(&stream_json).map_err(|e| {
                        crate::error::AppError::Internal(format!("event publish encode: {e}"))
                    })?;
                    encoded.push((stream_json, bytes));
                }
                let __t = std::time::Instant::now();
                publish_events_to_ehdb_batch(state, rows, &encoded).await?;
                crate::metrics::record_event_ingest_phase(
                    "emit_publish_batch",
                    __t.elapsed().as_secs_f64(),
                );
                for (row, (stream_json, _)) in rows.iter().zip(encoded) {
                    crate::metrics::record_event_published(&row.event_type);
                    if state.config.offserver_attach_tail || state.config.server_advance_api {
                        tail_payloads.push(stream_json);
                    }
                }
            }
            for row in rows.iter().filter(|_| !batched) {
                let stream_json = row.to_stream_json();
                let bytes = serde_json::to_vec(&stream_json).map_err(|e| {
                    crate::error::AppError::Internal(format!("event publish encode: {e}"))
                })?;
                // noetl/ai-meta#212 L1 T3 — publish onto the EHDB events feed.
                // The SAME bytes NATS used to get, so shadow parity was a straight
                // comparison rather than a schema translation.
                if ehdb_live {
                    let __t = std::time::Instant::now();
                    publish_event_to_ehdb(
                        state,
                        rows[0].execution_id,
                        row.event_id,
                        &row.event_type,
                        &bytes,
                    )
                    .await?;
                    crate::metrics::record_event_ingest_phase(
                        "emit_publish",
                        __t.elapsed().as_secs_f64(),
                    );
                }
                crate::metrics::record_event_published(&row.event_type);
                if state.config.offserver_attach_tail || state.config.server_advance_api {
                    tail_payloads.push(stream_json);
                }
            }
            if (state.config.offserver_attach_tail || state.config.server_advance_api)
                && !tail_payloads.is_empty()
            {
                // noetl/ai-meta#558: the worker-local drive reads the same ring,
                // deeper — `begin` hands it to the worker as its spine.
                let cap = if state.config.server_advance_api {
                    state
                        .config
                        .offserver_tail_cap
                        .max(state.config.local_drive_tail_cap)
                } else {
                    state.config.offserver_tail_cap
                };
                state
                    .chain_tails
                    .push(rows[0].execution_id, &tail_payloads, cap);
            }
            return Ok(());
        }
        // No transport available → fall through to INSERT.
    }

    let __t = std::time::Instant::now();
    let __r = insert_rows(pool, rows).await;
    crate::metrics::record_event_ingest_phase("emit_insert", __t.elapsed().as_secs_f64());
    __r
}

/// The canonical full-column-superset INSERT.  Single multi-row statement.
async fn insert_rows(pool: &DbPool, rows: &[EventRow]) -> AppResult<()> {
    let mut qb = sqlx::QueryBuilder::new(
        "INSERT INTO noetl.event (event_id, execution_id, catalog_id, parent_event_id, \
         prev_event_id, parent_execution_id, event_type, node_id, node_name, node_type, status, \
         context, result, meta, error, worker_id, created_at) ",
    );
    qb.push_values(rows.iter(), |mut b, r| {
        b.push_bind(r.event_id)
            .push_bind(r.execution_id)
            .push_bind(r.catalog_id)
            .push_bind(r.parent_event_id)
            .push_bind(r.prev_event_id)
            .push_bind(r.parent_execution_id)
            .push_bind(&r.event_type)
            .push_bind(&r.node_id)
            .push_bind(&r.node_name)
            .push_bind(&r.node_type)
            .push_bind(&r.status)
            .push_bind(&r.context)
            .push_bind(&r.result)
            .push_bind(&r.meta)
            .push_bind(&r.error)
            .push_bind(&r.worker_id)
            .push_bind(r.created_at);
    });
    qb.build().execute(pool).await?;
    // Advance each execution's chain certificate (noetl/ai-meta#366). After the
    // INSERT succeeds, so the chain only ever covers events that are durable.
    for r in rows {
        crate::services::certified_fold::observe(
            r.execution_id,
            r.event_id,
            &r.event_type,
            r.node_name.as_deref(),
            &r.status,
        );
    }
    // noetl/ai-meta#559: the rows are readable now; wake anyone waiting on a
    // terminal one (a no-op map check when nobody waits).
    crate::execution_wait::notify_written(
        rows.iter().map(|r| (r.execution_id, r.event_type.as_str())),
    );
    Ok(())
}

/// [`publish_event_to_ehdb`] for a whole batch of one execution in one pipelined
/// burst (noetl/ai-meta#561 fused ingest). Same failure semantics per mode: in
/// `shadow` a failure is counted and swallowed; in `ehdb` it fails the caller.
async fn publish_events_to_ehdb_batch(
    state: &crate::state::AppState,
    rows: &[EventRow],
    encoded: &[(serde_json::Value, Vec<u8>)],
) -> Result<(), crate::error::AppError> {
    let Some(publisher) = state.ehdb_event_publisher.as_ref() else {
        return Ok(());
    };
    let execution_id = rows[0].execution_id;
    let items: Vec<(i64, &[u8])> = rows
        .iter()
        .zip(encoded)
        .map(|(r, (_, b))| (r.event_id, b.as_slice()))
        .collect();
    match publisher.publish_events(execution_id, &items).await {
        Ok(_) => {
            for r in rows {
                crate::metrics::record_ehdb_event_published(&r.event_type);
            }
            Ok(())
        }
        Err(e) => {
            for r in rows {
                crate::metrics::record_ehdb_event_publish_error(&r.event_type);
            }
            if state.event_bus_mode == crate::event_bus::EventBusMode::Shadow {
                tracing::warn!(
                    execution_id,
                    rows = rows.len(),
                    error = %e,
                    "EHDB shadow batched event publish failed; NATS remains authoritative"
                );
                Ok(())
            } else {
                Err(crate::error::AppError::Internal(format!(
                    "EHDB event publish: {e}"
                )))
            }
        }
    }
}

/// Publish one event onto the EHDB events feed (noetl/ai-meta#212 L1 T3).
///
/// **Failure semantics differ by mode, deliberately.**
///
/// In `shadow`, a failure is logged and counted but does **not** fail the
/// caller's request. That was designed for the cutover, when NATS was
/// authoritative and this publish was only an observation. ⚠ With NATS removed
/// this is the only publish in `shadow` too, so a swallowed failure may lose the
/// event: an error means the append was not confirmed, not that it didn't happen.
///
/// In `ehdb`, this is the only path the durable event log has. A failure is
/// returned so the caller sees a 500 and retries, rather than the event being
/// dropped silently. Fail-closed is the right posture once nothing is behind it.
async fn publish_event_to_ehdb(
    state: &crate::state::AppState,
    execution_id: i64,
    event_id: i64,
    event_type: &str,
    bytes: &[u8],
) -> Result<(), crate::error::AppError> {
    let Some(publisher) = state.ehdb_event_publisher.as_ref() else {
        return Ok(());
    };
    match publisher.publish_event(execution_id, event_id, bytes).await {
        Ok(_) => {
            crate::metrics::record_ehdb_event_published(event_type);
            Ok(())
        }
        Err(e) if state.event_bus_mode == crate::event_bus::EventBusMode::Shadow => {
            crate::metrics::record_ehdb_event_publish_error(event_type);
            tracing::warn!(
                execution_id,
                event_id,
                event_type,
                error = %e,
                "EHDB shadow event publish failed; NATS remains authoritative"
            );
            Ok(())
        }
        Err(e) => {
            crate::metrics::record_ehdb_event_publish_error(event_type);
            Err(crate::error::AppError::Internal(format!(
                "EHDB event publish: {e}"
            )))
        }
    }
}

#[cfg(test)]
mod tests {

    /// The two producers must reduce `created_at` identically.
    ///
    /// noetl/ai-meta#307's timestamp divergence, pinned. The column is
    /// `timestamp` (microseconds), a `DateTime<Utc>` is nanoseconds, so
    /// something reduces — and until this fix it was whichever writer ran:
    /// the binary bind truncates, the SQL text cast rounds.
    ///
    /// The fix is not to pick a winner but to remove the choice. The property
    /// below is why that works: once the remainder is zero, truncation and
    /// rounding AGREE, so both producers land on the same number whichever
    /// rule they apply.
    #[test]
    fn both_producers_reduce_created_at_identically() {
        use chrono::TimeZone;

        fn truncates(ns: i64) -> i64 {
            ns.div_euclid(1_000)
        }
        fn rounds(ns: i64) -> i64 {
            (ns + 500).div_euclid(1_000)
        }

        // Real sub-microsecond remainders seen on prod 2026-08-31, spanning
        // both halves of the boundary: a rule that only works below 500 ns
        // must fail here.
        let remainders: [u32; 14] = [
            0, 1, 27, 88, 206, 449, 499, 500, 501, 681, 798, 867, 891, 999,
        ];

        let mut unreduced_disagreements = 0;
        let mut still_disagree = Vec::new();

        for r in remainders {
            let raw = Utc
                .timestamp_opt(1_756_184_493, 645_451_000 + r)
                .single()
                .expect("valid instant");
            let raw_ns = raw.timestamp_nanos_opt().expect("in range");

            if truncates(raw_ns) != rounds(raw_ns) {
                unreduced_disagreements += 1;
            }

            let ns = to_storage_precision(raw)
                .timestamp_nanos_opt()
                .expect("in range");
            if truncates(ns) != rounds(ns) {
                still_disagree.push(format!(
                    "remainder {r} ns: truncate={} round={}",
                    truncates(ns),
                    rounds(ns)
                ));
            }
        }

        // Control: unreduced, the producers really do diverge — so this test
        // exercises a real hazard rather than a vacuous one.
        assert!(
            unreduced_disagreements > 0,
            "the UNREDUCED case must show divergence or this proves nothing; got {unreduced_disagreements}"
        );
        assert!(
            still_disagree.is_empty(),
            "after reduction the producers still disagree on {} case(s):\n  {}",
            still_disagree.len(),
            still_disagree.join("\n  ")
        );
    }

    /// `EventRow::new` must apply the reduction. It is the chokepoint every row
    /// passes through; a row that skips it reaches the writers AND the mirror
    /// with nanoseconds still attached.
    #[test]
    fn event_row_new_reduces_to_storage_precision() {
        use chrono::TimeZone;
        let raw = Utc
            .timestamp_opt(1_756_184_493, 645_451_798)
            .single()
            .expect("valid instant");
        let row = EventRow::new(1, 2, 3, "t", "s", raw);
        assert_eq!(
            row.created_at.timestamp_subsec_nanos() % 1_000,
            0,
            "EventRow::new must strip the sub-microsecond remainder; got {}",
            row.created_at
        );
        assert_eq!(
            row.created_at.timestamp_subsec_micros(),
            645_451,
            "truncation — matching the binary-bind path the existing log was written with"
        );
    }

    use super::*;

    fn sample_row() -> EventRow {
        EventRow::new(
            42,
            7,
            3,
            "command.completed",
            "success",
            DateTime::parse_from_rfc3339("2026-06-18T12:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
        )
        .with_node("step1")
        .with_result(json!({"status": "success"}))
    }

    #[test]
    fn terminal_event_types_cover_both_spellings() {
        // RFC #115 Phase 4 remainder — the stateless drive's terminal flag is
        // stamped from this predicate.  The cancel/finalize chokepoint emits the
        // underscore form; the orchestrator emits the dotted form.  Both must be
        // recognized, and non-terminal types must not stamp.
        for t in [
            "playbook.completed",
            "playbook_completed",
            "playbook.failed",
            "playbook_failed",
            "playbook.cancelled",
            "playbook_cancelled",
        ] {
            assert!(is_terminal_event_type(t), "{t} must be terminal");
        }
        for t in [
            "command.completed",
            "command.failed",
            "step.enter",
            "playbook_started",
        ] {
            assert!(!is_terminal_event_type(t), "{t} must NOT be terminal");
        }
    }

    #[test]
    fn system_path_detection_gates_the_offserver_drive() {
        // noetl/ai-meta#121 — `should_publish` is false for `system/*` execs, so
        // the off-server WAL drive in events.rs is gated off for them and they
        // fall through to the server-built path.  `is_system_path` is the leaf
        // predicate that whole chain turns on.  System paths drain the stream and
        // INSERT their events (never published to `noetl_events`), so they must
        // be detected; user paths publish and stay on the off-server path.
        for p in [
            "system/scheduled_cleanup",
            "system/event_materializer",
            "system/projector",
        ] {
            assert!(is_system_path(p), "{p} must be detected as a system path");
        }
        for p in [
            "weather/forecast",
            "user/system_report", // `system` not at the path root
            "systems/monitor",    // prefix is `system/`, not `system`
            "",
        ] {
            assert!(
                !is_system_path(p),
                "{p} must NOT be detected as a system path"
            );
        }
    }

    #[test]
    fn default_config_is_synchronous_insert() {
        // The gate is off by default — the chokepoint must take the INSERT path.
        let cfg = crate::config::AppConfig::default();
        assert!(
            !cfg.event_ingest_publish_only,
            "NOETL_EVENT_INGEST_PUBLISH_ONLY must default to false"
        );
    }

    #[test]
    fn stream_json_uses_db_column_names_and_created_at() {
        // The published shape must mirror the tailer's `to_jsonb(row)`:
        // snake_case DB columns + `created_at` (the materializer playbook maps
        // created_at→timestamp), so the materialized row is byte-identical.
        let j = sample_row().to_stream_json();
        assert_eq!(j["event_id"], 42);
        assert_eq!(j["execution_id"], 7);
        assert_eq!(j["catalog_id"], 3);
        assert_eq!(j["event_type"], "command.completed");
        assert_eq!(j["status"], "success");
        assert_eq!(j["node_id"], "step1");
        assert_eq!(j["node_name"], "step1");
        assert_eq!(j["result"]["status"], "success");
        assert!(j.get("created_at").is_some(), "must carry created_at");
        assert!(
            j.get("timestamp").is_none(),
            "must NOT pre-map to timestamp — the materializer playbook does that"
        );
        // Absent optional columns serialize as JSON null (→ NULL on insert).
        assert!(j["node_type"].is_null());
        assert!(j["parent_event_id"].is_null());
        assert!(j["worker_id"].is_null());
        // RFC #115 §4: an unset chain link serializes as null (→ NULL / root).
        assert!(
            j.get("prev_event_id").is_some(),
            "must carry prev_event_id key"
        );
        assert!(j["prev_event_id"].is_null());
    }

    #[test]
    fn stream_json_carries_prev_event_id_when_set() {
        // The chain link must ride the published stream shape so the gate-on
        // materializer persists it verbatim (RFC #115 §4).
        let j = sample_row().with_prev_event_id(Some(41)).to_stream_json();
        assert_eq!(j["prev_event_id"], 41);
    }

    #[test]
    fn builder_sets_node_id_and_name_together() {
        let r = EventRow::new(1, 1, 1, "step.enter", "ENTERED", Utc::now()).with_node("s");
        assert_eq!(r.node_id.as_deref(), Some("s"));
        assert_eq!(r.node_name.as_deref(), Some("s"));
    }

    // ---------------------------------------------------------------------
    // noetl/ai-meta#332 — the embedded shadow must be REACHABLE from here.
    // ---------------------------------------------------------------------

    /// Strip `//` comment lines before searching source.
    ///
    /// ⚠ Without this a guard can match its own doc comment and stay green
    /// while the code it guards is gone — a mistake already made once on this
    /// repo (noetl/ai-meta#332, the `#[non_exhaustive]` guard).
    fn code_only(src: &str) -> String {
        src.lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The body of `emit_events`, comments removed.
    ///
    /// ⚠ Asserts its own extraction. A slice that silently came back empty
    /// would make every assertion below pass over zero bytes — the shape that
    /// produced three false green results in one session.
    fn emit_events_body() -> String {
        let src = include_str!("event_write.rs");
        let non_test = src.split("#[cfg(test)]").next().unwrap();
        let start = non_test
            .find("pub async fn emit_events")
            .expect("emit_events not found — the extraction broke");
        let region = &non_test[start..];
        let end = region.find("\n}\n").map(|i| i + 3).unwrap_or(region.len());
        let body = code_only(&region[..end]);
        assert!(
            body.len() > 1500,
            "emit_events body extracted as {} bytes — implausibly small; a guard \
             measuring nothing passes",
            body.len()
        );
        assert!(
            body.contains("should_publish") && body.contains("insert_rows"),
            "the extracted region is missing the publish/insert fork, so it is not \
             the whole function and the ordering assertion below would be vacuous"
        );
        body
    }

    /// ⚠⚠ THE wiring, gated at the source — `emit_events` needs an `AppState`
    /// and a live pool, so it cannot be driven from a unit test.
    ///
    /// The tempting test (call `shadow_append` directly and assert it appends)
    /// is the noetl/ai-meta#326 mistake exactly: it passes whether or not
    /// anything on the write path ever calls it. This asserts the call site.
    #[test]
    fn shadow_append_is_called_from_the_emit_chokepoint() {
        let body = emit_events_body();
        assert!(
            body.contains("ehdb_embedded::shadow_append("),
            "emit_events does not call shadow_append. The embedded shadow is then \
             unreachable on the production path, and — this is why it went \
             unnoticed for a full window — an unreachable shadow reports \
             `agreed=0, diverged=0, append_failed=0`, which is byte-identical to \
             a healthy shadow on a quiet system (noetl/ai-meta#332)."
        );
    }

    /// ⚠⚠ **THE INVERSE GUARD.** The chain populator must NOT be wired here.
    ///
    /// Five guards used to assert the opposite — that `populate_batch` WAS called
    /// from this chokepoint. That was the right protection for the design at the
    /// time and the wrong one afterwards, so it is inverted rather than deleted.
    ///
    /// # What the prod canary found (noetl/ai-meta#358)
    ///
    /// Two writers on one chain partition with **different commit points**:
    ///
    /// * `populate_batch` wrote here, **pre-fork** — before the authoritative
    ///   Postgres write;
    /// * `ChainPopulator::populate_from_log`, via `LogSourcedChainSource`, compares
    ///   the stored chain against what Postgres has **committed**.
    ///
    /// So the store legitimately ran AHEAD of the log, and the prefix check
    /// correctly reported `FromLog::Diverged`. Measured on prod 2026-09-29 over a
    /// 22-execution canary: `in_sync=13, diverged=2` — 13.3% divergence, which
    /// failed the comparator gate and was rolled back.
    ///
    /// The emit-path partitions were never servable anyway (they carry no coverage
    /// record), so the call site bought nothing and cost two things: the divergence
    /// above, and ~+26 ms per event at this chokepoint from synchronous filesystem
    /// writes under a process-global `Mutex` (`call.done` mean 35.5 ms → 61.8 ms,
    /// hotel-cards p50 13.66 s → 14.75 s).
    ///
    /// `populate_from_log` is now the SOLE writer. It populates on read, from
    /// committed truth, and there is no second commit point to disagree with.
    #[test]
    // The capital is deliberate and load-bearing: it is the word that makes the
    // test name state its own verdict. Renaming it to snake case would make the
    // name read as the opposite claim at a glance.
    #[allow(non_snake_case)]
    fn the_chain_populator_is_NOT_wired_to_the_emit_chokepoint() {
        let body = emit_events_body();
        assert!(
            !body.contains("chain_populate::populate_batch("),
            "emit_events calls populate_batch again. That reintroduces a SECOND \
             writer to the chain store with a different commit point from \
             `populate_from_log`, which measured 13.3% divergence on prod and \
             failed the canary (noetl/ai-meta#358). The log-sourced populator must \
             remain the only writer.\n\nIf you need an emit-time shadow, give it a \
             SEPARATE keyspace so it cannot co-write a partition the log-sourced \
             path owns."
        );
        // ⚠ Assert the extraction, so a guard that measured nothing cannot pass.
        assert!(
            body.contains("should_publish") && body.contains("insert_rows"),
            "the emit_events body did not extract — this guard would pass over \
             zero bytes"
        );
    }

    /// And nothing anywhere else may call it either.
    #[test]
    fn the_chain_populator_has_no_call_site_at_all() {
        let mut found: Vec<String> = Vec::new();
        for (name, src) in [
            ("event_write.rs", include_str!("event_write.rs")),
            ("chain_populate.rs", include_str!("chain_populate.rs")),
            (
                "../services/internal.rs",
                include_str!("../services/internal.rs"),
            ),
        ] {
            let non_test = src.split("#[cfg(test)]").next().unwrap_or("");
            // The definition itself is not a call site.
            let calls = non_test.matches("populate_batch(").count()
                - non_test.matches("fn populate_batch(").count();
            if calls > 0 {
                found.push(format!("{name}: {calls}"));
            }
        }
        assert!(
            found.is_empty(),
            "populate_batch is called from {found:?}. It must have NO call site: \
             the log-sourced populator is the sole writer (noetl/ai-meta#358)."
        );
    }

    /// The call must sit BEFORE the publish/insert fork.
    ///
    /// After the fork it would have to be duplicated into both branches, and the
    /// gate-off branch is the one prod does not exercise — the classic place for
    /// the second copy to rot. Same argument the mirror one line above makes.
    #[test]
    fn shadow_append_precedes_the_publish_insert_fork() {
        let body = emit_events_body();
        let shadow = body
            .find("ehdb_embedded::shadow_append(")
            .expect("shadow_append call missing — see the previous test");
        let fork = body
            .find("should_publish(state")
            .expect("publish/insert fork not found — extraction broke");
        assert!(
            shadow < fork,
            "shadow_append is called AFTER the publish/insert decision, so it \
             covers only one branch of the gate. It belongs beside `mirror_rows`, \
             which is placed pre-fork for this same reason."
        );
    }

    /// The shadow must not be able to fail the authoritative write.
    ///
    /// A `?` on this call would turn a storage problem in a diagnostic into a
    /// 5xx on a real event — the liability the whole design forbids. Pinned at
    /// the source because the type system permits it the moment someone changes
    /// `shadow_append`'s return type.
    #[test]
    fn the_shadow_cannot_fail_the_serving_path() {
        let body = emit_events_body();
        let at = body
            .find("ehdb_embedded::shadow_append(")
            .expect("shadow_append call missing");
        let stmt = &body[at..body[at..].find('\n').map(|i| at + i).unwrap_or(body.len())];
        assert!(
            !stmt.contains('?'),
            "the shadow_append call propagates with `?`: {stmt:?}. A shadow that \
             can fail a real write is a liability, not evidence."
        );
        assert!(
            stmt.trim_end().ends_with(");"),
            "expected a bare statement call, found {stmt:?} — if its result is \
             now consumed, re-check that no failure can reach the caller."
        );
        // ⚠ The above cannot fail while `shadow_append` returns `()`, because a
        // `?` on a unit value does not compile — a guard nothing can trip. So
        // pin the property that makes it true: the signature itself. Change the
        // return type to a `Result` and this fires, which is exactly the moment
        // the call site could start propagating into the serving path.
        let shadow_src = code_only(
            include_str!("ehdb_embedded.rs")
                .split("#[cfg(test)]")
                .next()
                .unwrap(),
        );
        let sig = shadow_src
            .find("pub fn shadow_append(")
            .expect("shadow_append signature not found — extraction broke");
        let sig_line = &shadow_src[sig..shadow_src[sig..]
            .find('{')
            .map(|i| sig + i)
            .unwrap_or(shadow_src.len())];
        assert!(
            !sig_line.contains("->"),
            "shadow_append now returns a value ({sig_line:?}). It must return `()`: \
             a fallible shadow on the write path can fail a real event, which is \
             the liability this whole design forbids."
        );
    }

    /// It must be called from exactly ONE place.
    ///
    /// With the CQRS gate on, an event passes `emit_events` and then reaches
    /// `project_events` via the materializer. A hook in both would append the
    /// same event twice and report a divergence the engine did not cause —
    /// a self-inflicted finding on the one signal we armed to trust.
    #[test]
    fn the_shadow_has_exactly_one_call_site() {
        // ⚠ The non-test region only. This guard's own assertions mention the
        // call by name, so counting the whole file counts the guard — which
        // first reported 6 call sites and failed for the wrong reason.
        let event_write = code_only(
            include_str!("event_write.rs")
                .split("#[cfg(test)]")
                .next()
                .unwrap(),
        );
        let internal = code_only(
            include_str!("../services/internal.rs")
                .split("#[cfg(test)]")
                .next()
                .unwrap(),
        );
        assert!(
            event_write.contains("pub async fn emit_events"),
            "non-test slice of event_write.rs lost emit_events — extraction broke"
        );
        assert_eq!(
            event_write.matches("ehdb_embedded::shadow_append(").count(),
            1,
            "expected exactly one call site in event_write.rs's non-test code"
        );
        assert_eq!(
            internal.matches("ehdb_embedded::shadow_append(").count(),
            0,
            "services::internal::project_events still calls shadow_append. With the \
             gate on it runs AFTER emit_events for the same event, so the batch is \
             appended twice and the shadow reports a divergence it caused itself."
        );
    }
}
