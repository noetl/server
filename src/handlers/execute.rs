//! Execution API handlers.
//!
//! Handles playbook execution start and status endpoints.

use std::collections::HashMap;

use axum::{extract::State, Json};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use crate::error::{AppError, AppResult};
use crate::state::AppState;

/// Request to start playbook execution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecuteRequest {
    /// Playbook catalog path.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Catalog ID (alternative to path).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catalog_id: Option<i64>,
    /// Version of `path`: a number, or `"latest"` (noetl/ai-meta#548).
    ///
    /// ⚠ Honoured only with `NOETL_CATALOG_PINNING=true`. With the flag off it
    /// is ignored exactly as before this field existed, and the path resolves
    /// to its latest version. That is the silent drop the RFC fixes: the
    /// playbook tool has always sent `version`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<serde_json::Value>,
    /// `sha256:` content digest the resolved row must have (noetl/ai-meta#548).
    /// Honoured only with `NOETL_CATALOG_PINNING=true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    /// Input payload/workload.
    #[serde(default, alias = "workload")]
    pub payload: HashMap<String, serde_json::Value>,
    /// Parent execution ID (for nested executions).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_execution_id: Option<i64>,
    /// Dedicated worker pool / command segment for this whole execution
    /// (noetl/ai-meta#90 Phase 2).  When set to a non-empty value, every
    /// playbook-step command of this execution (not the `__orchestrate__` drive
    /// command, which always goes to `system`) is stamped with this
    /// `execution_pool`, from which the EHDB feed routes it if published,
    /// instead of the path-derived default
    /// (`system` / `subscription` / `shared`).  The
    /// subscription continuous runtime passes the subscription's
    /// `dispatch.execution_pool` (or a header-directive `x-noetl-pool`
    /// override) so the firehose lands on an isolated segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution_pool: Option<String>,
    /// W3C distributed-trace context to stamp onto this execution's events
    /// (`meta.trace`) and propagate to its commands + child executions
    /// (noetl/ai-meta#90 Phase 2, RFC §7.4).  Shape:
    /// `{ "traceparent": "...", "tracestate": "...", "baggage": {...} }`.
    /// `execution_id` stays the primary NoETL trace key; this is the
    /// external join.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace: Option<serde_json::Value>,
    /// Opt-in exactly-once dedup (noetl/ai-meta#90 Phase 7, RFC §10 OQ1).
    /// When present, the server consults `noetl.subscription_dedup` scoped by
    /// `parent_execution_id` (the subscription) and collapses a duplicate
    /// delivery (same `dedup.key` within `dedup.window_secs`) to a single
    /// execution — no second `playbook_started`, no second command fan-out.
    /// Absent → no dedup (the default; at IoT volume a DB write per message
    /// is too costly, so dedup is opt-in per subscription).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dedup: Option<DedupSpec>,
    /// Cross-instance mode for a remote reference (`noetl://<B>/…` or
    /// `peer/<B>/…`): `import` or `delegate` (noetl/ai-meta#548 follow-up).
    /// Ignored unless `NOETL_CATALOG_REMOTE_CALLS=true`, except that
    /// `delegate` is then refused by name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<String>,
    /// Server-internal: the pin a delegated execution resolves inside (the
    /// one its calling root shares on this instance). Never read from JSON.
    #[serde(skip)]
    pub pin_override: Option<noetl_orchestrate_core::catalog::Pin>,
    /// noetl/ai-meta#559 2b: the parent's tool asks to park its await (free its
    /// slot) and be resumed by the server. Honoured only under
    /// `NOETL_PLAYBOOK_AWAIT_PARK`; ignored otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub await_park: Option<crate::services::await_park::AwaitPark>,
}

/// Opt-in dedup directive carried on an execute request (noetl/ai-meta#90
/// Phase 7).  The continuous subscription runtime stamps this only when the
/// `kind: Subscription` declares `dedup.enabled: true`; `key` is the resolved
/// `idempotency_key` header directive, falling back to the source `message_id`
/// (RFC §10 OQ8).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DedupSpec {
    /// The idempotency key to dedup on (idempotency_key directive → message_id).
    pub key: String,
    /// Window in seconds; a duplicate older than this is treated as fresh.
    #[serde(default = "default_dedup_window_secs")]
    pub window_secs: u64,
}

fn default_dedup_window_secs() -> u64 {
    crate::db::queries::subscription_dedup::DEFAULT_WINDOW_SECS
}

/// Per-execution command routing resolved once and threaded through every
/// `persist_engine_command` call so the initial command (this handler) and
/// every orchestrator follow-up (`events::trigger_orchestrator`) land on the
/// same dedicated pool segment and carry the same trace context.
///
/// It is persisted on the `playbook_started` event `meta` so the orchestrator
/// — which rebuilds state from the event log on each pass — can recover it.
#[derive(Debug, Clone, Default)]
pub(crate) struct CommandRouting {
    /// Dedicated pool / command-segment override for the whole execution.
    pub pool: Option<String>,
    /// W3C trace context (opaque JSON) propagated onto events + commands.
    pub trace: Option<serde_json::Value>,
}

impl CommandRouting {
    /// Recover the routing the `/api/execute` caller supplied from a
    /// `playbook_started` event's `meta` JSON (used by the orchestrator).
    pub(crate) fn from_started_meta(meta: &serde_json::Value) -> CommandRouting {
        CommandRouting {
            pool: meta
                .get("execution_pool")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            trace: meta.get("trace").filter(|v| !v.is_null()).cloned(),
        }
    }
}

/// Resolve a configured path-prefix → pool route (`NOETL_POOL_ROUTES`,
/// noetl/ai-meta#562). First matching prefix wins; malformed pairs and pool
/// names outside `[a-z0-9_-]` are ignored; `system/` paths are never rerouted
/// (the system pool owns orchestration). `None` → the path-derived default.
pub(crate) fn route_pool_for_path(routes: &str, path: &str) -> Option<String> {
    if routes.trim().is_empty() || path.starts_with("system/") {
        return None;
    }
    routes.split(',').find_map(|pair| {
        let (prefix, pool) = pair.trim().split_once('=')?;
        let (prefix, pool) = (prefix.trim(), pool.trim());
        let valid_pool = !pool.is_empty()
            && pool
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
        (!prefix.is_empty() && valid_pool && path.starts_with(prefix)).then(|| pool.to_string())
    })
}

impl ExecuteRequest {
    /// Validate the request.
    pub fn validate(&self) -> Result<(), String> {
        if self.path.is_none() && self.catalog_id.is_none() {
            return Err("Either 'path' or 'catalog_id' must be provided".to_string());
        }
        Ok(())
    }
}

/// Response for starting execution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecuteResponse {
    /// Execution ID.
    pub execution_id: String,
    /// Execution status.
    pub status: String,
    /// Number of commands generated.
    pub commands_generated: i32,
    /// A delegated call (`remote: delegate`): where it runs and where the
    /// caller polls. `execution_id` is then this server's call id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<crate::services::catalog_remote::Delegated>,
    /// noetl/ai-meta#559 2b: `true` when the server accepted `await_park` — the
    /// tool returns `pending_callback` and the server resumes the step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parked: Option<bool>,
}

/// Start playbook execution.
///
/// POST /api/execute
///
/// Creates playbook_started event and emits command.issued events.
/// All state is derived from events - no separate workflow/transition tables.
pub async fn execute(
    State(state): State<AppState>,
    Json(mut request): Json<ExecuteRequest>,
) -> Result<Json<ExecuteResponse>, AppError> {
    let park = request.await_park.take();
    let outcome = execute_one(&state, request, "single").await?;
    let fresh_local = outcome.status == "started" && outcome.remote.is_none();
    let child = outcome.execution_id;
    let mut response = outcome.into_response();
    // noetl/ai-meta#559 2b: park the parent's await. Only for a fresh local child
    // (a delegated or deduplicated one keeps today's wait); any refusal or error
    // leaves `parked` unset and the tool waits on its slot as before.
    if let (true, Some(park), true) = (state.config.playbook_await_park, park, fresh_local) {
        match crate::services::await_park::register(&state, child, park).await {
            Ok(true) => response.parked = Some(true),
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(child, %e, "await-park: register failed; the tool waits as today")
            }
        }
    }
    Ok(Json(response))
}

/// Hard cap on items in one `POST /api/execute/batch` call.  A runaway-loop
/// backstop set far above any real subscription batch (the runtime caps its
/// own batch at `RUNTIME_BATCH_DEFAULT`-ish); a larger request is rejected
/// rather than silently truncated.
const MAX_BATCH_ITEMS: usize = 1000;

/// Batch execute request (noetl/ai-meta#90 Phase 7, RFC §10 OQ12/#13).
#[derive(Debug, Deserialize)]
pub struct BatchExecuteRequest {
    /// One full execute request per message.  Each carries its own
    /// `path`/`payload`/`execution_pool`/`trace`/`parent_execution_id`/`dedup`,
    /// so the directive-resolved per-message routing + trace propagation +
    /// dedup are preserved inside the batch — a batch is N independent
    /// executions in one HTTP round-trip, not one shared execution.
    pub executions: Vec<ExecuteRequest>,
}

/// Per-item result in a batch response.  Partial failure is first-class: one
/// bad item yields an `error` entry, the rest still create executions.
#[derive(Debug, Clone, Serialize)]
pub struct BatchItemResult {
    /// Position in the request `executions` array — lets the caller correlate
    /// each result back to the message it submitted.
    pub index: usize,
    /// `"started"` | `"duplicate"` | `"error"`.
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution_id: Option<String>,
    #[serde(default)]
    pub commands_generated: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Batch execute response — per-item results plus a summary so the caller can
/// assert N→N without walking every entry.
#[derive(Debug, Serialize)]
pub struct BatchExecuteResponse {
    pub count: usize,
    pub started: usize,
    pub duplicates: usize,
    pub failed: usize,
    pub results: Vec<BatchItemResult>,
}

/// Start N executions in one request.
///
/// POST /api/execute/batch
///
/// Each element is processed independently through [`execute_one`] — the same
/// wire-format path the single endpoint uses — so per-message event
/// traceability, the directive/pool routing, the W3C trace propagation, and
/// the opt-in dedup window all behave exactly as for a one-at-a-time dispatch.
/// **Partial failure is contained**: a single item that fails to create an
/// execution becomes an `error` result at its index; the rest still run.  The
/// data-access boundary is intact — the server still owns every DB write; the
/// runtime only collapses N HTTP round-trips into one.
pub async fn execute_batch(
    State(state): State<AppState>,
    Json(request): Json<BatchExecuteRequest>,
) -> Result<Json<BatchExecuteResponse>, AppError> {
    let n = request.executions.len();
    if n == 0 {
        return Err(AppError::Validation(
            "execute batch requires a non-empty 'executions' array".to_string(),
        ));
    }
    if n > MAX_BATCH_ITEMS {
        return Err(AppError::Validation(format!(
            "execute batch size {} exceeds the {} cap",
            n, MAX_BATCH_ITEMS
        )));
    }

    let span = tracing::info_span!("execute.batch", batch_size = n);
    let _guard = span.enter();
    crate::metrics::record_execute_batch_size(n);

    let mut results = Vec::with_capacity(n);
    let mut started = 0usize;
    let mut duplicates = 0usize;
    let mut failed = 0usize;

    for (index, req) in request.executions.into_iter().enumerate() {
        match execute_one(&state, req, "batch").await {
            Ok(outcome) => {
                if outcome.status == "duplicate" {
                    duplicates += 1;
                } else {
                    started += 1;
                }
                results.push(BatchItemResult {
                    index,
                    status: outcome.status.to_string(),
                    execution_id: Some(outcome.execution_id.to_string()),
                    commands_generated: outcome.commands_generated,
                    error: None,
                });
            }
            Err(e) => {
                failed += 1;
                crate::metrics::record_execute_outcome("batch", "error");
                tracing::warn!(index, error = %e, "batch item failed (continuing)");
                results.push(BatchItemResult {
                    index,
                    status: "error".to_string(),
                    execution_id: None,
                    commands_generated: 0,
                    error: Some(e.to_string()),
                });
            }
        }
    }

    info!(
        batch_size = n,
        started, duplicates, failed, "execute batch complete"
    );

    Ok(Json(BatchExecuteResponse {
        count: n,
        started,
        duplicates,
        failed,
        results,
    }))
}

/// The outcome of creating (or deduplicating) one execution.  Shared by the
/// single (`/api/execute`) and batch (`/api/execute/batch`) entry points.
#[derive(Debug, Clone)]
pub(crate) struct ExecuteOutcome {
    pub execution_id: i64,
    /// `"started"` for a fresh execution, `"duplicate"` when the dedup window
    /// collapsed this delivery onto an existing execution.
    pub status: &'static str,
    pub commands_generated: i32,
    pub remote: Option<crate::services::catalog_remote::Delegated>,
}

impl ExecuteOutcome {
    fn into_response(self) -> ExecuteResponse {
        ExecuteResponse {
            execution_id: self.execution_id.to_string(),
            status: self.status.to_string(),
            commands_generated: self.commands_generated,
            remote: self.remote,
            parked: None,
        }
    }
}

/// Create (or dedup) one execution.  Factored out of the `/api/execute`
/// handler so the batch endpoint can reuse the exact same wire-format logic
/// per item (noetl/ai-meta#90 Phase 7).  `entry` is the metrics label
/// (`"single"` | `"batch"`).
pub(crate) async fn execute_one(
    state: &AppState,
    request: ExecuteRequest,
    entry: &'static str,
) -> Result<ExecuteOutcome, AppError> {
    // Validate request
    request.validate().map_err(AppError::Validation)?;

    debug!(
        "Execute request: path={:?}, catalog_id={:?}",
        request.path, request.catalog_id
    );

    // Cross-instance delegation (noetl/ai-meta#548 follow-up): a remote
    // reference in `delegate` mode starts nothing here. The owner runs it and
    // the caller polls this server's call id. Off → `None`, and the request
    // continues exactly as before.
    if let Some(path) = request.path.as_deref() {
        use crate::services::catalog_remote as remote;
        let ask = remote::DelegateAsk {
            path,
            version: request.version.as_ref(),
            digest: request.digest.as_deref(),
            remote: request.remote.as_deref(),
            payload: serde_json::to_value(&request.payload).unwrap_or_default(),
            parent_execution_id: request.parent_execution_id,
        };
        if let Some(target) = remote::wants_delegate(&ask)? {
            if request.dedup.is_some() || entry == "batch" {
                return Err(AppError::Validation(
                    "a delegated (remote: delegate) call takes no dedup and is not batchable"
                        .into(),
                ));
            }
            let (call_id, delegated) = remote::delegate(state, &target, ask).await?;
            crate::metrics::record_execute_outcome(entry, "delegated");
            return Ok(ExecuteOutcome {
                execution_id: call_id,
                status: "started",
                commands_generated: 0,
                remote: Some(delegated),
            });
        }
    }

    // Generate execution_id via the application-side snowflake
    // generator (Phase F R1.5 of noetl/ai-meta#49).  ID is
    // available before any I/O so spans + metrics can use it
    // immediately, retries stay idempotent, and planning and the
    // opt-in dedup window (below) can use it before the first write.
    let execution_id = state.snowflake.generate()?;

    // Resolve catalog entry — ONE read, carrying every column the rest of this
    // function needs (noetl/ai-meta#319 P2).
    let catalog = resolve_catalog(state, &request).await?;
    let catalog_id = catalog.catalog_id;
    let path = catalog.path.clone();

    info!(
        "Starting execution for path={}, catalog_id={}",
        path, catalog_id
    );

    // Seed the publish-gate's system-path memo from the path we just read, so
    // `should_publish` does not spend a THIRD read of this same row deciding
    // whether `system/` owns it.
    //
    // ⚠ Seeded with the CATALOG's path, not the request's spelling. The two can
    // differ (case, a redirected alias), and it is the catalog's that identifies
    // the row — memoising the request's would let a request spell its way past
    // the system-pool gate. `resolve_catalog` returns the `path` COLUMN, which is
    // the same value `is_system_execution`'s own query would have returned.
    crate::handlers::event_write::memoize_system_path(catalog_id, &path);

    // Get playbook from the row already in hand — no second query.
    let playbook_yaml = playbook_yaml_from(&catalog)?;

    // Parse playbook
    let playbook = crate::playbook::parser::parse_playbook(&playbook_yaml)?;

    // Build the effective workload by merging playbook YAML
    // `workload:` defaults with the request's `payload:` overrides.
    // The orchestrator persists this as the `workload` key on the
    // `playbook_started` event; ExecutionState::handle_event reads
    // it back on every subsequent orchestrator pass so downstream
    // steps see the same workload the start step did.
    //
    // Without this merge, the playbook YAML's `workload:` defaults
    // never reached anything past the start step: the playbook_started
    // event captured only the request payload — so when state.workload
    // is hydrated from that event, downstream steps' build_context
    // returned an empty `{}` and Jinja templates referencing
    // workload fields rendered to None.  See noetl/ai-meta#56.
    // `plan_initial_dispatch` renders the start step from this same map.
    let mut merged_workload = serde_json::Map::new();
    if let Some(serde_json::Value::Object(map)) = &playbook.workload {
        for (k, v) in map {
            merged_workload.insert(k.clone(), v.clone());
        }
    }
    for (k, v) in &request.payload {
        merged_workload.insert(k.clone(), v.clone());
    }
    let workload = serde_json::Value::Object(merged_workload);

    // Resolve the per-execution routing once (noetl/ai-meta#90 Phase 2).
    // A `trace` not supplied explicitly is inherited from the parent
    // execution when this is a child run, so a W3C trace propagates down
    // the whole playbook nesting (RFC §7.4) bounded by that nesting.
    let trace = match (&request.trace, request.parent_execution_id) {
        (Some(t), _) if !t.is_null() => Some(t.clone()),
        (_, Some(parent)) => inherit_parent_trace(state, parent).await,
        _ => None,
    };
    let routing = CommandRouting {
        pool: request
            .execution_pool
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| route_pool_for_path(&state.config.pool_routes, &path)),
        trace,
    };

    // Plan the start step before anything about this execution is written
    // (noetl/server#667). Whatever is wrong with it (no `start`, a bad
    // `loop.in`, a template that does not render) is a 422 here; found after
    // `playbook_started`, it would leave an execution RUNNING with no command.
    let initial_plan = plan_initial_dispatch(
        execution_id,
        catalog_id,
        &path,
        &playbook,
        &workload,
        state.config.atomic_item_context,
        state.config.template_options,
    )?;

    // Opt-in exactly-once dedup window (noetl/ai-meta#90 Phase 7, RFC §10
    // OQ1).  Claimed only once the request is known to be startable: a claim
    // taken before a 404/422 would answer the retry "duplicate" of an execution
    // that never existed (noetl/server#667).  A duplicate therefore pays for
    // the catalog read and the planning, but it still writes no pin or
    // `playbook_started` and fans out no command.  Scope is the subscription
    // (parent_execution_id); the claim is race-safe (INSERT … ON CONFLICT) so
    // two replicas can't both create an execution for the same key.
    if let Some(dedup) = request.dedup.as_ref() {
        let scope = request.parent_execution_id.unwrap_or(0);
        use crate::db::queries::subscription_dedup::{claim, DedupOutcome};
        match claim(
            state.pools.cluster(),
            scope,
            &dedup.key,
            dedup.window_secs,
            execution_id,
        )
        .await?
        {
            DedupOutcome::Duplicate {
                existing_execution_id,
            } => {
                emit_deduplicated_event(
                    state,
                    scope,
                    &dedup.key,
                    existing_execution_id,
                    execution_id,
                )
                .await;
                crate::metrics::record_execute_outcome(entry, "duplicate");
                info!(
                    subscription_id = scope,
                    existing_execution_id,
                    suppressed_execution_id = execution_id,
                    dedup_key = %dedup.key,
                    "dedup window collapsed a duplicate delivery to the existing execution"
                );
                return Ok(ExecuteOutcome {
                    execution_id: existing_execution_id,
                    status: "duplicate",
                    commands_generated: 0,
                    remote: None,
                });
            }
            DedupOutcome::Fresh => { /* reserved execution_id; proceed */ }
        }
    }

    // Execution pin (noetl/ai-meta#548), written BEFORE the first event so a
    // child — which can only be dispatched after `playbook_started` — always
    // finds its parent's pin. Fail closed: if the pin cannot be written, the
    // children would resolve to latest and the guarantee would be silently lost.
    let catalog_pin = match &catalog.pin {
        Some(pending) => {
            let pin = pending.to_row(execution_id, request.parent_execution_id, &playbook_yaml);
            crate::services::catalog_cas::insert_pin(state.pools.cluster(), &pin).await?;
            Some(pin.event_json())
        }
        None => None,
    };

    // Emit playbook_started event
    let start_event_id = emit_playbook_started_event(
        state,
        execution_id,
        catalog_id,
        &path,
        &workload,
        request.parent_execution_id,
        &routing,
        catalog_pin,
    )
    .await?;

    // Catalog-relation step 1: pin exactly what this execution is running into
    // the append-only log, tied to `execution_id`.
    //
    // AFTER `playbook_started`, so that stays the execution's first event and the
    // chain root — `get_latest_event(.., "playbook_started")` and the descriptor
    // seeding both depend on that ordering.
    //
    // `playbook_yaml` is the resolved content `parse_playbook` consumed and
    // `workload` is the EFFECTIVE post-merge workload, so what is recorded is what
    // the execution actually started with rather than what the request asked for.
    //
    // Returns `()` and swallows every failure: a snapshot is a record about an
    // execution, never a precondition for one. No-op unless
    // `NOETL_CATALOG_SNAPSHOT` is set.
    crate::handlers::catalog_snapshot::record(
        state,
        execution_id,
        &crate::handlers::catalog_snapshot::CatalogItem {
            catalog_id,
            path: path.clone(),
            kind: catalog.kind.clone(),
            version: catalog.version,
        },
        &playbook_yaml,
        &workload,
    )
    .await;

    // Write and publish what was planned for the start step
    let initial = dispatch_initial_plan(
        state,
        execution_id,
        catalog_id,
        start_event_id,
        &playbook,
        &routing,
        initial_plan,
    )
    .await?;

    info!(
        "Execution started: execution_id={}, commands_generated={}",
        execution_id, initial.commands_generated
    );

    crate::metrics::record_execute_outcome(entry, "new");
    // noetl/ai-meta#455 P4 — register the execution as an EPHEMERAL runtime unit, so a
    // live execution is discoverable while it runs.
    //
    // ⚠ Only on "started". A duplicate collapsed onto an existing execution started
    // nothing, and registering it would double-count the same unit.
    //
    // ⚠ Fail-soft: this runs on the execute path, which must not fail because a registry
    // write did.
    crate::runtime_registry::mirror_execution_started(execution_id);

    // noetl/server#668: an empty `start` loop issues no command, so no worker
    // completion will ever trigger the drive. Trigger it from the synthetic
    // `step.exit` instead.
    //
    // ⚠ AFTER `mirror_execution_started`: a start-only playbook completes inside
    // this call, and its deregistration must not run before the registration.
    //
    // Publish-only: the rows are not materialized yet, so `events_project` fires
    // the trigger once they are (read-your-writes).
    if let Some(exit_event_id) = initial.drive_from_event_id {
        if !crate::handlers::event_write::should_publish(state, catalog_id).await {
            if let Err(e) =
                crate::handlers::events::trigger_orchestrator(state, execution_id, exit_event_id)
                    .await
            {
                // The execution has started and its events are durable, so this is
                // not a request failure. `trigger_orchestrator` registers the
                // in-memory `orch_cache` slot on entry, so the reconcile poller can
                // retry a transient, non-terminal failure on the owning replica.
                // Best-effort: the slot does not survive a restart, and the poller
                // gives up after its no-progress cap.
                warn!(
                    execution_id,
                    exit_event_id,
                    error = %e,
                    "empty start loop: orchestrator trigger failed; the reconcile poller \
                     may retry it on the owning replica if the failure is transient"
                );
            }
        }
    }

    Ok(ExecuteOutcome {
        execution_id,
        status: "started",
        commands_generated: initial.commands_generated,
        remote: None,
    })
}

/// Emit a `subscription.message.deduplicated` event on the subscription's
/// lifecycle log (noetl/ai-meta#90 Phase 7) so a collapsed duplicate is
/// auditable end to end — which delivery was suppressed, which execution it
/// folded onto.  Keyed by the subscription id (`scope`); best-effort, since a
/// failed audit must never turn a correct dedup into an error.  The event type
/// is intentionally *not* one of the six lifecycle types the subscription
/// status query matches, so it can share the subscription's `execution_id`
/// without perturbing its lifecycle state (the Phase-4 fix, server#185).
async fn emit_deduplicated_event(
    state: &AppState,
    scope: i64,
    dedup_key: &str,
    existing_execution_id: i64,
    suppressed_execution_id: i64,
) {
    let event_id = match state.snowflake.generate() {
        Ok(id) => id,
        Err(e) => {
            tracing::warn!(subscription_id = scope, error = %e, "dedup audit: snowflake gen failed");
            return;
        }
    };
    // noetl.event.catalog_id is NOT NULL with an FK to noetl.catalog, so the
    // dedup audit must carry the subscription's own catalog_id.  Read it back
    // from the subscription scope's lifecycle events (its execution_id ==
    // scope).  Best-effort: if it can't be resolved, skip the audit rather
    // than turning a correct dedup into an error.
    // RFC #115 Phase 6: under `event_read_path=audit_only`, serve the scope's
    // catalog_id from the in-memory execute-time descriptor — ZERO `noetl.event`
    // read.  Cold descriptor falls through to the scan (counted `scan`).
    let audit_only = matches!(
        state.config.event_read_path,
        crate::config::EventReadPath::AuditOnly
    );
    // Read the (possibly KV-coherent) descriptor once.
    let desc_catalog: Option<i64> = if audit_only {
        state
            .exec_descriptors
            .get(scope)
            .await
            .map(|d| d.catalog_id)
            .filter(|c| *c != 0)
    } else {
        None
    };
    let catalog_id: Option<i64> = if let Some(cid) = desc_catalog {
        crate::metrics::record_event_hotpath_read("dedup_audit_catalog", "served_descriptor");
        Some(cid)
    } else if audit_only {
        // Cold descriptor under audit_only: catalog_id from `noetl.command` — the
        // synchronous queue — ZERO `noetl.event` read.
        crate::metrics::record_event_hotpath_read("dedup_audit_catalog", "served_command");
        sqlx::query_scalar("SELECT catalog_id FROM noetl.command WHERE execution_id = $1 LIMIT 1")
            .bind(scope)
            .fetch_optional(state.pools.pool_for(scope))
            .await
            .ok()
            .flatten()
    } else {
        crate::metrics::record_event_hotpath_read("dedup_audit_catalog", "scan");
        sqlx::query_scalar(
            "SELECT catalog_id FROM noetl.event WHERE execution_id = $1 ORDER BY event_id ASC LIMIT 1",
        )
        .bind(scope)
        .fetch_optional(state.pools.pool_for(scope))
        .await
        .ok()
        .flatten()
    };
    let Some(catalog_id) = catalog_id else {
        tracing::debug!(
            subscription_id = scope,
            "dedup audit: no catalog_id for scope; skipping audit event"
        );
        return;
    };
    let context = serde_json::json!({
        "subscription_id": scope.to_string(),
        "dedup_key": dedup_key,
        "original_execution_id": existing_execution_id.to_string(),
        "suppressed_execution_id": suppressed_execution_id.to_string(),
        "duplicate_suppressed": true,
    });
    let meta = serde_json::json!({
        "emitted_at": chrono::Utc::now().to_rfc3339(),
        "emitter": "control_plane",
    });
    // CQRS write-path chokepoint (#103 2d-3); best-effort, mirrors the prior
    // warn-on-failure.
    let ev = crate::handlers::event_write::EventRow::new(
        event_id,
        scope,
        catalog_id,
        "subscription.message.deduplicated",
        "DEDUPLICATED",
        chrono::Utc::now(),
    )
    .with_nodes("subscription", "ingress")
    .with_node_type("subscription")
    .with_context(context)
    .with_meta(meta);
    if let Err(e) =
        crate::handlers::event_write::emit_event(state, state.pools.pool_for(scope), ev).await
    {
        tracing::warn!(subscription_id = scope, error = %e, "dedup audit event insert failed (non-fatal)");
    }
}

/// Resolve catalog entry from path or catalog_id.
/// Everything `execute_one` needs from `noetl.catalog`, read **once**.
///
/// Before noetl/ai-meta#319 P2 the same catalog row was read **four times** on
/// every `/api/execute`: `resolve_catalog` (id/path/version), `get_playbook_yaml`
/// (content/payload), `is_system_execution` (path), and `catalog_snapshot::record`
/// (path/kind/version). Each was individually reasonable and each cost a full
/// pgbouncer → cloud-sql-proxy → Cloud SQL round-trip, measured at **13-20 ms**
/// from inside the server pod — so the redundancy was ~45-60 ms of a ~150 ms
/// request.
///
/// ⚠ This is **not a cache**. The row is still read fresh on every request, from
/// the same query with the same predicate; only the *repeats* are gone. A newly
/// registered version, an archive, or an out-of-band content edit is therefore
/// picked up on the very next request exactly as before — there is no window in
/// which a stale definition can be served, because nothing is retained.
#[derive(Debug, Clone)]
pub(crate) struct ResolvedCatalog {
    pub catalog_id: i64,
    pub path: String,
    pub kind: String,
    pub version: i16,
    pub content: Option<String>,
    pub payload: Option<serde_json::Value>,
    /// The pin to write for this execution, when `NOETL_CATALOG_PINNING` is
    /// active (noetl/ai-meta#548). `None` on the legacy path.
    pub pin: Option<crate::services::catalog_cas::PendingPin>,
}

/// Pinned resolution (noetl/ai-meta#548): the root resolves to a version and a
/// digest under a fresh watermark. A child of a pinned execution resolves inside
/// its parent's pin. The SQL lives in `services::catalog_cas`, not here.
async fn resolve_pinned(state: &AppState, request: &ExecuteRequest) -> AppResult<ResolvedCatalog> {
    let pending = crate::services::catalog_cas::resolve_execute(
        state.pools.cluster(),
        request.path.as_deref(),
        request.catalog_id,
        request.version.as_ref(),
        request.digest.as_deref(),
        request.parent_execution_id,
        request.pin_override.clone(),
    )
    .await?;
    let row = pending.row.clone();
    Ok(ResolvedCatalog {
        catalog_id: row.catalog_id,
        path: row.path,
        kind: row.kind,
        version: row.version,
        content: row.content,
        payload: row.payload,
        pin: Some(pending),
    })
}

async fn resolve_catalog(state: &AppState, request: &ExecuteRequest) -> AppResult<ResolvedCatalog> {
    if crate::services::catalog_cas::pinning_active() {
        return resolve_pinned(state, request).await;
    }
    if let Some(catalog_id) = request.catalog_id {
        // Lookup by catalog_id (Phase F R4-3: noetl.catalog is cluster-wide)
        let entry = sqlx::query_as::<
            _,
            (
                i64,
                String,
                String,
                i16,
                Option<String>,
                Option<serde_json::Value>,
            ),
        >(
            "SELECT catalog_id, path, kind, version, content, payload \
                 FROM noetl.catalog WHERE catalog_id = $1",
        )
        .bind(catalog_id)
        .fetch_optional(state.pools.cluster())
        .await?
        .ok_or_else(|| AppError::NotFound(format!("Catalog entry not found: {}", catalog_id)))?;

        Ok(ResolvedCatalog {
            catalog_id: entry.0,
            path: entry.1,
            kind: entry.2,
            version: entry.3,
            content: entry.4,
            payload: entry.5,
            pin: None,
        })
    } else if let Some(path) = &request.path {
        // Lookup by path (latest version; Phase F R4-3: cluster-wide)
        let entry = sqlx::query_as::<
            _,
            (
                i64,
                String,
                i16,
                String,
                Option<String>,
                Option<serde_json::Value>,
            ),
        >(
            // noetl/ai-meta#237 — an archived entry is retired: it must not
            // resolve by PATH, which is how everything normally runs.
            // Resolution by explicit `catalog_id` (above) deliberately still
            // works, so a historical version can be re-run on purpose.
            //
            // ⚠ The predicate is CONDITIONAL on the column existing. Hard-coding
            // it took production down: the server cannot create the column
            // (the table is owned by another role), so on a database without
            // it every execute-by-path returned 500. When absent this is the
            // empty string and the query is byte-identical to pre-soft-delete.
            &format!(
                // `version` is selected for the catalog read-source
                // comparison (RFC step 3 §5). Same query plan; the column is
                // ignored entirely under the default `postgres` mode.
                "SELECT catalog_id, path, version, kind, content, payload \
                     FROM noetl.catalog \
                     WHERE path = $1{archived} \
                     ORDER BY version DESC LIMIT 1",
                archived = crate::db::queries::catalog::archived_filter()
            ),
        )
        .bind(path)
        .fetch_optional(state.pools.cluster())
        .await?
        .ok_or_else(|| AppError::NotFound(format!("Playbook not found: {}", path)))?;

        // Catalog read-source ladder (RFC step 3 §5). Under the default
        // `postgres` mode this is a single branch and returns immediately: no
        // fold, no relay call, no extra query. A mode that is switched off must
        // cost nothing, or "switched off" is not a real rollback.
        //
        // `verify` compares the relation's answer with the one just resolved and
        // records the outcome; it serves the Postgres answer either way. `tier`
        // is the cutover and is an owner decision — it is NOT taken here, and
        // the relation's answer is never substituted below.
        let resolved = ResolvedCatalog {
            catalog_id: entry.0,
            path: entry.1.clone(),
            kind: entry.3.clone(),
            version: entry.2,
            content: entry.4.clone(),
            payload: entry.5.clone(),
            pin: None,
        };

        let m = crate::handlers::catalog_read::mode();
        if !m.consults_relation() {
            return Ok(resolved);
        }

        let rel = crate::handlers::catalog_read::cached_relation().await;
        let outcome = crate::handlers::catalog_read::compare_latest(
            rel.as_ref(),
            &entry.1,
            Some(entry.2 as i32),
        );
        crate::handlers::catalog_read::record(outcome);
        if outcome == "disagree" {
            tracing::warn!(
                target: "noetl_server::catalog_read",
                path = %entry.1, incumbent_version = entry.2,
                "catalog relation disagrees with the incumbent on the resolved version; \
                 serving the incumbent"
            );
        }

        // The cutover (RFC step 3 §5). ⚠⚠ Fail-closed: `serve_decision` returns
        // the relation's entry ONLY on `agree`, so `tier` can never serve a
        // worse answer than the database — a stale relation (the 60s
        // read-your-writes window) resolves as `fold_missing` and keeps the
        // incumbent rather than failing to find a playbook that exists.
        let served =
            crate::handlers::catalog_read::serve_decision(m, rel.as_ref(), outcome, &entry.1);
        match served {
            // ⚠ The relation may name a DIFFERENT row than the incumbent, and the
            // one-read widening above loaded the INCUMBENT's content. Serving the
            // relation's id with the incumbent's YAML would run one playbook while
            // claiming to run another — the exact silent-substitution failure the
            // fail-closed `serve_decision` exists to prevent. So when the ids
            // differ, pay a second read for the row actually being served. This
            // costs nothing under `postgres`/`verify` (the modes that ship): both
            // return the incumbent, whose content is already in hand.
            Some(e) if e.catalog_id != resolved.catalog_id => {
                crate::handlers::catalog_read::record_served("relation");
                load_catalog_by_id(state, e.catalog_id).await
            }
            Some(_) => {
                crate::handlers::catalog_read::record_served("relation");
                Ok(resolved)
            }
            None => {
                crate::handlers::catalog_read::record_served("incumbent");
                Ok(resolved)
            }
        }
    } else {
        Err(AppError::Validation(
            "Either path or catalog_id must be provided".to_string(),
        ))
    }
}

/// Load one catalog row by id, as `ResolvedCatalog`.
///
/// Only reached when the read-source ladder elects to serve a row OTHER than the
/// incumbent — see the call site. Not on the shipping path.
async fn load_catalog_by_id(state: &AppState, catalog_id: i64) -> AppResult<ResolvedCatalog> {
    let entry = sqlx::query_as::<
        _,
        (
            i64,
            String,
            String,
            i16,
            Option<String>,
            Option<serde_json::Value>,
        ),
    >(
        "SELECT catalog_id, path, kind, version, content, payload \
             FROM noetl.catalog WHERE catalog_id = $1",
    )
    .bind(catalog_id)
    .fetch_optional(state.pools.cluster())
    .await?
    .ok_or_else(|| AppError::NotFound(format!("Catalog entry not found: {}", catalog_id)))?;

    Ok(ResolvedCatalog {
        catalog_id: entry.0,
        path: entry.1,
        kind: entry.2,
        version: entry.3,
        content: entry.4,
        payload: entry.5,
        pin: None,
    })
}

/// The playbook YAML carried by an already-read catalog row.
///
/// Raw `content` wins; a row that stores the definition as a JSON `payload`
/// instead is converted. Was a second `SELECT content, payload FROM noetl.catalog`
/// (noetl/ai-meta#319 P2) — the columns now arrive with the resolution, so this is
/// a **pure function**: same inputs, same result, no I/O, unit-testable without a
/// database. The row it reads is the row resolution just read, so "the YAML the
/// parser consumed" and "the row this execution resolved to" cannot drift apart —
/// with two reads they could, if the catalog changed between them.
pub(crate) fn playbook_yaml_from(entry: &ResolvedCatalog) -> AppResult<String> {
    match (&entry.content, &entry.payload) {
        (Some(content), _) if !content.is_empty() => Ok(content.clone()),
        (_, Some(payload)) => serde_yaml::to_string(payload)
            .map_err(|e| AppError::Internal(format!("Failed to convert payload to YAML: {}", e))),
        _ => Err(AppError::NotFound(format!(
            "No playbook content found for catalog_id: {}",
            entry.catalog_id
        ))),
    }
}

/// The `playbook_started` context every later drive pass rebuilds its template
/// context from. Shared with [`cursor_start_context`], so a cursor claim on
/// `start` renders against what later passes will see.
fn playbook_started_context(
    execution_id: i64,
    catalog_id: i64,
    path: &str,
    workload: &serde_json::Value,
) -> serde_json::Value {
    serde_json::json!({
        "catalog_id": catalog_id.to_string(),
        "execution_id": execution_id.to_string(),
        "path": path,
        "workload": workload,
    })
}

/// Emit playbook_started event.
#[allow(clippy::too_many_arguments)]
async fn emit_playbook_started_event(
    state: &AppState,
    execution_id: i64,
    catalog_id: i64,
    path: &str,
    workload: &serde_json::Value,
    parent_execution_id: Option<i64>,
    routing: &CommandRouting,
    catalog_pin: Option<serde_json::Value>,
) -> AppResult<i64> {
    let event_id = state.snowflake.generate()?;

    let mut context = playbook_started_context(execution_id, catalog_id, path, workload);
    // ⚠ Under `catalog_pin`, never `version`: `WorkflowState` re-exposes a
    // context `version` key into templates (orchestrate-core state.rs).
    if let (Some(pin), serde_json::Value::Object(m)) = (catalog_pin, &mut context) {
        m.insert("catalog_pin".to_string(), pin);
    }

    // Persist the per-execution routing (pool segment + trace) on the
    // start event's meta so the orchestrator — which rebuilds state from
    // the event log on each pass — recovers it for every follow-up command
    // (noetl/ai-meta#90 Phase 2).
    let mut meta = serde_json::json!({
        "emitted_at": chrono::Utc::now().to_rfc3339(),
        "emitter": "control_plane",
    });
    if let serde_json::Value::Object(ref mut m) = meta {
        if let Some(pool) = routing.pool.as_ref() {
            m.insert("execution_pool".to_string(), serde_json::json!(pool));
        }
        if let Some(trace) = routing.trace.as_ref() {
            m.insert("trace".to_string(), trace.clone());
        }
    }

    // Stateless off-server drive edge (RFC #115 Phase 4 remainder,
    // noetl/ai-meta#107 step 2): seed the execute-time descriptor with the two
    // execution-scoped, immutable facts the drive dispatch needs — catalog_id +
    // the routing meta — so under `NOETL_STATE_BUILDER=offserver` the drive can
    // route the orchestrate command WITHOUT rebuilding `WorkflowState` (ZERO
    // `noetl.event` reads on the drive path).  Seeded here, the first place both
    // are known; read in `events::trigger_orchestrator_inner`'s stateless branch.
    state
        .exec_descriptors
        .seed(execution_id, catalog_id, Some(meta.clone()))
        .await;

    // CQRS write-path chokepoint (#103 2d-3): INSERT (gate off) or publish (on).
    let ev = crate::handlers::event_write::EventRow::new(
        event_id,
        execution_id,
        catalog_id,
        "playbook_started",
        "STARTED",
        chrono::Utc::now(),
    )
    .with_nodes("playbook", path)
    .with_node_type("execution")
    .with_parent_execution_id(parent_execution_id)
    .with_context(context)
    .with_meta(meta);
    crate::handlers::event_write::emit_event(state, state.pools.pool_for(execution_id), ev).await?;

    Ok(event_id)
}

/// Inherit the W3C trace context (RFC §7.4) from a parent execution's
/// `playbook_started` event so a child run joins the same distributed trace.
/// Best-effort: a missing parent / missing trace simply yields `None`.
async fn inherit_parent_trace(
    state: &AppState,
    parent_execution_id: i64,
) -> Option<serde_json::Value> {
    // RFC #115 Phase 6: under `event_read_path=audit_only`, read the parent's
    // trace off its in-memory execute-time descriptor (its `routing_meta` is the
    // `playbook_started` meta this query reads) — ZERO `noetl.event` read.  A cold
    // parent descriptor falls through to the scan (counted `scan`).
    if matches!(
        state.config.event_read_path,
        crate::config::EventReadPath::AuditOnly
    ) {
        if let Some(desc) = state.exec_descriptors.get(parent_execution_id).await {
            if desc.catalog_id != 0 {
                crate::metrics::record_event_hotpath_read(
                    "inherit_parent_trace",
                    "served_descriptor",
                );
                return desc
                    .routing_meta
                    .as_ref()
                    .and_then(|m| m.get("trace"))
                    .filter(|v| !v.is_null())
                    .cloned();
            }
        }
        // Cold parent descriptor under audit_only: the W3C trace lives only in the
        // parent's `playbook_started` meta (no `noetl.command` source).  Trace
        // inheritance is best-effort observability — return None (the child opens
        // a fresh trace segment) rather than scan `noetl.event`, keeping the
        // never-scan invariant.  Only the parent-restart path is affected.
        crate::metrics::record_event_hotpath_read("inherit_parent_trace", "served_none_cold");
        return None;
    }
    crate::metrics::record_event_hotpath_read("inherit_parent_trace", "scan");

    let meta: Option<serde_json::Value> = sqlx::query_scalar(
        "SELECT meta FROM noetl.event WHERE execution_id = $1 AND event_type = 'playbook_started' \
         ORDER BY event_id ASC LIMIT 1",
    )
    .bind(parent_execution_id)
    .fetch_optional(state.pools.pool_for(parent_execution_id))
    .await
    .ok()
    .flatten();
    meta.and_then(|m| m.get("trace").filter(|v| !v.is_null()).cloned())
}

/// Marker key for an offloaded command context (noetl/ai-meta#114).  When a
/// `command.issued` event's `{tool_config, args, render_context}` exceeds
/// [`AppConfig::command_context_max_bytes`](crate::config::AppConfig), the full
/// context is stashed in `noetl.result_store` and the event + command row carry
/// only `{ "__context_ref__": "noetl://…", "__context_bytes__": N }` as their
/// context.  The budget (default 512KB) covers the serialised context, not the
/// whole published event.
/// `get_command` / `claim_command` resolve it back before the worker sees the
/// command; if that fails, the marker is returned as-is.
pub(crate) const COMMAND_CONTEXT_REF_KEY: &str = "__context_ref__";

/// Logical `name` segment used for offloaded command contexts in the result
/// store.  A constant (not the step name) keeps the `noetl://` URI parseable
/// regardless of step-name characters and unambiguous to spot in the store.
/// Shared with the permanent-log-lean strip (noetl/ai-meta#196), which reuses
/// the same offload shape so `resolve_command_context_ref` hydrates it.
pub(crate) const COMMAND_CONTEXT_RESULT_NAME: &str = "__command_context__";

/// Offload an over-budget command context to the result store, returning a tiny
/// `{ "__context_ref__": "noetl://…", "__context_bytes__": N }` marker in its
/// place (noetl/ai-meta#114).
///
/// The off-server orchestrate drive embeds the full resolved upstream context
/// into the next step's `render_context` when `refs_in_state` is false; for a
/// large-context fixture this balloons the `command.issued` event past 1MB.  (On
/// the former NATS transport that exceeded `max_payload`, so the publish never
/// acked and the execution wedged.)  This keeps the context carried on the event
/// within its budget (`command_context_max_bytes`, default 512KB) while the full
/// context lives durably in `noetl.result_store`, resolved on the read side
/// exactly like the #113 drive-result offload.
///
/// Returns the original `cmd_context` untouched when it is within budget (the
/// common case — ordinary commands are a few KB), so the hot path is a single
/// `serde_json::to_vec` length check with no extra DB round-trip.
async fn maybe_offload_command_context(
    state: &AppState,
    execution_id: i64,
    cmd_context: serde_json::Value,
) -> AppResult<serde_json::Value> {
    let max_bytes = state.config.command_context_max_bytes;
    let bytes = match serde_json::to_vec(&cmd_context) {
        Ok(v) => v.len(),
        // If it can't even be serialised, hand it back unchanged — emit_event
        // will surface the real encode error at the publish boundary.
        Err(_) => return Ok(cmd_context),
    };
    if bytes <= max_bytes {
        return Ok(cmd_context);
    }

    let result_store = crate::services::result_store::ResultStoreService::new(
        state.pools.pool_for(execution_id).clone(),
        state.snowflake.clone(),
    );
    let put = result_store
        .put(
            execution_id,
            &crate::services::result_store::PutResultBody {
                name: COMMAND_CONTEXT_RESULT_NAME.to_string(),
                data: cmd_context,
                scope: "execution".to_string(),
                source_step: None,
                store: None,
                ttl: None,
                correlation: None,
                compress: false,
            },
        )
        .await?;

    crate::metrics::record_orchestrate_drive("context_offloaded");
    debug!(
        execution_id,
        bytes,
        max_bytes,
        noetl_ref = %put.r#ref,
        "command context exceeded budget — offloaded to result store (noetl/ai-meta#114)"
    );

    Ok(serde_json::json!({
        COMMAND_CONTEXT_REF_KEY: put.r#ref,
        "__context_bytes__": bytes,
    }))
}

/// Persist one engine-generated command + its `command.issued`
/// event + its command-bus notification.
///
/// Used by `dispatch_initial_plan` (the `/api/execute` path) for a
/// single start command and for the start-step loop iterations
/// dispatched up front (all of them in parallel mode, only the first
/// in sequential mode).
/// Cursor claims on start and the orchestrator's follow-up commands
/// (`events.rs`) go through [`persist_engine_commands_batch`], which
/// keeps the same per-command wire format (noetl/ai-meta#49 phases
/// B+C+D-R1).
///
/// `step` is read for `args` (which the worker copies into the
/// tool config) and the canonical `step` name.  `command.tool`
/// supplies the rendered tool kind + config.  The function
/// generates a fresh `event_id` snowflake for the `command.issued`
/// row, derives `command_id` from `(execution_id, step, event_id)`,
/// and dispatches the notification via `publish_command_notification`
/// (an explicit `routing.pool` wins over the path-based pool).
///
/// Returns the new `event_id` so callers can attribute downstream
/// events back to this command.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn persist_engine_command(
    state: &AppState,
    execution_id: i64,
    catalog_id: i64,
    parent_event_id: i64,
    step: &crate::playbook::types::Step,
    command: &crate::engine::commands::Command,
    render_context: &HashMap<String, serde_json::Value>,
    playbook: &crate::playbook::types::Playbook,
    routing: &CommandRouting,
) -> AppResult<i64> {
    let event_id = state.snowflake.generate()?;

    // R3b iterator fan-out: include the iteration index in
    // command_id so each per-iteration command row has a unique
    // identifier (the noetl.command primary key is per-execution
    // command_id), and the worker can correlate its emitted events
    // back to the right iteration.  Plain steps keep the
    // pre-existing 3-segment shape `<exec>:<step>:<event>`.
    let command_id = if let Some(iter) = command.iterator.as_ref() {
        format!(
            "{}:{}:{}:i{}",
            execution_id, step.step, event_id, iter.index
        )
    } else {
        format!("{}:{}:{}", execution_id, step.step, event_id)
    };

    let cmd_args = match &step.args {
        Some(map) => serde_json::to_value(map).unwrap_or_else(|_| serde_json::json!({})),
        None => serde_json::json!({}),
    };
    // Offload an over-budget context to the result store + ref marker so the
    // context on the published `command.issued` event stays within its budget
    // (`command_context_max_bytes`, default 512KB; noetl/ai-meta#114).
    // Within-budget contexts pass through unchanged.
    let cmd_context = maybe_offload_command_context(
        state,
        execution_id,
        serde_json::json!({
            "tool_config": command.tool.config,
            "args": cmd_args,
            "render_context": render_context,
        }),
    )
    .await?;

    // Base meta — extended below with iteration_index/_total for
    // iterator commands so `state.apply_event` (Phase D R3b state
    // aggregation) sees the per-event iteration index on the
    // matching `command.completed` row when the worker echoes
    // meta forward.
    let mut cmd_meta = serde_json::json!({
        "command_id": command_id,
        "step": step.step,
        "tool_kind": command.tool.kind,
        "max_attempts": 3,
        "attempt": 1,
        "execution_id": execution_id.to_string(),
        "catalog_id": catalog_id.to_string(),
        "actionable": true,
    });
    if let Some(iter) = command.iterator.as_ref() {
        if let serde_json::Value::Object(ref mut map) = cmd_meta {
            map.insert("iteration_index".to_string(), serde_json::json!(iter.index));
            map.insert("iteration_total".to_string(), serde_json::json!(iter.total));
            map.insert(
                "iterator_step".to_string(),
                serde_json::json!(iter.iterator_step.clone()),
            );
            map.insert(
                "item_var".to_string(),
                serde_json::json!(iter.item_var.clone()),
            );
        }
    }
    // Thread the W3C trace context onto the command.issued event meta so the
    // event log carries the external trace join and the worker can attach it
    // to its dispatch span (noetl/ai-meta#90 Phase 2, RFC §7.4).
    if let Some(trace) = routing.trace.as_ref() {
        if let serde_json::Value::Object(ref mut map) = cmd_meta {
            map.insert("trace".to_string(), trace.clone());
        }
    }
    // Carry the command's own metadata (e.g. the cursor-loop phase/frame for
    // mode: cursor, noetl/ai-meta#100) onto the command.issued event meta so a
    // later orchestrator pass can recognise the claim vs body command by
    // correlating the completion back to this issued event via command_id.
    if let Some(serde_json::Value::Object(extra)) = command.metadata.as_ref() {
        if let serde_json::Value::Object(ref mut map) = cmd_meta {
            for (k, v) in extra {
                map.insert(k.clone(), v.clone());
            }
        }
    }

    // CQRS write-path chokepoint (#103 2d-3): the command.issued EVENT goes
    // through emit_event (INSERT gate-off / publish gate-on).  The noetl.command
    // ROW below stays a synchronous INSERT — it's the command queue, not the
    // event log (#103 is event-log-scoped), and the worker fetches command
    // config from noetl.command, so it must be present read-your-writes.
    // The real predecessor event (RFC #115 §4.1) — the chain head before this
    // command.issued advances it (see persist_engine_commands_batch).
    let issuing_event = state
        .chain_heads
        .head(execution_id)
        .await
        .unwrap_or(parent_event_id);
    let ev = crate::handlers::event_write::EventRow::new(
        event_id,
        execution_id,
        catalog_id,
        "command.issued",
        "PENDING",
        chrono::Utc::now(),
    )
    .with_node(&step.step)
    .with_node_type(command.tool.kind.as_str())
    .with_context(cmd_context.clone())
    .with_meta(cmd_meta.clone())
    .with_parent_event_id(parent_event_id);
    crate::handlers::event_write::emit_event(state, state.pools.pool_for(execution_id), ev).await?;

    if let Err(e) = insert_command_row(
        state,
        execution_id,
        event_id,
        catalog_id,
        parent_event_id,
        issuing_event,
        &step.step,
        command.tool.kind.as_str(),
        &cmd_context,
        &cmd_meta,
    )
    .await
    {
        crate::metrics::record_command_row_insert_failed("single");
        tracing::warn!(
            error = %e,
            execution_id,
            event_id,
            "Failed to insert noetl.command row (non-fatal — event log is source of truth)"
        );
    }

    publish_command_notification(
        state,
        execution_id,
        event_id,
        &command_id,
        &step.step,
        command.tool.kind.as_str(),
        playbook,
        routing,
    )
    .await?;

    Ok(event_id)
}

/// Batch variant of [`persist_engine_command`] (noetl/ai-meta#102 step 1).
///
/// A cursor fan-out issues one body command per row — on a 50-row frame that's
/// ~100 individual `INSERT`s (event + command per call) through PgBouncer to a
/// small Cloud SQL, the write-path bottleneck.  This collapses the whole batch
/// into **two multi-row `INSERT`s** (all `command.issued` events, then all
/// `noetl.command` rows) via `QueryBuilder`, then loops the command-bus publishes
/// (those go to the in-cluster EHDB writer, not the DB).  When `should_publish` is
/// true the events are published to EHDB instead, and only the `noetl.command`
/// rows are `INSERT`ed synchronously.  Per-command row content
/// is identical to the single path — same `command_id` derivation, `cmd_context`,
/// and `cmd_meta` (iterator / trace / cursor metadata).
///
/// Returns the number of commands persisted.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn persist_engine_commands_batch(
    state: &AppState,
    execution_id: i64,
    catalog_id: i64,
    parent_event_id: i64,
    commands: &[crate::engine::commands::Command],
    playbook: &crate::playbook::types::Playbook,
    routing: &CommandRouting,
    // noetl/ai-meta#561 fused ingest: orchestration events (step.enter, …) to
    // write AHEAD of the `command.issued` rows in the same `emit_events` call.
    // From the orchestrator, empty unless `NOETL_EVENT_PUBLISH_BATCH`; a cursor
    // loop on `start` always passes its `step.enter` (noetl/server#667).
    fused_events: Vec<crate::handlers::event_write::EventRow>,
) -> AppResult<i32> {
    if commands.is_empty() {
        if !fused_events.is_empty() {
            crate::handlers::event_write::emit_events(
                state,
                state.pools.pool_for(execution_id),
                &fused_events,
            )
            .await?;
        }
        return Ok(0);
    }

    // A command whose step is unknown is a hard orchestrator bug (same as the
    // single path's `ok_or_else`).  Surface it before touching the DB.
    struct Prepared<'a> {
        event_id: i64,
        command_id: String,
        num_command_id: i64,
        step_name: &'a str,
        tool_kind: &'a str,
        cmd_context: serde_json::Value,
        cmd_meta: serde_json::Value,
    }

    let now = chrono::Utc::now();
    let mut prepared: Vec<Prepared> = Vec::with_capacity(commands.len());
    for command in commands {
        let step = playbook.get_step(&command.step_name).ok_or_else(|| {
            AppError::Internal(format!(
                "Orchestrator returned command for unknown step '{}'",
                command.step_name
            ))
        })?;
        let render_context: HashMap<String, serde_json::Value> =
            command.context.clone().unwrap_or_default();

        let event_id = state.snowflake.generate()?;
        let command_id = if let Some(iter) = command.iterator.as_ref() {
            format!(
                "{}:{}:{}:i{}",
                execution_id, step.step, event_id, iter.index
            )
        } else {
            format!("{}:{}:{}", execution_id, step.step, event_id)
        };

        let cmd_args = match &step.args {
            Some(map) => serde_json::to_value(map).unwrap_or_else(|_| serde_json::json!({})),
            None => serde_json::json!({}),
        };
        // Offload an over-budget context to the result store + ref marker so the
        // context on the published `command.issued` event stays within its budget
        // (`command_context_max_bytes`, default 512KB; noetl/ai-meta#114).  This
        // is the hot drive path — the next-step command a large-context fixture
        // produces is exactly the one that blows the budget.  Within-budget
        // contexts pass through unchanged.
        let cmd_context = maybe_offload_command_context(
            state,
            execution_id,
            serde_json::json!({
                "tool_config": command.tool.config,
                "args": cmd_args,
                "render_context": render_context,
            }),
        )
        .await?;

        let mut cmd_meta = serde_json::json!({
            "command_id": command_id,
            "step": step.step,
            "tool_kind": command.tool.kind,
            "max_attempts": 3,
            "attempt": 1,
            "execution_id": execution_id.to_string(),
            "catalog_id": catalog_id.to_string(),
            "actionable": true,
        });
        if let Some(iter) = command.iterator.as_ref() {
            if let serde_json::Value::Object(ref mut map) = cmd_meta {
                map.insert("iteration_index".to_string(), serde_json::json!(iter.index));
                map.insert("iteration_total".to_string(), serde_json::json!(iter.total));
                map.insert(
                    "iterator_step".to_string(),
                    serde_json::json!(iter.iterator_step.clone()),
                );
                map.insert(
                    "item_var".to_string(),
                    serde_json::json!(iter.item_var.clone()),
                );
            }
        }
        if let Some(trace) = routing.trace.as_ref() {
            if let serde_json::Value::Object(ref mut map) = cmd_meta {
                map.insert("trace".to_string(), trace.clone());
            }
        }
        if let Some(serde_json::Value::Object(extra)) = command.metadata.as_ref() {
            if let serde_json::Value::Object(ref mut map) = cmd_meta {
                for (k, v) in extra {
                    map.insert(k.clone(), v.clone());
                }
            }
        }

        prepared.push(Prepared {
            event_id,
            command_id,
            num_command_id: state.snowflake.generate()?,
            step_name: step.step.as_str(),
            tool_kind: command.tool.kind.as_str(),
            cmd_context,
            cmd_meta,
        });
    }

    let pool = state.pools.pool_for(execution_id);

    // Multi-row `command.issued` EVENTS through the CQRS chokepoint (#103 2d-3):
    // one multi-row INSERT (gate off) or one publish per row (gate on). The
    // noetl.command ROWS below stay synchronous (command queue, not event log).
    // prev_event_id for the command rows (RFC #115 §4.1) is the **real** event
    // whose application issued the command — the `step.enter` / unblocking
    // completion that is the chain head right now, BEFORE the command.issued
    // batch advances it.  This is exactly the predecessor the watermark stamps
    // on each command.issued event.  Using it (not `parent_event_id`, which
    // under the off-server drive is the suppressed `__orchestrate__` trigger)
    // keeps the command pointer referencing a materialized event.  For a cursor
    // fan-out the head is the claim/branch event, so every body command points
    // back at its fan-out origin (§4.4).  Fallback to `parent_event_id` only if
    // the chain head is somehow unset (no events yet — shouldn't happen after
    // playbook_started).
    //
    // Fused (noetl/ai-meta#561): the orchestration events ride in this same
    // batch, so they have not advanced the head yet — the last of them is the
    // head they WOULD have left, i.e. the same issuing event as unfused.
    let issuing_event = match fused_events.last() {
        Some(last) => last.event_id,
        None => state
            .chain_heads
            .head(execution_id)
            .await
            .unwrap_or(parent_event_id),
    };
    let event_rows: Vec<crate::handlers::event_write::EventRow> = fused_events
        .into_iter()
        .chain(prepared.iter().map(|p| {
            crate::handlers::event_write::EventRow::new(
                p.event_id,
                execution_id,
                catalog_id,
                "command.issued",
                "PENDING",
                now,
            )
            .with_node(p.step_name)
            .with_node_type(p.tool_kind)
            .with_context(p.cmd_context.clone())
            .with_meta(p.cmd_meta.clone())
            .with_parent_event_id(parent_event_id)
        }))
        .collect();
    crate::handlers::event_write::emit_events(state, pool, &event_rows).await?;

    // Multi-row INSERT of all `noetl.command` rows (non-fatal — the event log is
    // the source of truth; mirror the single path's warn-on-failure).
    // `prev_event_id` (RFC #115 Phase 2, noetl/ai-meta#115 §4.1): the event whose
    // application issued this command — i.e. the drive trigger (`parent_event_id`).
    // For a cursor fan-out that trigger is the claim/branch event, so every body
    // command points back at its fan-out origin (§4.4).  `latest_event_id` keeps
    // its existing meaning (most-recent lifecycle event); `prev_event_id` is the
    // immutable issuing link.
    let mut cqb = sqlx::QueryBuilder::new(
        "INSERT INTO noetl.command (command_id, event_id, execution_id, catalog_id, \
         step_name, tool_kind, status, attempt, context, meta, latest_event_id, prev_event_id) ",
    );
    cqb.push_values(prepared.iter(), |mut b, p| {
        b.push_bind(p.num_command_id)
            .push_bind(p.event_id)
            .push_bind(execution_id)
            .push_bind(catalog_id)
            .push_bind(p.step_name)
            .push_bind(p.tool_kind)
            .push_bind("PENDING")
            .push_bind(1_i32)
            .push_bind(&p.cmd_context)
            .push_bind(&p.cmd_meta)
            .push_bind(parent_event_id)
            .push_bind(issuing_event);
    });
    if let Err(e) = cqb.build().execute(pool).await {
        crate::metrics::record_command_row_insert_failed("batch");
        tracing::warn!(
            error = %e,
            execution_id,
            count = prepared.len(),
            "Batch noetl.command insert failed (non-fatal — event log is source of truth)"
        );
    }

    // Publish the command-bus notifications one at a time (in-cluster EHDB writer).
    for p in &prepared {
        publish_command_notification(
            state,
            execution_id,
            p.event_id,
            &p.command_id,
            p.step_name,
            p.tool_kind,
            playbook,
            routing,
        )
        .await?;
    }

    Ok(prepared.len() as i32)
}

/// A command an orchestration application issued (noetl/ai-meta#558).  Collected
/// only inside [`collect_issued_commands`]; the worker-local drive's `apply`
/// returns them so the driving worker can claim a same-pool one directly.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct IssuedCommand {
    pub event_id: i64,
    pub command_id: String,
    pub step: String,
    /// The server-built subject ([`crate::sharding::command_subject`]) that a
    /// handoff's `subject_filter` is matched against. Not sent on the EHDB bus,
    /// which derives its own from `execution_pool` + `execution_id`.
    pub subject: String,
    /// The pool segment of that subject (`shared`, `system`, …).
    pub pool: String,
}

/// What one `apply` collects (noetl/ai-meta#558).
#[derive(Default)]
struct Collected {
    issued: Vec<IssuedCommand>,
    /// (worker id, subject filter) to hand the first matching command to.
    handoff: Option<(String, String)>,
    /// The claimed command handed off (the claim response body).
    handed: Option<serde_json::Value>,
}

tokio::task_local! {
    static ISSUED_COMMANDS: std::cell::RefCell<Collected>;
}

fn record_issued_command(cmd: IssuedCommand) {
    let _ = ISSUED_COMMANDS.try_with(|v| v.borrow_mut().issued.push(cmd));
}

/// The handoff worker id when `subject` matches its filter and nothing was
/// handed yet (consumes the handoff).
fn take_handoff_for(subject: &str) -> Option<String> {
    ISSUED_COMMANDS
        .try_with(|v| {
            let mut c = v.borrow_mut();
            if c.handed.is_some() {
                return None;
            }
            match c.handoff.as_ref() {
                Some((_, filter)) if subject_matches(filter, subject) => {
                    c.handoff.take().map(|(w, _)| w)
                }
                _ => None,
            }
        })
        .ok()
        .flatten()
}

fn record_handoff(cmd: serde_json::Value) {
    let _ = ISSUED_COMMANDS.try_with(|v| v.borrow_mut().handed = Some(cmd));
}

/// NATS-style subject match: `*` one token, `>` the rest (one or more).
pub(crate) fn subject_matches(filter: &str, subject: &str) -> bool {
    let f: Vec<&str> = filter.split('.').collect();
    let s: Vec<&str> = subject.split('.').collect();
    for (i, tok) in f.iter().enumerate() {
        match *tok {
            ">" => return s.len() > i,
            "*" => {
                if i >= s.len() {
                    return false;
                }
            }
            t => {
                if s.get(i) != Some(&t) {
                    return false;
                }
            }
        }
    }
    f.len() == s.len()
}

/// Run `fut` and return, alongside its output, every command whose notification
/// it published (noetl/ai-meta#558).  The collector is task-local, so only
/// publishes made on this task — the `apply` itself, not a re-drive it spawns —
/// are captured.
pub(crate) async fn collect_issued_commands<F, T>(
    handoff: Option<(String, String)>,
    fut: F,
) -> (T, Vec<IssuedCommand>, Option<serde_json::Value>)
where
    F: std::future::Future<Output = T>,
{
    ISSUED_COMMANDS
        .scope(
            std::cell::RefCell::new(Collected {
                handoff,
                ..Default::default()
            }),
            async move {
                let out = fut.await;
                let c = ISSUED_COMMANDS.with(|v| std::mem::take(&mut *v.borrow_mut()));
                (out, c.issued, c.handed)
            },
        )
        .await
}

/// Add `template_strict_types: true` to an orchestrate command's args object
/// when `on` (noetl/server#623). When off the key is left out, so the default
/// payload is unchanged; the plug-in and the worker treat an absent key as
/// off (older hosts too). A non-object `args` is left as it is.
pub(crate) fn insert_template_strict(args: &mut serde_json::Value, on: bool) {
    if !on {
        return;
    }
    if let Some(map) = args.as_object_mut() {
        map.insert(
            "template_strict_types".to_string(),
            serde_json::Value::Bool(true),
        );
    }
}

/// Dispatch the worker-driven orchestrate "meta" command (noetl/ai-meta#108
/// slice 3): issue `system/orchestrate` (entry `run_state`) as a single wasm
/// command under the reserved `__orchestrate__` step, carrying the serialized
/// `OrchestrateStateInput` as its args. The worker runs the drive and reports
/// the `OrchestrationResult`; the server applies it on the command's completion
/// (`apply_worker_orchestration` in `handlers::events`).
///
/// Unlike `persist_engine_commands_batch` this does NOT require the step to
/// exist in the playbook — `__orchestrate__` is infrastructure, not a workflow
/// step, and its `command.*` events are ignored by `WorkflowState::apply_event`
/// (the `ORCHESTRATE_META_STEP` guard) so it never pollutes the drive state.
///
/// Returns the dispatch id, the last part of the command id. The worker echoes
/// the command id, so the result can be told from that of any other drive.
pub(crate) async fn dispatch_orchestrate_command(
    state: &AppState,
    execution_id: i64,
    catalog_id: i64,
    parent_event_id: i64,
    input: serde_json::Value,
    playbook: &crate::playbook::types::Playbook,
    routing: &CommandRouting,
) -> AppResult<i64> {
    const STEP: &str = "__orchestrate__";
    let event_id = state.snowflake.generate()?;
    let command_id = format!("{execution_id}:{STEP}:{event_id}");

    // The worker reads `tool_config.plugin` + `tool_config.args` (its
    // `wasm_config_to_ref`); `args` carries the OrchestrateStateInput.
    let tool_config = serde_json::json!({
        "plugin": { "path": "system/orchestrate", "version": 1, "entry": "run_state" },
        "args": input,
    });
    let cmd_context = serde_json::json!({
        "tool_config": tool_config,
        "args": {},
        "render_context": {},
    });
    let cmd_meta = serde_json::json!({
        "command_id": command_id,
        "step": STEP,
        "tool_kind": "wasm",
        "max_attempts": 1,
        "attempt": 1,
        "execution_id": execution_id.to_string(),
        "catalog_id": catalog_id.to_string(),
        "actionable": true,
    });

    // The meta-command writes NOTHING to noetl.event (noetl/ai-meta#108): it is
    // infrastructure, not a workflow step, and at scale a `command.issued` row
    // per drive would burst noetl.event + Postgres. Its delivery record lives
    // only in noetl.command — the worker's claim/get path falls back to it when
    // noetl.event has no `command.issued` for the event_id. So this row is the
    // sole record the worker fetches: it is FATAL on error (no event-log
    // fallback), unlike the best-effort mirror in `persist_engine_commands_batch`.
    let pool = state.pools.pool_for(execution_id);
    let num_command_id = state.snowflake.generate()?;
    sqlx::query(
        "INSERT INTO noetl.command (command_id, event_id, execution_id, catalog_id, \
         step_name, tool_kind, status, attempt, context, meta, latest_event_id, prev_event_id) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
    )
    .bind(num_command_id)
    .bind(event_id)
    .bind(execution_id)
    .bind(catalog_id)
    .bind(STEP)
    .bind("wasm")
    .bind("PENDING")
    .bind(1_i32)
    .bind(&cmd_context)
    .bind(&cmd_meta)
    .bind(parent_event_id)
    // prev_event_id (RFC #115 §4.1): the drive trigger that issued this
    // meta-command.  The `__orchestrate__` command is suppressed from the event
    // chain (no command.issued row), but its issuing link is recorded uniformly.
    .bind(parent_event_id)
    .execute(pool)
    .await?;

    // Route the drive to the dedicated `system` worker pool (noetl/ai-meta#108)
    // so it doesn't compete with user compute for slots — the notification's
    // `execution_pool` is what the EHDB feed routes on. The execution's own
    // segment comes from its pool override or playbook path; set it to `system`
    // here, preserving the execution's W3C trace so the drive stays on the same
    // trace.
    let system_routing = CommandRouting {
        pool: Some("system".to_string()),
        trace: routing.trace.clone(),
    };
    publish_command_notification(
        state,
        execution_id,
        event_id,
        &command_id,
        STEP,
        "wasm",
        playbook,
        &system_routing,
    )
    .await?;
    crate::metrics::record_orchestrate_drive("dispatched");
    Ok(event_id)
}

/// What [`dispatch_initial_plan`] dispatched.
struct InitialDispatch {
    commands_generated: i32,
    /// The event to drive the orchestrator from when no command was issued, so
    /// no worker completion will trigger it (an empty `start` loop,
    /// noetl/server#668). `None` whenever a command was issued.
    drive_from_event_id: Option<i64>,
}

/// What starting the `start` step takes, validated by
/// [`plan_initial_dispatch`] and written by [`dispatch_initial_plan`].
#[derive(Debug)]
enum InitialPlan {
    /// No loop: one command.
    Single {
        command: crate::engine::commands::Command,
    },
    /// A `sequential` / `parallel` loop over `[]`: no command.
    EmptyLoop { iterator: String },
    /// A `sequential` / `parallel` loop over at least one item.
    Loop(StartLoop),
    /// A `mode: cursor` loop: the frame-0 claim (noetl/server#667).
    Cursor {
        claim: crate::engine::commands::Command,
        limits: CursorFrameLimits,
    },
}

/// A non-empty `sequential` / `parallel` loop on `start`.
///
/// Holds what its commands are built from, never the commands: each one carries
/// a full copy of the context, `loop.in` array included, so keeping all of a
/// parallel loop's commands takes O(items²) memory. Build one, use it, drop it.
#[derive(Debug)]
struct StartLoop {
    iterator: String,
    items: Vec<serde_json::Value>,
    is_parallel: bool,
    context: HashMap<String, serde_json::Value>,
}

impl StartLoop {
    /// How many iterations are dispatched now: every item (parallel) or only
    /// the first (#76).
    fn dispatch_count(&self) -> usize {
        if self.is_parallel {
            self.items.len()
        } else {
            1
        }
    }

    /// Build the command of iteration `index`. The planner validates with this
    /// and the dispatcher sends what it returns, so the two cannot disagree.
    ///
    /// `parent_event_id` is 0; see [`plan_initial_dispatch`].
    fn build_command(
        &self,
        command_builder: &crate::engine::commands::CommandBuilder,
        execution_id: i64,
        catalog_id: i64,
        start_step: &crate::playbook::types::Step,
        index: usize,
    ) -> AppResult<crate::engine::commands::Command> {
        let iter_meta = crate::engine::commands::IteratorMetadata {
            parent_execution_id: execution_id,
            iterator_step: start_step.step.clone(),
            item_var: self.iterator.clone(),
            item: self.items[index].clone(),
            index,
            total: self.items.len(),
        };
        command_builder
            .build_iteration_command(
                0,
                execution_id,
                catalog_id,
                0,
                start_step,
                &self.context,
                iter_meta,
            )
            .map_err(initial_plan_error)
    }
}

/// The frame limits of a cursor loop, resolved at entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CursorFrameLimits {
    max_rows: i64,
    row_concurrency: i64,
    /// Either limit is a template, so the resolved values must be recorded on
    /// the `step.enter` for later passes.
    is_templated: bool,
}

/// A planning failure is the caller's playbook or payload, so it is a 422.
/// `AppError::from` would make a template error a 500.
fn initial_plan_error(e: noetl_orchestrate_core::error::CoreError) -> AppError {
    use noetl_orchestrate_core::error::CoreError;
    match e {
        CoreError::Template(msg) | CoreError::Validation(msg) => AppError::Validation(msg),
    }
}

/// The step an execution begins at.
fn find_start_step(
    playbook: &crate::playbook::types::Playbook,
) -> AppResult<&crate::playbook::types::Step> {
    playbook
        .get_step("start")
        .ok_or_else(|| AppError::Validation("Start step 'start' not found".to_string()))
}

/// Resolve the `start` step's `loop.in` to its items.
///
/// Requires a JSON array.  Unlike orchestrator.rs (which coerces numbers to
/// ranges and strings to splits), the initial-dispatch boundary enforces strict
/// array typing so callers pass an explicit list.  An empty array is valid;
/// `null` is not an empty array.
fn resolve_start_loop_items(
    loop_cfg: &crate::playbook::types::Loop,
    context: &HashMap<String, serde_json::Value>,
) -> AppResult<Vec<serde_json::Value>> {
    // Default template options on purpose (noetl/server#623): `in:` is a
    // string in the grammar, so `in: "[1,2,3]"` must keep parsing as a list
    // when NOETL_TEMPLATE_STRICT_TYPES is on (`render_to_value` always types).
    let renderer = crate::template::TemplateRenderer::new();
    let raw_value = renderer
        .render_to_value(loop_cfg.in_expr.as_deref().unwrap_or(""), context)
        .map_err(initial_plan_error)?;

    let type_name = match raw_value {
        serde_json::Value::Array(items) => return Ok(items),
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "bool",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Object(_) => "object",
    };
    Err(AppError::Validation(format!(
        "start step loop.in must resolve to a JSON array, got: {}",
        type_name
    )))
}

/// The template context for a cursor claim on `start`: the one the
/// orchestrator builds for every later claim, folded from the
/// `playbook_started` event this execution is about to write.
fn cursor_start_context(
    execution_id: i64,
    catalog_id: i64,
    path: &str,
    workload: &serde_json::Value,
) -> AppResult<HashMap<String, serde_json::Value>> {
    let started_context = playbook_started_context(execution_id, catalog_id, path, workload);
    let started = noetl_orchestrate_core::event::Event {
        event_id: 0,
        execution_id,
        catalog_id,
        event_type: "playbook_started".to_string(),
        node_name: None,
        status: "STARTED".to_string(),
        context: Some(started_context),
        result: None,
        meta: None,
        timestamp: chrono::DateTime::UNIX_EPOCH,
        parent_execution_id: None,
        attempt: None,
    };
    let state = crate::engine::WorkflowState::from_events(&[started]);
    match state.map(|s| s.build_context()) {
        Some(serde_json::Value::Object(map)) => Ok(map.into_iter().collect()),
        _ => Err(AppError::Internal(
            "cursor start context is not an object".to_string(),
        )),
    }
}

/// Resolve the frame limits of a cursor loop on `start`.
///
/// Must agree with orchestrate-core's private `cursor_frame_limits`, which
/// resolves them for a cursor loop entered mid-workflow (noetl/server#617):
/// both default to 1 and are floored at 1, and a template renders with the
/// `ctx` / `workload` shims.
fn resolve_cursor_frame_limits(
    renderer: &crate::template::TemplateRenderer,
    loop_cfg: &crate::playbook::types::Loop,
    context: &HashMap<String, serde_json::Value>,
) -> AppResult<CursorFrameLimits> {
    let frame = loop_cfg.spec.as_ref().and_then(|s| s.frame.as_ref());
    let max_rows = frame.and_then(|f| f.max_rows.as_ref());
    let row_concurrency = frame.and_then(|f| f.row_concurrency.as_ref());

    let mut shimmed = context.clone();
    let ctx_value = serde_json::to_value(context).unwrap_or_default();
    shimmed
        .entry("ctx".to_string())
        .or_insert_with(|| ctx_value.clone());
    shimmed
        .entry("workload".to_string())
        .or_insert_with(|| ctx_value);
    let render = |template: &str| renderer.render(template, &shimmed);
    let name_step = |e| match initial_plan_error(e) {
        AppError::Validation(msg) => AppError::Validation(format!("loop step 'start': {msg}")),
        other => other,
    };

    let resolved_max_rows = match max_rows {
        Some(v) => v
            .resolve("loop.spec.frame.max_rows", render)
            .map_err(name_step)?,
        None => 1,
    };
    let resolved_row_concurrency = match row_concurrency {
        Some(v) => v
            .resolve("loop.spec.frame.row_concurrency", render)
            .map_err(name_step)?,
        None => 1,
    };
    Ok(CursorFrameLimits {
        max_rows: resolved_max_rows.max(1),
        row_concurrency: i64::from(resolved_row_concurrency.max(1)),
        is_templated: max_rows.is_some_and(|v| v.literal().is_none())
            || row_concurrency.is_some_and(|v| v.literal().is_none()),
    })
}

/// The `step.enter` of a cursor loop on `start` (noetl/server#667).
///
/// `__cursor_loop` is what makes the state fold treat the claim and body
/// completions as frame progress. Never add `iterations_expected`: it would
/// make the step an iterator, completed by counting commands. The limits are
/// recorded only when templated, as the orchestrator does (noetl/server#617);
/// recording literal ones would change the state digest.
fn build_cursor_start_enter_event(
    enter_event_id: i64,
    execution_id: i64,
    catalog_id: i64,
    playbook_started_event_id: i64,
    limits: CursorFrameLimits,
) -> crate::handlers::event_write::EventRow {
    let mut context = serde_json::json!({ "__cursor_loop": true });
    if limits.is_templated {
        context["__cursor_frame_limits"] = serde_json::json!({
            "max_rows": limits.max_rows,
            "row_concurrency": limits.row_concurrency,
        });
    }
    crate::handlers::event_write::EventRow::new(
        enter_event_id,
        execution_id,
        catalog_id,
        "step.enter",
        "ENTERED",
        chrono::Utc::now(),
    )
    .with_node("start")
    .with_parent_event_id(playbook_started_event_id)
    .with_result(serde_json::json!({"status": "ENTERED", "context": context}))
    .with_meta(serde_json::json!({"emitted_by": "execute_handler"}))
}

/// The `step.enter` + `step.exit` pair for a `start` loop over an empty
/// collection (noetl/server#668), in causal order.
///
/// The exit's `meta` is what `handlers::internal::is_project_drive_trigger`
/// recognises under publish-only ingest; keep the two in step.
fn build_empty_start_loop_events(
    enter_event_id: i64,
    exit_event_id: i64,
    execution_id: i64,
    catalog_id: i64,
    playbook_started_event_id: i64,
    iterator_var: &str,
) -> [crate::handlers::event_write::EventRow; 2] {
    let now = chrono::Utc::now();
    let row = |event_id: i64, event_type: &str, status: &str| {
        crate::handlers::event_write::EventRow::new(
            event_id,
            execution_id,
            catalog_id,
            event_type,
            status,
            now,
        )
        .with_node("start")
        .with_parent_event_id(playbook_started_event_id)
    };
    [
        row(enter_event_id, "step.enter", "ENTERED")
            .with_result(serde_json::json!({
                "status": "ENTERED",
                "context": {
                    "iterations_expected": 0,
                    "iterator_var": iterator_var,
                },
            }))
            .with_meta(serde_json::json!({"emitted_by": "execute_handler"})),
        // `chk_event_result_shape` wants an object with a string `status`, so not
        // a bare `[]`; `apply_event` derives the step's `[]` result by itself.
        row(exit_event_id, "step.exit", "COMPLETED")
            .with_result(serde_json::json!({"status": "COMPLETED"}))
            .with_meta(serde_json::json!({
                "emitted_by": "execute_handler",
                "reason": "empty_loop",
            })),
    ]
}

/// Decide what the `start` step dispatches and check that all of it renders,
/// without writing anything: no database, no events, no publish, no id
/// generation.
///
/// Runs before the execution's first write, so every error here is a clean
/// refusal ([`initial_plan_error`]) rather than an execution stuck RUNNING
/// (noetl/server#667).
///
/// `workload` is the effective workload: the playbook's defaults with the
/// request payload on top. The commands' `parent_event_id` is 0, because
/// `playbook_started` has no id yet; [`dispatch_initial_plan`] passes the real
/// one to the persist helpers, which never read it from the command.
fn plan_initial_dispatch(
    execution_id: i64,
    catalog_id: i64,
    path: &str,
    playbook: &crate::playbook::types::Playbook,
    workload: &serde_json::Value,
    atomic_item_context: bool,
    template_options: noetl_orchestrate_core::template::TemplateOptions,
) -> AppResult<InitialPlan> {
    use crate::playbook::types::LoopMode;

    let start_step = find_start_step(playbook)?;

    // RFC noetl/ai-meta#115 Phase 5: narrow the initial command's worker-bound
    // context to its minimal slice when the atomic-item-context flag is on.
    // noetl/server#623: the start step's tool config is rendered with the
    // template options read once at startup (`NOETL_TEMPLATE_STRICT_TYPES`).
    let command_builder = crate::engine::commands::CommandBuilder::with_options(
        atomic_item_context,
        template_options,
    );

    // `mode: cursor` claims its work and does not read `in:`, so it is settled
    // before `in:` is resolved (noetl/server#667).
    if let Some(loop_cfg) = start_step
        .r#loop
        .as_ref()
        .filter(|l| l.mode() == LoopMode::Cursor)
    {
        // The parser refuses this too. Never fall through to the item loops:
        // they would run the body once per `in:` item, or not at all.
        let cursor = loop_cfg.cursor.as_ref().ok_or_else(|| {
            AppError::Validation(
                "loop step 'start': loop.spec.mode=cursor requires a loop.cursor block \
                 with a claim query"
                    .to_string(),
            )
        })?;
        let context = cursor_start_context(execution_id, catalog_id, path, workload)?;
        let renderer = crate::template::TemplateRenderer::with_options(template_options);
        let limits = resolve_cursor_frame_limits(&renderer, loop_cfg, &context)?;
        let claim = command_builder
            .build_cursor_claim_command(
                execution_id,
                catalog_id,
                start_step,
                cursor,
                &context,
                0,
                limits.max_rows,
            )
            .map_err(initial_plan_error)?;
        return Ok(InitialPlan::Cursor { claim, limits });
    }

    // Each workload key at the top level, and all of them under `workload` for
    // {{ workload.session_token }} syntax.
    let mut context: HashMap<String, serde_json::Value> = match workload {
        serde_json::Value::Object(map) => map.clone().into_iter().collect(),
        _ => HashMap::new(),
    };
    context.insert(
        "workload".to_string(),
        serde_json::to_value(&context).unwrap_or_default(),
    );

    // Iterator fan-out at initial dispatch: mirror the R3b shape from
    // orchestrator.rs.
    //
    // #76: respects LoopMode — parallel dispatches all items at once,
    // sequential (default) dispatches only iteration 0.
    if let Some(loop_cfg) = start_step.r#loop.as_ref() {
        let items = resolve_start_loop_items(loop_cfg, &context)?;

        // noetl/server#668: nothing to dispatch in either mode.
        if items.is_empty() {
            return Ok(InitialPlan::EmptyLoop {
                iterator: loop_cfg.iterator.clone(),
            });
        }

        let is_parallel = loop_cfg.mode() == LoopMode::Parallel;
        let start_loop = StartLoop {
            iterator: loop_cfg.iterator.clone(),
            items,
            is_parallel,
            context,
        };
        // Render every command about to be dispatched, keeping none of them.
        for index in 0..start_loop.dispatch_count() {
            start_loop.build_command(
                &command_builder,
                execution_id,
                catalog_id,
                start_step,
                index,
            )?;
        }
        return Ok(InitialPlan::Loop(start_loop));
    }

    let command = command_builder
        .build_command(0, execution_id, catalog_id, 0, start_step, &context, None)
        .map_err(initial_plan_error)?;
    Ok(InitialPlan::Single { command })
}

/// Write and publish an [`InitialPlan`], under the execution's already-written
/// `playbook_started` event.
async fn dispatch_initial_plan(
    state: &AppState,
    execution_id: i64,
    catalog_id: i64,
    started_event_id: i64,
    playbook: &crate::playbook::types::Playbook,
    routing: &CommandRouting,
    plan: InitialPlan,
) -> AppResult<InitialDispatch> {
    let start_step = find_start_step(playbook)?;

    let commands_generated = match plan {
        InitialPlan::Single { command } => {
            // RFC #115 Phase 5 observability: classify how the start command was
            // sized (the narrowing itself happens inside build_command).  Zero
            // cost when off.
            if state.config.atomic_item_context {
                let binding = noetl_orchestrate_core::input_binding::analyze(start_step);
                crate::metrics::record_atomic_item_context(if binding.bounded {
                    "narrowed"
                } else {
                    "full_fallback"
                });
            }
            let cmd_render_ctx = command.context.clone().unwrap_or_default();
            persist_engine_command(
                state,
                execution_id,
                catalog_id,
                started_event_id,
                start_step,
                &command,
                &cmd_render_ctx,
                playbook,
                routing,
            )
            .await?;
            1
        }
        InitialPlan::EmptyLoop { iterator } => {
            // noetl/server#668: enter and exit the step in ONE `emit_events`
            // call, so the INSERT is atomic and the chain links
            // playbook_started -> step.enter -> step.exit.
            info!(
                execution_id,
                iterator = %iterator,
                "start step loop resolved to an empty collection; short-circuiting"
            );
            let enter_event_id = state.snowflake.generate()?;
            let exit_event_id = state.snowflake.generate()?;
            let rows = build_empty_start_loop_events(
                enter_event_id,
                exit_event_id,
                execution_id,
                catalog_id,
                started_event_id,
                &iterator,
            );
            crate::handlers::event_write::emit_events(
                state,
                state.pools.pool_for(execution_id),
                &rows,
            )
            .await?;
            return Ok(InitialDispatch {
                commands_generated: 0,
                drive_from_event_id: Some(exit_event_id),
            });
        }
        InitialPlan::Loop(start_loop) => {
            let total = start_loop.items.len();
            let iterator = &start_loop.iterator;
            let is_parallel = start_loop.is_parallel;
            info!(
                execution_id,
                total,
                iterator = %iterator,
                mode = if is_parallel { "parallel" } else { "sequential" },
                "Fanning out {} iterations for start step (iterator='{}', mode={})",
                total,
                iterator,
                if is_parallel { "parallel" } else { "sequential" },
            );

            // Emit step.enter with iterations_expected so the state
            // machine knows how many iterations to wait for before
            // marking the step Completed.  Without this, the first
            // command.completed would flip the step to Completed and
            // the remaining iterations would be orphaned.
            let enter_event_id = state.snowflake.generate()?;
            // CQRS write-path chokepoint (#103 2d-3).
            let ev = crate::handlers::event_write::EventRow::new(
                enter_event_id,
                execution_id,
                catalog_id,
                "step.enter",
                "ENTERED",
                chrono::Utc::now(),
            )
            .with_node(&start_step.step)
            .with_result(serde_json::json!({
                "status": "ENTERED",
                "context": {
                    "iterations_expected": total,
                    "iterator_var": iterator,
                },
            }))
            .with_meta(serde_json::json!({"emitted_by": "execute_handler"}))
            .with_parent_event_id(started_event_id);
            crate::handlers::event_write::emit_event(state, state.pools.pool_for(execution_id), ev)
                .await?;

            // One command in memory at a time; see [`StartLoop`].
            let command_builder = crate::engine::commands::CommandBuilder::with_options(
                state.config.atomic_item_context,
                state.config.template_options,
            );
            for index in 0..start_loop.dispatch_count() {
                let command = start_loop.build_command(
                    &command_builder,
                    execution_id,
                    catalog_id,
                    start_step,
                    index,
                )?;
                // The command's own context, which carries the iter vars:
                // without them, pipeline `input:`/`command:` templates
                // referencing `{{ iter.<var> }}` fail with "undefined value".
                let cmd_render_ctx = command.context.clone().unwrap_or_default();
                persist_engine_command(
                    state,
                    execution_id,
                    catalog_id,
                    started_event_id,
                    start_step,
                    &command,
                    &cmd_render_ctx,
                    playbook,
                    routing,
                )
                .await?;
            }
            total as i32
        }
        InitialPlan::Cursor { claim, limits } => {
            // noetl/server#667: one batch, so the claim is never there without
            // the marker that makes its completion mean "frame claimed". Chain:
            // playbook_started -> step.enter -> command.issued.
            info!(
                execution_id,
                max_rows = limits.max_rows,
                row_concurrency = limits.row_concurrency,
                "start step cursor loop entered; claiming frame 0"
            );
            let enter = build_cursor_start_enter_event(
                state.snowflake.generate()?,
                execution_id,
                catalog_id,
                started_event_id,
                limits,
            );
            let commands_generated = persist_engine_commands_batch(
                state,
                execution_id,
                catalog_id,
                started_event_id,
                &[claim],
                playbook,
                routing,
                vec![enter],
            )
            .await?;
            return Ok(InitialDispatch {
                commands_generated,
                drive_from_event_id: None,
            });
        }
    };

    Ok(InitialDispatch {
        commands_generated,
        drive_from_event_id: None,
    })
}

/// Insert a row into `noetl.command` mirroring the `command.issued`
/// event row.  See [`persist_engine_command`] for the rationale —
/// the worker doesn't read from this table today but Python's server
/// populates it and downstream tooling depends on it.
#[allow(clippy::too_many_arguments)]
async fn insert_command_row(
    state: &AppState,
    execution_id: i64,
    event_id: i64,
    catalog_id: i64,
    parent_event_id: i64,
    prev_event_id: i64,
    step_name: &str,
    tool_kind: &str,
    context: &serde_json::Value,
    meta: &serde_json::Value,
) -> AppResult<()> {
    let command_id = state.snowflake.generate()?;
    // No ON CONFLICT clause: `noetl.command` is a partitioned
    // table, so a PRIMARY KEY index on the partition root doesn't
    // exist — only per-partition indexes do.  PG rejects
    // `ON CONFLICT (command_id)` as "no unique or exclusion
    // constraint matching the ON CONFLICT specification".  We use
    // a fresh snowflake `command_id` per call so duplicate inserts
    // can't happen on the happy path anyway; on retry the caller
    // generates a new id.
    sqlx::query(
        r#"
        INSERT INTO noetl.command (
            command_id, event_id, execution_id, catalog_id,
            step_name, tool_kind, status, attempt,
            context, meta, latest_event_id, prev_event_id
        ) VALUES (
            $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12
        )
        "#,
    )
    .bind(command_id)
    .bind(event_id)
    .bind(execution_id)
    .bind(catalog_id)
    .bind(step_name)
    .bind(tool_kind)
    .bind("PENDING")
    .bind(1_i32)
    .bind(context)
    .bind(meta)
    .bind(parent_event_id)
    // prev_event_id (RFC #115 §4.1): the real predecessor (step.enter /
    // unblocking completion) that issued this command — the chain head captured
    // by the caller before the command.issued event advanced it.
    .bind(prev_event_id)
    .execute(state.pools.pool_for(execution_id))
    .await?;
    Ok(())
}

/// Publish a small notification to the EHDB command bus so the
/// worker pool can claim the command.  The payload shape was
/// inherited from the Python `NATSEventPublisher.publish_command()`,
/// so the worker didn't need to distinguish between servers — same
/// wire format.
///
/// The published record carries the pool segment (`execution_pool`)
/// and `execution_id`, from which the EHDB feed derives its own
/// routing subject, `commands.<execution_pool>.shard.<n>`.  The
/// `noetl.commands.…` subject built here is not sent; it labels the
/// publish metric and matches local-drive handoffs.
///
/// Pool segment, in order of precedence (the path-based part began as
/// a mirror of `repos/noetl/noetl/core/runtime/pool_routing.py`):
///
/// - a non-empty `routing.pool`      → that pool
/// - `system/*` playbook paths       → `system`
/// - `subscription/*` playbook paths → `subscription`
/// - everything else                 → `shared`
///
/// A successful local-drive handoff claims the command for the driving
/// worker and returns without publishing, so it needs no EHDB writers.
/// Otherwise, when none are configured, the notification is skipped
/// (with a WARN in `ehdb` mode) and the call still returns `Ok`, but the
/// bus delivers the command to no worker.  What the caller did before the
/// call is not undone: for a playbook step it already attempted to emit the
/// `command.issued` event (in event-bus `shadow` mode an unconfirmed publish
/// still returns `Ok`); `__orchestrate__` has only its `noetl.command` row.
#[allow(clippy::too_many_arguments)]
async fn publish_command_notification(
    state: &AppState,
    execution_id: i64,
    event_id: i64,
    command_id: &str,
    step: &str,
    _tool_kind: &str,
    playbook: &crate::playbook::types::Playbook,
    routing: &CommandRouting,
) -> AppResult<()> {
    // noetl/ai-meta#194 L1 T4 — the command-bus mode. Required, no default; a
    // stale `nats` is refused at startup. `ehdb` and `shadow` both publish to the
    // EHDB writer only and differ in how they treat a failed publish (see the
    // dispatch after the notification is built).
    let mode = state.command_bus_mode;

    // Pool segment selection (noetl/ai-meta#90 Phase 2).  Precedence:
    //   1. an explicit per-execution `execution_pool` override (the
    //      subscription continuous runtime / a header `x-noetl-pool`
    //      directive) — stamps `<override>` as the notification's
    //      `execution_pool`, which the EHDB feed routes on,
    //   2. else the path-derived default: `system/` paths → `system`,
    //      `subscription/` paths → `subscription`, everything else →
    //      `shared` (the same default Python uses).
    // The override isolates a subscription firehose on a dedicated segment
    // without touching the shared command stream.
    let pool_segment = match routing.pool.as_deref() {
        Some(p) if !p.is_empty() => p,
        _ => match playbook.metadata.path.as_deref() {
            Some(p) if p.starts_with("system/") => "system",
            Some(p) if p.starts_with("subscription/") => "subscription",
            _ => "shared",
        },
    };
    // noetl/ai-meta#166 Phase 5: with `shard_subject_route` on and
    // `command_shard_count > 1`, the system pool's subject takes the per-shard
    // shape; otherwise (the default) → legacy pool subject. This
    // string is not sent on the EHDB bus, so the flag does not affect delivery
    // there: it sets the publish metric's `route` label and is what a local-drive
    // handoff filter is matched against (see `sharding::command_subject`).
    let command_shard_count = state.config.command_shard_count.unwrap_or(1);
    let subject = crate::sharding::command_subject(
        pool_segment,
        execution_id,
        state.config.shard_subject_route,
        command_shard_count,
    );
    let publish_route = if subject.contains(".shard.") {
        "sharded"
    } else {
        "legacy"
    };

    let server_url = state
        .config
        .public_server_url
        .clone()
        .unwrap_or_else(|| "http://localhost:8082".to_string());

    let mut notification = serde_json::json!({
        "execution_id": execution_id,
        "event_id": event_id,
        "command_id": command_id,
        "step": step,
        "server_url": server_url,
        // Stamp the resolved pool segment on the dispatch: the EHDB feed derives
        // the routing subject from it, and pool isolation comes from the feed
        // matching that subject against each worker's `commands.<pool>.>`
        // filter. The worker does not re-check this field before claiming. It
        // was originally stamped as NATS-era defence-in-depth, so a worker could
        // decline another pool's commands if its JetStream consumer's
        // filter_subject drifted broad (noetl/ai-meta#108).
        "execution_pool": pool_segment,
    });
    // Carry the W3C trace context on the command notification so the worker
    // can attach it to its dispatch span (RFC §7.4).
    if let Some(trace) = routing.trace.as_ref() {
        if let serde_json::Value::Object(ref mut m) = notification {
            m.insert("trace".to_string(), trace.clone());
        }
    }
    let payload = serde_json::to_vec(&notification)
        .map_err(|e| AppError::Internal(format!("Serialize command notification: {e}")))?;

    // noetl/ai-meta#558: inside an `advance/apply` the worker-local drive wants
    // the commands this application issued, so it can claim a same-pool one
    // directly instead of waiting for the feed. Outside that scope this is a
    // no-op (the task-local is unset).
    record_issued_command(IssuedCommand {
        event_id,
        command_id: command_id.to_string(),
        step: step.to_string(),
        subject: subject.clone(),
        pool: pool_segment.to_string(),
    });

    // noetl/ai-meta#558: hand the first same-pool command straight to the
    // worker that drove this step. Claimed for it here — after the command row
    // and its `command.issued` exist, before any notification — so the feed
    // never offers it to anyone (a feed delivery would beat the driver's own
    // claim by milliseconds and break the chain). A failed claim publishes as
    // usual, so a command is never left neither published nor claimed. If the
    // driver dies after this, the command is claimed by a dead worker: exactly
    // today's crash shape, recovered by the orphan sweep.
    if let Some(worker_id) = take_handoff_for(&subject) {
        let claimed = crate::handlers::events::claim_command(
            axum::extract::State(state.clone()),
            axum::extract::Path(event_id),
            axum::Json(crate::handlers::events::ClaimRequest {
                worker_id: worker_id.clone(),
            }),
        )
        .await;
        match claimed {
            Ok(axum::Json(cmd)) => {
                record_handoff(serde_json::to_value(&cmd).unwrap_or_default());
                crate::metrics::record_orchestrate_drive("local_drive_handoff");
                return Ok(());
            }
            Err(e) => {
                tracing::warn!(execution_id, event_id, %e, "local drive handoff claim failed; publishing to the feed");
                crate::metrics::record_orchestrate_drive("local_drive_handoff_failed");
            }
        }
    }

    // --- EHDB command bus (L1 T4) --------------------------------------------
    // In `ehdb`/`shadow` mode, publish the command to the per-shard EHDB writer
    // (routed by execution_id; the writer assigns the sort key and returns it in
    // the ack). This is the only transport in both modes. An error means delivery
    // is unconfirmed (the writer may have appended the record and only the ack
    // was lost): `ehdb` fails the dispatch, while `shadow` logs and swallows it,
    // so the command may never reach a worker. A publish still retrying after the
    // on-path budget is `Deferred`, not an error, in either mode.
    if mode.publishes_ehdb() {
        match state.ehdb_command_publisher.as_ref() {
            // noetl/ai-meta#319 P3 — bounded on-path wait. The retry budget and the
            // at-least-once guarantee are unchanged; only the waiter moved, so a
            // writer restart no longer becomes a 10s user-visible stall.
            Some(publisher) => match publisher
                .publish_bounded(execution_id, event_id, &payload)
                .await
            {
                Ok(crate::command_bus::PublishOutcome::Deferred) => {
                    crate::metrics::record_command_publish(publish_route, pool_segment);
                    tracing::info!(
                        execution_id,
                        event_id,
                        command_id = %command_id,
                        "Command publish deferred off the request path; retry continues in the \
                         background (noetl/ai-meta#319)"
                    );
                }
                Ok(crate::command_bus::PublishOutcome::Landed(seq)) => {
                    // noetl/ai-meta#455 P2 — the writer acked, so the tier is live.
                    //
                    // ⚠⚠ This arm, not `Deferred`, and not the events publish. `Deferred`
                    // means the on-path budget elapsed and a background task is still
                    // retrying — the writer may be down, so registering on it would claim
                    // liveness from a timeout. And the events publish is skipped for system
                    // executions, which is ALL of prod's regular traffic, so the hook placed
                    // there in v3.130.0 measured `ehdb_registered` = 0 (noetl/ai-meta#326:
                    // gating a hook correctly says nothing about what reaches it).
                    if let Some(addr) = publisher.addr_for_execution(execution_id) {
                        crate::runtime_registry::mirror_ehdb_tier_seen(addr);
                    }
                    // The publish metric used to live only in the NATS arm, so
                    // removing that arm dropped it entirely — a dispatch-rate
                    // signal that would have gone quiet without anything
                    // erroring (noetl/ai-meta#212).
                    crate::metrics::record_command_publish(publish_route, pool_segment);
                    tracing::info!(
                        execution_id,
                        event_id,
                        ehdb_sort_key = seq,
                        command_id = %command_id,
                        "Published command notification to EHDB bus"
                    );
                }
                Err(e) => {
                    if matches!(mode, crate::command_bus::CommandBusMode::Ehdb) {
                        return Err(AppError::Internal(format!("EHDB command publish: {e}")));
                    }
                    crate::metrics::record_ehdb_command_publish_failed("shadow_failed");
                    tracing::warn!(
                        execution_id,
                        event_id,
                        error = %e,
                        "EHDB shadow command publish failed; the authoritative path is unaffected \
                         (this said \"NATS authoritative\" until noetl/ai-meta#212 removed NATS)"
                    );
                }
            },
            None if matches!(mode, crate::command_bus::CommandBusMode::Ehdb) => {
                crate::metrics::record_ehdb_command_publish_failed("no_writers");
                tracing::warn!(
                    execution_id,
                    event_id,
                    "EHDB command bus selected but no writers configured; command not delivered"
                );
            }
            None => {}
        }
    }

    // The NATS command bus is gone (noetl/ai-meta#212) and nothing is published to
    // it. A stale `NOETL_COMMAND_BUS=nats` is refused at startup, so in practice
    // only `shadow` reaches this error: after the EHDB publish above, whatever its
    // outcome, or with nothing published when no writers are configured. (A
    // successful local-drive handoff has already returned.) "NOT delivered" in the
    // message is therefore wrong whenever the EHDB publish succeeded.
    if mode.publishes_nats() {
        tracing::error!(
            execution_id,
            event_id,
            "NOETL_COMMAND_BUS selects NATS, which no longer exists — the command \
             was NOT delivered. Set NOETL_COMMAND_BUS=ehdb."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {

    /// noetl/server#623 review r3 (Claude P3-4): the orchestrate args carry
    /// `template_strict_types` only when the flag is on.
    #[test]
    fn insert_template_strict_only_when_on() {
        use super::insert_template_strict;
        let base = serde_json::json!({"execution_id": 1, "tail_events": []});

        let mut off = base.clone();
        insert_template_strict(&mut off, false);
        assert_eq!(off, base, "off: the payload is unchanged");
        assert!(
            off.get("template_strict_types").is_none(),
            "off: key absent"
        );

        let mut on = base.clone();
        insert_template_strict(&mut on, true);
        assert_eq!(on["template_strict_types"], serde_json::json!(true));
        assert_eq!(
            on.as_object().unwrap().len(),
            base.as_object().unwrap().len() + 1
        );
        assert_eq!(on["execution_id"], serde_json::json!(1), "other keys kept");

        // Not an object: left alone (no panic, nothing inserted).
        let mut not_obj = serde_json::json!([1, 2]);
        insert_template_strict(&mut not_obj, true);
        assert_eq!(not_obj, serde_json::json!([1, 2]));
    }

    #[test]
    fn pool_routes_match_prefix_and_default_off() {
        use super::route_pool_for_path as r;
        assert_eq!(r("", "api_integration/auth0/check_playbook_access"), None);
        let routes = "api_integration/auth0/=auth, bench/x=Bad!, =x";
        assert_eq!(
            r(routes, "api_integration/auth0/check_playbook_access").as_deref(),
            Some("auth")
        );
        assert_eq!(r(routes, "api_integration/other/p"), None);
        assert_eq!(r(routes, "bench/x/y"), None, "invalid pool name ignored");
        assert_eq!(
            r("system/=auth", "system/orchestrate"),
            None,
            "system never rerouted"
        );
        assert_eq!(
            r("a/=one,a/b=two", "a/b/c").as_deref(),
            Some("one"),
            "first wins"
        );
    }
    use super::*;
    use crate::playbook::types::{
        CursorClaim, FrameSpec, Loop, LoopMode, LoopSpec, Metadata, NumberOrTemplate, Playbook,
        Step, ToolDefinition, ToolKind, ToolSpec,
    };

    // -----------------------------------------------------------------------
    // Helper: build a minimal Step for tests (no loop by default).
    // -----------------------------------------------------------------------
    fn make_python_step(name: &str, loop_cfg: Option<Loop>) -> Step {
        Step {
            step: name.to_string(),
            desc: None,
            spec: None,
            when: None,
            args: None,
            vars: None,
            set_vars: None,
            r#loop: loop_cfg,
            tool: ToolDefinition::Single(Box::new(ToolSpec {
                kind: ToolKind::Python,
                auth: None,
                libs: None,
                args: None,
                code: Some("num = input_data.get('num'); return {'number': num}".to_string()),
                url: None,
                method: None,
                query: None,
                command: None,
                connection: None,
                params: None,
                headers: None,
                eval: None,
                output_select: None,
                extra: HashMap::new(),
            })),
            next: None,
        }
    }

    fn playbook_of(steps: Vec<Step>) -> Playbook {
        Playbook {
            api_version: "noetl.io/v2".to_string(),
            kind: "Playbook".to_string(),
            metadata: Metadata {
                name: "t".to_string(),
                path: Some("test/t".to_string()),
                description: None,
                labels: None,
                extra: HashMap::new(),
            },
            workload: None,
            vars: None,
            keychain: None,
            workbook: None,
            workflow: steps,
        }
    }

    const PLAN_EXECUTION_ID: i64 = 12345;
    const PLAN_CATALOG_ID: i64 = 678;

    /// Plan an execution of catalog path `team/t` that begins at `start`.
    fn plan(start: Step, workload: serde_json::Value) -> AppResult<InitialPlan> {
        plan_initial_dispatch(
            PLAN_EXECUTION_ID,
            PLAN_CATALOG_ID,
            "team/t",
            &playbook_of(vec![start]),
            &workload,
            false,
            Default::default(),
        )
    }

    /// The commands a start step without a cursor dispatches, built from the
    /// plan as the dispatcher builds them.
    fn planned_commands(
        start: Step,
        workload: serde_json::Value,
    ) -> AppResult<Vec<crate::engine::commands::Command>> {
        let command_builder = crate::engine::commands::CommandBuilder::new();
        match plan(start.clone(), workload)? {
            InitialPlan::Single { command } => Ok(vec![command]),
            InitialPlan::Loop(start_loop) => (0..start_loop.dispatch_count())
                .map(|index| {
                    start_loop.build_command(
                        &command_builder,
                        PLAN_EXECUTION_ID,
                        PLAN_CATALOG_ID,
                        &start,
                        index,
                    )
                })
                .collect(),
            other => panic!("expected item commands, got {other:?}"),
        }
    }

    fn validation_message<T: std::fmt::Debug>(result: AppResult<T>) -> String {
        match result {
            Err(AppError::Validation(msg)) => msg,
            other => panic!("expected Validation error, got {other:?}"),
        }
    }

    /// Fan-out test: a parallel start loop produces one command per item.
    #[test]
    fn plan_fans_out_when_start_has_a_parallel_loop() {
        let step = make_python_step(
            "start",
            Some(start_loop("{{ items }}", Some(LoopMode::Parallel))),
        );
        let commands = planned_commands(step, serde_json::json!({"items": [1, 2, 3]}))
            .expect("should fan out");
        assert_eq!(commands.len(), 3, "expected 3 commands for 3-element list");

        for (expected_idx, cmd) in commands.iter().enumerate() {
            let iter = cmd.iterator.as_ref().expect("iterator metadata present");
            assert_eq!(
                iter.item_var, "item",
                "item_var must be the declared iterator name"
            );
            assert_eq!(
                iter.index, expected_idx,
                "index must match enumeration order"
            );
            assert_eq!(iter.total, 3, "total must be the collection length");
            assert_eq!(iter.item, serde_json::json!(expected_idx + 1));
        }
    }

    /// The planner keeps no rendered command, but it must still have rendered
    /// each one it lets through: a parallel loop is refused for any bad item. A
    /// sequential one dispatches, and so checks, only the first.
    #[test]
    fn plan_renders_every_iteration_it_dispatches() {
        let plan_with = |mode: LoopMode, items: serde_json::Value| {
            let mut step = make_python_step("start", Some(start_loop("{{ items }}", Some(mode))));
            if let ToolDefinition::Single(spec) = &mut step.tool {
                spec.code = Some("{{ item | int }}".to_string());
            }
            plan(step, serde_json::json!({ "items": items }))
        };
        let last_is_bad = serde_json::json!([1, 2, "x"]);
        let first_is_bad = serde_json::json!(["x", 1]);

        assert!(plan_with(LoopMode::Sequential, last_is_bad.clone()).is_ok());
        for refused in [
            plan_with(LoopMode::Parallel, last_is_bad),
            plan_with(LoopMode::Sequential, first_is_bad),
        ] {
            let msg = validation_message(refused);
            assert!(msg.starts_with("Template render error"), "{msg}");
        }
    }

    /// #76: a sequential loop (the default) dispatches only the first item, and
    /// still reports the full total.
    #[test]
    fn plan_dispatches_only_the_first_item_of_a_sequential_loop() {
        for mode in [None, Some(LoopMode::Sequential)] {
            let step = make_python_step("start", Some(start_loop("{{ items }}", mode)));
            let workload = serde_json::json!({"items": [1, 2, 3]});
            let commands = planned_commands(step, workload).unwrap();
            assert_eq!(commands.len(), 1);
            let iter = commands[0].iterator.as_ref().unwrap();
            assert_eq!((iter.index, iter.total), (0, 3));
        }
    }

    /// Back-compat: start step without loop produces exactly one command, no iterator metadata.
    #[test]
    fn plan_is_a_single_command_when_no_loop() {
        let step = make_python_step("start", None);

        let commands =
            planned_commands(step, serde_json::json!({})).expect("should produce one command");
        assert_eq!(
            commands.len(),
            1,
            "expected exactly 1 command for non-loop start step"
        );
        assert!(
            commands[0].iterator.is_none(),
            "non-loop command must not carry iterator metadata"
        );
    }

    /// Non-array loop.in is refused by the planner, which runs before the
    /// execution's first write, with the documented message.
    #[test]
    fn plan_rejects_non_array_loop_in() {
        for mode in [None, Some(LoopMode::Sequential), Some(LoopMode::Parallel)] {
            let step = make_python_step("start", Some(start_loop("{{ count }}", mode)));
            assert_eq!(
                validation_message(plan(step, serde_json::json!({"count": 42}))),
                "start step loop.in must resolve to a JSON array, got: number"
            );
        }
    }

    /// noetl/server#667: everything else that can be wrong with `start` is
    /// refused there too, as a 422: a template error must not become a 500.
    #[test]
    fn plan_rejects_a_missing_start_and_unrenderable_templates() {
        let no_start = plan(make_python_step("first", None), serde_json::json!({}));
        assert_eq!(validation_message(no_start), "Start step 'start' not found");

        let bad = "{{ ctx.* }}";
        let mut bad_tool = make_python_step("start", None);
        if let ToolDefinition::Single(spec) = &mut bad_tool.tool {
            spec.code = Some(bad.to_string());
        }
        let mut bad_loop_tool = bad_tool.clone();
        bad_loop_tool.r#loop = Some(start_loop("[1]", None));
        let bad_in = make_python_step("start", Some(start_loop(bad, None)));
        let bad_claim = make_python_step("start", Some(cursor_loop(bad, None)));
        for step in [bad_tool, bad_loop_tool, bad_in, bad_claim] {
            let msg = validation_message(plan(step, serde_json::json!({})));
            assert!(msg.starts_with("Template "), "{msg}");
        }
    }

    /// A `mode: cursor` start loop running `claim`.
    fn cursor_loop(claim: &str, frame: Option<FrameSpec>) -> Loop {
        Loop {
            in_expr: None,
            cursor: Some(CursorClaim {
                kind: "postgres".to_string(),
                auth: Some("pg_auth".to_string()),
                claim: claim.to_string(),
            }),
            iterator: "row".to_string(),
            spec: Some(LoopSpec {
                mode: LoopMode::Cursor,
                max_in_flight: None,
                frame,
            }),
        }
    }

    fn number<T>(n: T) -> Option<NumberOrTemplate<T>> {
        Some(NumberOrTemplate::Number(n))
    }

    fn template<T>(s: &str) -> Option<NumberOrTemplate<T>> {
        Some(NumberOrTemplate::Template(s.to_string()))
    }

    fn planned_cursor(
        loop_cfg: Loop,
        workload: serde_json::Value,
    ) -> (crate::engine::commands::Command, CursorFrameLimits) {
        match plan(make_python_step("start", Some(loop_cfg)), workload) {
            Ok(InitialPlan::Cursor { claim, limits }) => (claim, limits),
            other => panic!("expected Cursor, got {other:?}"),
        }
    }

    fn claim_sql(claim: &crate::engine::commands::Command) -> &str {
        claim.tool.config.as_ref().unwrap()["command"]
            .as_str()
            .unwrap()
    }

    #[test]
    fn plan_cursor_start_builds_the_frame_0_claim() {
        let (claim, _) = planned_cursor(cursor_loop("select 1", None), serde_json::json!({}));
        assert_eq!(claim.step_name, "start");
        assert_eq!(claim.execution_id, PLAN_EXECUTION_ID);
        assert_eq!(claim.catalog_id, PLAN_CATALOG_ID);
        assert_eq!(claim.tool.kind, "postgres");
        assert_eq!(
            claim.tool.config,
            Some(serde_json::json!({"command": "select 1", "auth": "pg_auth"}))
        );
        assert_eq!(
            claim.metadata,
            Some(serde_json::json!({
                "cursor": {"phase": "claim", "step": "start", "frame": 0}
            }))
        );
        assert!(claim.iterator.is_none());
    }

    #[test]
    fn plan_cursor_start_resolves_the_frame_limits() {
        let frame = |max_rows, row_concurrency| {
            Some(FrameSpec {
                max_rows,
                row_concurrency,
                ..Default::default()
            })
        };
        // (frame, max_rows, row_concurrency, is_templated)
        for (frame, max_rows, row_concurrency, is_templated) in [
            (None, 1, 1, false),
            (frame(None, None), 1, 1, false),
            (frame(number(7), number(3)), 7, 3, false),
            (frame(number(0), number(0)), 1, 1, false),
            (frame(number(-4), None), 1, 1, false),
            (
                frame(template("{{ workload.batch }}"), template("{{ ctx.conc }}")),
                5,
                2,
                true,
            ),
            // One templated limit is enough to record both.
            (frame(number(7), template("{{ conc }}")), 7, 2, true),
            (frame(template("{{ batch }}"), None), 5, 1, true),
            (frame(template("{{ zero }}"), None), 1, 1, true),
        ] {
            let label = format!("{frame:?}");
            let (claim, limits) = planned_cursor(
                cursor_loop("limit {{ __frame_max_rows }}", frame),
                serde_json::json!({"batch": 5, "conc": "2", "zero": 0}),
            );
            assert_eq!(
                limits,
                CursorFrameLimits {
                    max_rows,
                    row_concurrency,
                    is_templated
                },
                "{label}"
            );
            assert_eq!(claim_sql(&claim), format!("limit {max_rows}"), "{label}");
        }
    }

    #[test]
    fn plan_cursor_start_rejects_a_bad_frame_limit_template() {
        for (template_text, expected) in [
            (
                "{{ workload.batch }}",
                "loop step 'start': 'loop.spec.frame.max_rows' template \
                 '{{ workload.batch }}' did not render to a valid 64-bit integer",
            ),
            ("{{ ctx.* }}", "loop step 'start': Template parse error"),
        ] {
            let frame = FrameSpec {
                max_rows: template(template_text),
                ..Default::default()
            };
            let step = make_python_step("start", Some(cursor_loop("select 1", Some(frame))));
            let msg = validation_message(plan(step, serde_json::json!({"batch": "lots"})));
            assert!(msg.starts_with(expected), "{msg}");
            assert!(!msg.contains("lots"), "the rendered value leaked: {msg}");
        }
    }

    #[test]
    fn plan_cursor_start_renders_execution_metadata_and_workload_into_the_claim() {
        let (claim, _) = planned_cursor(
            cursor_loop(
                "{{ execution_id }}|{{ catalog_id }}|{{ path }}|{{ workload.tenant }}|\
                 {{ tenant }}|{{ ctx.tenant }}",
                None,
            ),
            serde_json::json!({"tenant": "acme"}),
        );
        assert_eq!(claim_sql(&claim), "12345|678|team/t|acme|acme|acme");
        assert_eq!(
            claim.context.as_ref().unwrap()["steps"],
            serde_json::json!({})
        );
    }

    /// The planner's frame-0 claim is the one the orchestrator issues for a
    /// cursor step entered without a claim, from the same `playbook_started`.
    /// Pins the server's copy of the limit rules and context to the core's.
    #[test]
    fn plan_cursor_start_claim_matches_the_orchestrators() {
        let workload = serde_json::json!({"batch": 5, "tenant": "acme"});
        for max_rows in [number(3), number(0), template("{{ batch }}")] {
            let frame = FrameSpec {
                max_rows,
                ..Default::default()
            };
            let start = make_python_step(
                "start",
                Some(cursor_loop(
                    "{{ execution_id }} {{ path }} {{ ctx.tenant }} {{ __frame_max_rows }}",
                    Some(frame),
                )),
            );
            let event = |event_id, event_type: &str| noetl_orchestrate_core::event::Event {
                event_id,
                execution_id: PLAN_EXECUTION_ID,
                catalog_id: PLAN_CATALOG_ID,
                event_type: event_type.to_string(),
                node_name: None,
                status: String::new(),
                context: None,
                result: None,
                meta: None,
                timestamp: chrono::DateTime::UNIX_EPOCH,
                parent_execution_id: None,
                attempt: None,
            };
            let mut started = event(1, "playbook_started");
            started.context = Some(playbook_started_context(
                PLAN_EXECUTION_ID,
                PLAN_CATALOG_ID,
                "team/t",
                &workload,
            ));
            let mut enter = event(2, "step.enter");
            enter.node_name = Some("start".to_string());
            enter.result = Some(serde_json::json!({"context": {"__cursor_loop": true}}));

            let driven = crate::engine::WorkflowOrchestrator::new()
                .evaluate(
                    &[started, enter],
                    &playbook_of(vec![start.clone()]),
                    Some("command.completed"),
                )
                .unwrap();
            assert_eq!(driven.commands.len(), 1);

            let claim = match plan(start, workload.clone()).unwrap() {
                InitialPlan::Cursor { claim, .. } => claim,
                other => panic!("expected Cursor, got {other:?}"),
            };
            assert_eq!(
                serde_json::to_value(&claim).unwrap(),
                serde_json::to_value(&driven.commands[0]).unwrap()
            );
        }
    }

    /// noetl/server#667: a cursor loop claims its work, so an `in:` left on it
    /// neither short-circuits as empty nor fails.
    #[test]
    fn plan_cursor_start_ignores_in() {
        let (expected, _) = planned_cursor(cursor_loop("select 1", None), serde_json::json!({}));
        for in_expr in ["[]", "{{ null }}", "[1, 2]", "{{ ctx.* }}"] {
            let mut loop_cfg = cursor_loop("select 1", None);
            loop_cfg.in_expr = Some(in_expr.to_string());
            let (claim, _) = planned_cursor(loop_cfg, serde_json::json!({}));
            assert_eq!(
                serde_json::to_value(&claim).unwrap(),
                serde_json::to_value(&expected).unwrap(),
                "in: {in_expr}"
            );
        }
    }

    /// Even with a usable `in:`, it must not fall through to the item loops.
    #[test]
    fn plan_cursor_start_without_a_cursor_block_is_rejected() {
        for in_expr in [None, Some("[]"), Some("[1, 2]")] {
            let mut loop_cfg = cursor_loop("select 1", None);
            loop_cfg.cursor = None;
            loop_cfg.in_expr = in_expr.map(str::to_string);
            let step = make_python_step("start", Some(loop_cfg));
            let msg = validation_message(plan(step, serde_json::json!({})));
            assert!(msg.contains("requires a loop.cursor block"), "{msg}");
        }
    }

    #[test]
    fn cursor_start_enter_event_shape() {
        let enter = |is_templated| {
            build_cursor_start_enter_event(
                11,
                1,
                2,
                10,
                CursorFrameLimits {
                    max_rows: 5,
                    row_concurrency: 2,
                    is_templated,
                },
            )
        };
        for (is_templated, context) in [
            (false, serde_json::json!({"__cursor_loop": true})),
            (
                true,
                serde_json::json!({
                    "__cursor_loop": true,
                    "__cursor_frame_limits": {"max_rows": 5, "row_concurrency": 2},
                }),
            ),
        ] {
            let row = enter(is_templated);
            assert_eq!((row.event_id, row.execution_id, row.catalog_id), (11, 1, 2));
            assert_eq!(row.event_type, "step.enter");
            assert_eq!(row.status, "ENTERED");
            assert_eq!(row.node_id.as_deref(), Some("start"));
            assert_eq!(row.node_name.as_deref(), Some("start"));
            assert_eq!(row.node_type, None);
            assert_eq!(row.context, None);
            assert_eq!(row.parent_event_id, Some(10));
            // Left for `emit_events` to chain from the execution's head.
            assert_eq!(row.prev_event_id, None);
            // Exact, so `iterations_expected` cannot creep in.
            assert_eq!(
                row.result,
                Some(serde_json::json!({"status": "ENTERED", "context": context}))
            );
            assert_eq!(
                row.meta,
                Some(serde_json::json!({"emitted_by": "execute_handler"}))
            );
        }
    }

    fn start_loop(in_expr: &str, mode: Option<LoopMode>) -> Loop {
        Loop {
            in_expr: Some(in_expr.to_string()),
            cursor: None,
            iterator: "item".to_string(),
            spec: mode.map(|mode| LoopSpec {
                mode,
                max_in_flight: None,
                frame: None,
            }),
        }
    }

    /// noetl/server#668: an empty array is a valid collection in every mode.
    #[test]
    fn empty_start_loop_plans_no_items_in_every_item_mode() {
        for mode in [None, Some(LoopMode::Sequential), Some(LoopMode::Parallel)] {
            let step = make_python_step("start", Some(start_loop("{{ items }}", mode.clone())));
            match plan(step, serde_json::json!({"items": []})).expect("[] is valid") {
                InitialPlan::EmptyLoop { iterator } => assert_eq!(iterator, "item"),
                other => panic!("mode {mode:?}: expected EmptyLoop, got {other:?}"),
            }
        }
    }

    /// noetl/server#668: only `[]` is empty. `null` and friends stay an error.
    #[test]
    fn non_array_start_loop_is_rejected_not_treated_as_empty() {
        for (value, type_name) in [
            (serde_json::json!(null), "null"),
            (serde_json::json!(false), "bool"),
            (serde_json::json!(0), "number"),
            (serde_json::json!("abc"), "string"),
            (serde_json::json!({}), "object"),
        ] {
            let context = HashMap::from([("items".to_string(), value)]);
            match resolve_start_loop_items(&start_loop("{{ items }}", None), &context) {
                Err(AppError::Validation(msg)) => assert_eq!(
                    msg,
                    format!("start step loop.in must resolve to a JSON array, got: {type_name}")
                ),
                other => panic!("{type_name}: expected Validation error, got {other:?}"),
            }
        }
    }

    #[test]
    fn empty_start_loop_events_enter_then_exit() {
        let [enter, exit] = build_empty_start_loop_events(11, 12, 1, 2, 10, "item");

        for row in [&enter, &exit] {
            assert_eq!(row.execution_id, 1);
            assert_eq!(row.catalog_id, 2);
            assert_eq!(row.node_id.as_deref(), Some("start"));
            assert_eq!(row.node_name.as_deref(), Some("start"));
            assert_eq!(row.parent_event_id, Some(10));
            // Left for `emit_events` to chain from the execution's head.
            assert_eq!(row.prev_event_id, None);
        }

        assert_eq!(enter.event_id, 11);
        assert_eq!(enter.event_type, "step.enter");
        assert_eq!(enter.status, "ENTERED");
        assert_eq!(
            enter.result,
            Some(serde_json::json!({
                "status": "ENTERED",
                "context": { "iterations_expected": 0, "iterator_var": "item" },
            }))
        );
        assert_eq!(
            enter.meta,
            Some(serde_json::json!({"emitted_by": "execute_handler"}))
        );

        assert_eq!(exit.event_id, 12);
        assert_eq!(exit.event_type, "step.exit");
        assert_eq!(exit.status, "COMPLETED");
        // `chk_event_result_shape`: an object with a string `status`, not `[]`.
        assert_eq!(
            exit.result,
            Some(serde_json::json!({"status": "COMPLETED"}))
        );
        assert_eq!(
            exit.meta,
            Some(serde_json::json!({
                "emitted_by": "execute_handler",
                "reason": "empty_loop",
            }))
        );
    }

    /// The emitter and the publish-only trigger agree on the marker: the exit
    /// row, through the stream shape, is a drive trigger and the enter is not.
    #[test]
    fn empty_start_loop_exit_is_a_project_drive_trigger() {
        let [enter, exit] = build_empty_start_loop_events(11, 12, 1, 2, 10, "item");
        let triggers = |row: &crate::handlers::event_write::EventRow| {
            let envelope = serde_json::from_value(row.to_stream_json()).expect("envelope");
            crate::handlers::internal::is_project_drive_trigger(&envelope)
        };
        assert!(!triggers(&enter));
        assert!(triggers(&exit));
    }

    #[test]
    fn test_execute_request_validation() {
        let request = ExecuteRequest {
            version: None,
            digest: None,
            path: None,
            catalog_id: None,
            payload: HashMap::new(),
            parent_execution_id: None,
            execution_pool: None,
            trace: None,
            dedup: None,
            remote: None,
            pin_override: None,
            await_park: None,
        };
        assert!(request.validate().is_err());

        let request = ExecuteRequest {
            version: None,
            digest: None,
            path: Some("test/playbook".to_string()),
            catalog_id: None,
            payload: HashMap::new(),
            parent_execution_id: None,
            execution_pool: None,
            trace: None,
            dedup: None,
            remote: None,
            pin_override: None,
            await_park: None,
        };
        assert!(request.validate().is_ok());

        let request = ExecuteRequest {
            version: None,
            digest: None,
            path: None,
            catalog_id: Some(12345),
            payload: HashMap::new(),
            parent_execution_id: None,
            execution_pool: None,
            trace: None,
            dedup: None,
            remote: None,
            pin_override: None,
            await_park: None,
        };
        assert!(request.validate().is_ok());
    }

    #[test]
    fn test_execute_response_serialization() {
        let response = ExecuteResponse {
            execution_id: "12345".to_string(),
            status: "started".to_string(),
            commands_generated: 1,
            remote: None,
            parked: None,
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("12345"));
        assert!(json.contains("started"));
    }

    // -----------------------------------------------------------------------
    // Phase 7 — dedup spec + batch request/response shapes
    // -----------------------------------------------------------------------

    /// `dedup.window_secs` defaults to the module default when omitted, and an
    /// explicit value is honored.
    #[test]
    fn test_dedup_spec_window_default() {
        let d: DedupSpec = serde_json::from_str(r#"{"key":"abc"}"#).unwrap();
        assert_eq!(d.key, "abc");
        assert_eq!(
            d.window_secs,
            crate::db::queries::subscription_dedup::DEFAULT_WINDOW_SECS
        );

        let d: DedupSpec = serde_json::from_str(r#"{"key":"abc","window_secs":42}"#).unwrap();
        assert_eq!(d.window_secs, 42);
    }

    /// An execute request carries an optional `dedup` block; absent → None
    /// (dedup off, the default), present → parsed.
    #[test]
    fn test_execute_request_dedup_optional() {
        let r: ExecuteRequest = serde_json::from_str(r#"{"path":"p"}"#).unwrap();
        assert!(r.dedup.is_none());

        let r: ExecuteRequest = serde_json::from_str(
            r#"{"path":"p","parent_execution_id":7,"dedup":{"key":"k1","window_secs":60}}"#,
        )
        .unwrap();
        let d = r.dedup.expect("dedup present");
        assert_eq!(d.key, "k1");
        assert_eq!(d.window_secs, 60);
    }

    /// A batch request is N independent execute requests, each preserving its
    /// own per-message path / pool / trace / dedup.
    #[test]
    fn test_batch_request_preserves_per_item_routing() {
        let body = r#"{
            "executions": [
                {"path":"domain/a","execution_pool":"iot","payload":{"x":1}},
                {"path":"domain/b","parent_execution_id":99,"dedup":{"key":"k"}},
                {"catalog_id":5,"trace":{"traceparent":"00-abc-def-01"}}
            ]
        }"#;
        let req: BatchExecuteRequest = serde_json::from_str(body).unwrap();
        assert_eq!(req.executions.len(), 3);
        assert_eq!(req.executions[0].path.as_deref(), Some("domain/a"));
        assert_eq!(req.executions[0].execution_pool.as_deref(), Some("iot"));
        assert_eq!(req.executions[1].parent_execution_id, Some(99));
        assert_eq!(req.executions[1].dedup.as_ref().unwrap().key, "k");
        assert_eq!(req.executions[2].catalog_id, Some(5));
        assert!(req.executions[2].trace.is_some());
    }

    /// The batch response serializes a summary + per-item results; an error
    /// item carries its message, a started item carries its execution_id.
    #[test]
    fn test_batch_response_serialization() {
        let resp = BatchExecuteResponse {
            count: 2,
            started: 1,
            duplicates: 0,
            failed: 1,
            results: vec![
                BatchItemResult {
                    index: 0,
                    status: "started".to_string(),
                    execution_id: Some("777".to_string()),
                    commands_generated: 1,
                    error: None,
                },
                BatchItemResult {
                    index: 1,
                    status: "error".to_string(),
                    execution_id: None,
                    commands_generated: 0,
                    error: Some("Playbook not found: nope".to_string()),
                },
            ],
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains("\"count\":2"));
        assert!(json.contains("\"started\":1"));
        assert!(json.contains("\"failed\":1"));
        assert!(json.contains("777"));
        assert!(json.contains("Playbook not found"));
        // A started item omits `error`; an error item omits `execution_id`.
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(v["results"][0].get("error").is_none());
        assert!(v["results"][1].get("execution_id").is_none());
    }

    #[test]
    fn test_execute_outcome_into_response() {
        let outcome = ExecuteOutcome {
            execution_id: 42,
            status: "duplicate",
            commands_generated: 0,
            remote: None,
        };
        let resp = outcome.into_response();
        assert_eq!(resp.execution_id, "42");
        assert_eq!(resp.status, "duplicate");
        assert_eq!(resp.commands_generated, 0);
    }
}
