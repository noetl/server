//! HTTP handlers for the `/api/internal/*` route family.
//!
//! Mirror of the Python implementation in
//! `repos/noetl/noetl/server/api/internal/` (noetl/noetl v4.10.0).
//! Tracks noetl/server#11 → noetl/ai-meta#49 Phase C.
//!
//! All routes are gated by `RequireInternalApiToken` — a bearer-token
//! extractor that pulls the expected token from the
//! `NOETL_INTERNAL_API_TOKEN` env var and constant-time-compares it to
//! the request's `Authorization: Bearer <token>` header.  System
//! worker pool playbooks carry the token via their K8s ServiceAccount
//! Secret; user playbooks don't have it and get 403.

use std::env;

use axum::{
    extract::{FromRequestParts, State},
    http::{request::Parts, StatusCode},
    Json,
};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use tracing::{debug, info, warn};

use crate::db::DbPool;
use crate::error::AppResult;
use crate::services::internal as svc;
use crate::state::AppState;

const TOKEN_ENV: &str = "NOETL_INTERNAL_API_TOKEN";

// ===========================================================================
// Auth extractor
// ===========================================================================

/// Axum extractor that validates the bearer token before the handler
/// runs.  Returns `(StatusCode, String)` errors that axum maps to
/// HTTP responses; the handler never sees an unauthenticated request.
///
/// Failure modes (mirror the Python side):
///
/// - 503 `Service Unavailable` if `NOETL_INTERNAL_API_TOKEN` is unset
///   or empty in the server env.  Intentional — no permissive default
///   for a privileged surface.
/// - 403 `Forbidden` if the `Authorization` header is missing, malformed
///   (no `Bearer` scheme), or the token doesn't match.
#[derive(Debug)]
pub struct RequireInternalApiToken;

impl<S> FromRequestParts<S> for RequireInternalApiToken
where
    S: Send + Sync,
{
    type Rejection = (StatusCode, String);

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        // 1. Server config — token env var must be set.
        let expected = match env::var(TOKEN_ENV) {
            Ok(value) if !value.trim().is_empty() => value,
            _ => {
                warn!(
                    "Internal API called but {} is not set; rejecting with 503.",
                    TOKEN_ENV
                );
                return Err((
                    StatusCode::SERVICE_UNAVAILABLE,
                    format!(
                        "Internal API not configured: {} env var unset on the server. \
                         Set it to the system worker pool's ServiceAccount token before \
                         calling /api/internal/* endpoints.",
                        TOKEN_ENV
                    ),
                ));
            }
        };

        // 2. Authorization header — must exist.
        let header = match parts.headers.get("authorization") {
            Some(v) => v,
            None => {
                return Err((
                    StatusCode::FORBIDDEN,
                    "Internal API requires Authorization header with Bearer token.".to_string(),
                ));
            }
        };
        let header_value = header.to_str().map_err(|_| {
            (
                StatusCode::FORBIDDEN,
                "Internal API Authorization header is not valid ASCII.".to_string(),
            )
        })?;

        // 3. Bearer scheme + non-empty token.
        let mut parts_iter = header_value.splitn(2, ' ');
        let scheme = parts_iter.next().unwrap_or("");
        let token = parts_iter.next().unwrap_or("").trim();
        if !scheme.eq_ignore_ascii_case("bearer") || token.is_empty() {
            return Err((
                StatusCode::FORBIDDEN,
                "Internal API requires 'Bearer <token>' Authorization scheme.".to_string(),
            ));
        }

        // 4. Constant-time comparison — never use == on secrets.
        let provided = token.as_bytes();
        let expected_bytes = expected.as_bytes();
        if provided.len() != expected_bytes.len() || !bool::from(provided.ct_eq(expected_bytes)) {
            return Err((
                StatusCode::FORBIDDEN,
                "Invalid service-account token for /api/internal/*.".to_string(),
            ));
        }

        Ok(RequireInternalApiToken)
    }
}

// ===========================================================================
// Request/response shapes — byte-identical to the Python side
// ===========================================================================

#[derive(Debug, Deserialize, Default)]
pub struct OutboxClaimRequest {
    #[serde(default = "default_claim_limit")]
    pub limit: i64,
}

fn default_claim_limit() -> i64 {
    100
}

#[derive(Debug, Serialize)]
pub struct OutboxClaimResponse {
    pub rows: Vec<svc::OutboxRow>,
    pub claimed: i64,
}

#[derive(Debug, Deserialize)]
pub struct OutboxMarkPublishedRequest {
    pub outbox_ids: Vec<i64>,
}

#[derive(Debug, Serialize)]
pub struct OutboxMarkPublishedResponse {
    pub marked: i64,
}

#[derive(Debug, Deserialize)]
pub struct OutboxMarkFailedRequest {
    pub outbox_id: i64,
    pub error: String,
    #[serde(default = "default_attempts")]
    pub attempts: i32,
    #[serde(default = "default_max_delay_seconds")]
    pub max_delay_seconds: i32,
}

fn default_attempts() -> i32 {
    1
}

fn default_max_delay_seconds() -> i32 {
    300
}

#[derive(Debug, Serialize)]
pub struct OutboxMarkFailedResponse {
    pub marked: bool,
    pub available_at_in: i64,
}

#[derive(Debug, Serialize)]
pub struct OutboxPendingCountResponse {
    pub pending: i64,
}

#[derive(Debug, Deserialize)]
pub struct EventsProjectRequest {
    pub events: Vec<svc::EventEnvelope>,
}

#[derive(Debug, Serialize)]
pub struct EventsProjectResponse {
    pub projected: i64,
    pub duplicates: i64,
}

/// Request for `POST /api/internal/projection/advance` (noetl/ai-meta#103
/// phase 2b).  The `system/projector` playbook extracts the distinct
/// `execution_id`s from a `noetl_events` stream batch and posts them here; the
/// server recomputes + saves each one's `projection_snapshot`.
#[derive(Debug, Deserialize)]
pub struct ProjectionAdvanceRequest {
    pub execution_ids: Vec<i64>,
}

#[derive(Debug, Serialize)]
pub struct ProjectionAdvanceResponse {
    pub advanced: Vec<crate::handlers::events::SnapshotAdvance>,
    pub failed: Vec<ProjectionAdvanceFailure>,
}

#[derive(Debug, Serialize)]
pub struct ProjectionAdvanceFailure {
    pub execution_id: i64,
    pub error: String,
}

#[derive(Debug, Serialize)]
pub struct EventsMaterializeResponse {
    /// Rows actually inserted into `noetl.event` this batch.
    pub materialized: i64,
    /// Rows that collided with an existing `(execution_id, event_id)` (already
    /// materialized — the idempotent re-delivery path).
    pub duplicates: i64,
}

// ===========================================================================
// Route handlers
// ===========================================================================

/// `POST /api/internal/outbox/claim`
///
/// Claim a batch of PENDING/FAILED outbox rows and mark them IN_FLIGHT.
/// Replaces the direct-DB call from today's Python publisher.
#[tracing::instrument(skip(pool, _token), fields(limit = request.limit))]
pub async fn outbox_claim(
    State(pool): State<DbPool>,
    _token: RequireInternalApiToken,
    Json(request): Json<OutboxClaimRequest>,
) -> AppResult<Json<OutboxClaimResponse>> {
    let rows = svc::claim_batch(&pool, request.limit).await?;
    let claimed = rows.len() as i64;
    debug!(claimed, "outbox/claim done");
    Ok(Json(OutboxClaimResponse { rows, claimed }))
}

/// `POST /api/internal/outbox/mark-published`
///
/// Mark a batch of outbox rows PUBLISHED.  Idempotent.
#[tracing::instrument(skip(pool, _token), fields(count = request.outbox_ids.len()))]
pub async fn outbox_mark_published(
    State(pool): State<DbPool>,
    _token: RequireInternalApiToken,
    Json(request): Json<OutboxMarkPublishedRequest>,
) -> AppResult<Json<OutboxMarkPublishedResponse>> {
    if request.outbox_ids.is_empty() {
        return Err(crate::error::AppError::BadRequest(
            "outbox_ids must not be empty".to_string(),
        ));
    }
    let marked = svc::mark_published_batch(&pool, &request.outbox_ids).await?;
    debug!(marked, "outbox/mark-published done");
    Ok(Json(OutboxMarkPublishedResponse { marked }))
}

/// `POST /api/internal/outbox/mark-failed`
///
/// Mark a single outbox row FAILED with exponential backoff.
#[tracing::instrument(
    skip(pool, _token),
    fields(outbox_id = request.outbox_id, attempts = request.attempts)
)]
pub async fn outbox_mark_failed(
    State(pool): State<DbPool>,
    _token: RequireInternalApiToken,
    Json(request): Json<OutboxMarkFailedRequest>,
) -> AppResult<Json<OutboxMarkFailedResponse>> {
    if request.error.is_empty() {
        return Err(crate::error::AppError::BadRequest(
            "error must not be empty".to_string(),
        ));
    }
    let delay = svc::mark_failed_row(
        &pool,
        request.outbox_id,
        &request.error,
        request.attempts,
        request.max_delay_seconds,
    )
    .await?;
    info!(delay_seconds = delay, "outbox/mark-failed applied");
    Ok(Json(OutboxMarkFailedResponse {
        marked: true,
        available_at_in: delay,
    }))
}

/// `GET /api/internal/outbox/pending-count`
///
/// KEDA HTTP scaler trigger source.
#[tracing::instrument(skip(pool, _token))]
pub async fn outbox_pending_count(
    State(pool): State<DbPool>,
    _token: RequireInternalApiToken,
) -> AppResult<Json<OutboxPendingCountResponse>> {
    let pending = svc::pending_count(&pool).await?;
    Ok(Json(OutboxPendingCountResponse { pending }))
}

/// Request for `POST /api/internal/events/dead-letter`.
#[derive(Debug, Deserialize)]
pub struct EventsDeadLetterRequest {
    pub events: Vec<svc::DeadLetterEvent>,
}

/// Response: one outcome per event, in request order.
#[derive(Debug, Serialize)]
pub struct EventsDeadLetterResponse {
    pub outcomes: Vec<svc::DeadLetterOutcome>,
    /// How many are confirmed durable.  The caller may ack ONLY the durable ones.
    pub durable: usize,
}

/// Query for [`events_dead_letter_list`].
#[derive(Debug, Deserialize)]
pub struct DeadLetterListQuery {
    /// Narrow to one run.
    pub execution_id: Option<i64>,
    /// Include rows already marked resolved. Default false.
    #[serde(default)]
    pub include_resolved: bool,
    /// Rows to return. Clamped to 1..=1000.
    pub limit: Option<i64>,
}

/// What a listing returns.
///
/// ⚠ `outstanding` is reported separately from `rows` on purpose: the list can be
/// truncated by `limit`, and the failure this table exists for is a backlog nobody
/// noticed. Reporting only what fits would hide exactly the case that matters.
#[derive(Debug, Serialize)]
pub struct DeadLetterListResponse {
    /// Total unresolved rows in the table, ignoring `limit` and `execution_id`.
    pub outstanding: i64,
    /// How many rows this response carries.
    pub returned: usize,
    /// The limit actually applied, after clamping.
    pub limit: i64,
    pub rows: Vec<crate::db::queries::event_dead_letter::ParkedEvent>,
}

/// **List parked events — metadata only, never payloads.**
///
/// `noetl.event_dead_letter` was write-only until this existed: the only other read
/// against it reads back the rows an insert just wrote, to decide whether the caller
/// may ack. That is durability confirmation, not a consumer. Since parking **acks the
/// poison** — removing it from the durable log — a parked row is the only remaining
/// copy of that event, and having no way to look at it is the gap this closes
/// (noetl/ai-meta#422).
///
/// ⚠⚠ **No payload.** A parked payload can carry resolved credential values, and this
/// path has no response-boundary scrub. Rather than wire one and hope its coverage is
/// right, the query does not read the column —
/// `the_listing_select_never_reads_payload` enforces that. The listing is therefore
/// **enough to triage and not enough to replay**, deliberately; replay needs the
/// payload and is a separate decision with its own scrub design.
///
/// Gated by `RequireInternalApiToken` exactly as its sibling writer is: it enumerates
/// execution ids, which user playbooks have no business reading.
pub async fn events_dead_letter_list(
    State(state): State<AppState>,
    _token: RequireInternalApiToken,
    axum::extract::Query(q): axum::extract::Query<DeadLetterListQuery>,
) -> AppResult<Json<DeadLetterListResponse>> {
    // Clamped rather than rejected: an operator reaching for this during an incident
    // should get a bounded answer, not a 400.
    let limit = q.limit.unwrap_or(100).clamp(1, 1000);
    let outstanding = crate::db::queries::event_dead_letter::outstanding_count(&state.db).await?;
    let rows = crate::db::queries::event_dead_letter::list_parked(
        &state.db,
        q.execution_id,
        q.include_resolved,
        limit,
    )
    .await?;
    debug!(
        outstanding,
        returned = rows.len(),
        limit,
        execution_id = ?q.execution_id,
        "events/dead-letter list"
    );
    Ok(Json(DeadLetterListResponse {
        outstanding,
        returned: rows.len(),
        limit,
        rows,
    }))
}

/// `POST /api/internal/events/dead-letter`
///
/// Park events `noetl.event` will never accept, and report per-event whether the
/// row is **committed and read back**.
///
/// This exists because freeing a poisoned drain means acking the offending stream
/// message, and an ack removes it from the durable log — so this row becomes the
/// only remaining copy.  The caller must not ack an event this endpoint did not
/// confirm `durable: true` for.  A partial result is normal and safe: ack the
/// confirmed ones, leave the rest in flight to redeliver.
///
/// Returns 200 even when nothing was confirmed, because "not durable" is a
/// per-event answer the caller must act on, not a transport failure. A 5xx here
/// would lose which of a batch DID land.
#[tracing::instrument(skip(state, _token), fields(batch_size = request.events.len()))]
pub async fn events_dead_letter(
    State(state): State<AppState>,
    _token: RequireInternalApiToken,
    Json(request): Json<EventsDeadLetterRequest>,
) -> AppResult<Json<EventsDeadLetterResponse>> {
    if request.events.is_empty() {
        return Err(crate::error::AppError::BadRequest(
            "events must not be empty".to_string(),
        ));
    }
    let outcomes = svc::dead_letter_events(&state.db, &request.events).await?;
    let durable = outcomes.iter().filter(|o| o.durable).count();
    if durable == outcomes.len() {
        info!(
            parked = durable,
            "events/dead-letter: all rows committed and read back"
        );
    } else {
        // Loud: the caller is about to NOT ack, so the stream stays blocked and
        // somebody needs to know why.
        tracing::error!(
            requested = outcomes.len(),
            durable,
            "events/dead-letter: some rows could NOT be confirmed durable — the \
             caller must not ack those, so the drain stays blocked until this is fixed"
        );
    }
    Ok(Json(EventsDeadLetterResponse { outcomes, durable }))
}

/// Does this materialized event fire the relocated orchestrator trigger?
///
/// A command completion or failure, plus the two kinds of `step.exit` that no
/// command completion follows: the synthetic one `handlers::execute` writes for
/// an empty `start` loop (noetl/server#668), and the one a drive writes for a
/// drained cursor or an empty list. The drive that ends a loop does not route
/// it; the next one does, and it needs this row in the table. Any other
/// `step.exit` is followed by its worker's `command.completed`.
///
/// And the `call.done` that resumes a command parked on an async callback: its
/// `command.completed` is long gone, so nothing else would drive the execution
/// (noetl/server#669). Not the ordinary mid-flight `call.done`, which would add
/// a drive to every command.
pub(crate) fn is_project_drive_trigger(e: &svc::EventEnvelope) -> bool {
    match e.event_type.as_deref() {
        Some("command.completed") | Some("command.failed") => true,
        Some("call.done") => noetl_orchestrate_core::state::is_callback_resume_payload(
            e.meta.as_ref(),
            e.result.as_ref().and_then(|r| r.get("context")),
        ),
        Some("step.exit") => {
            let meta = |key: &str| {
                e.meta
                    .as_ref()
                    .and_then(|m| m.get(key))
                    .and_then(|v| v.as_str())
            };
            let empty_start = e.node_name.as_deref() == Some("start")
                && e.status.as_deref() == Some("COMPLETED")
                && meta("emitted_by") == Some("execute_handler")
                && meta("reason") == Some("empty_loop");
            empty_start || noetl_orchestrate_core::EngineMeta::is_loop_exit(e.meta.as_ref())
        }
        _ => false,
    }
}

/// The highest triggering `event_id` per execution in a materialized batch.
fn project_drive_triggers(events: &[svc::EventEnvelope]) -> std::collections::HashMap<i64, i64> {
    let mut triggers: std::collections::HashMap<i64, i64> = std::collections::HashMap::new();
    for e in events {
        if let (true, Some(eid)) = (is_project_drive_trigger(e), e.execution_id) {
            triggers
                .entry(eid)
                .and_modify(|m| *m = (*m).max(e.event_id))
                .or_insert(e.event_id);
        }
    }
    triggers
}

/// `POST /api/internal/events/project`
///
/// Batch-INSERT events into `noetl.event`.  Idempotent via
/// `ON CONFLICT (event_id) DO NOTHING`.
///
/// CQRS write-path cutover (noetl/ai-meta#103 phase 2d-3): this is the **sole**
/// `noetl.event` writer when `NOETL_EVENT_INGEST_PUBLISH_ONLY` is on.  Because
/// the synchronous ingest no longer triggers the orchestrator on a
/// `command.completed`/`command.failed` (it only published the row), the trigger
/// **relocates here** — fired AFTER the row is durably materialized, so the drive
/// rebuilds off committed state (read-your-writes).  Only when the gate is on
/// (off → the ingest path triggers inline exactly as before, so we must not
/// double-trigger).
#[tracing::instrument(skip(state, _token), fields(batch_size = request.events.len()))]
pub async fn events_project(
    State(state): State<AppState>,
    _token: RequireInternalApiToken,
    Json(mut request): Json<EventsProjectRequest>,
) -> AppResult<Json<EventsProjectResponse>> {
    if request.events.is_empty() {
        return Err(crate::error::AppError::BadRequest(
            "events must not be empty".to_string(),
        ));
    }

    // Keep the permanent `noetl.event` log lean (noetl/ai-meta#195): strip
    // over-floor inline business step results out of the persisted rows before
    // the INSERT — staging each to the byte source and rewriting it to a
    // resolvable `reference` + `extracted`.  This runs downstream of the
    // `noetl_events` publish fork (the worker's off-server drive already
    // consumed the full-payload envelope off the WAL), so it never touches the
    // drive decision.  Default-off flag.
    if state.config.permanent_log_lean {
        crate::services::permanent_log_lean::slim_events_for_permanent_log(
            &mut request.events,
            &state,
            state.config.permanent_log_inline_max_bytes,
        )
        .await;
    }

    let (projected, duplicates, inserted) = svc::project_events(&state.db, &request.events).await?;
    info!(projected, duplicates, "events/project done");
    // noetl/ai-meta#559: under publish-only this is where a terminal row becomes
    // readable by `/status`; wake its waiters.
    crate::execution_wait::notify_written(
        inserted
            .iter()
            .map(|r| (r.execution_id, r.event_type.as_str())),
    );

    // Mirror what this sink just wrote (noetl/ai-meta#307).
    //
    // This endpoint is a `noetl.event` writer that never reached the event-log
    // tier: `noetl_events_projected_total` stood at 5,088 on production
    // 2026-08-31 with none of those events mirrored. An affected execution
    // reads n=30 in Postgres and n=29 in the tier, which strands a loop step at
    // `command_started` holding 2 of 3 iterations.
    //
    // `inserted` is what Postgres ACCEPTED (the INSERT's RETURNING), not the
    // request batch — mirroring the batch would push rows the system of record
    // rejected into the tier, which is divergence in the harder-to-notice
    // direction.
    //
    // Post-commit and failure-tolerant, matching the other mirror call sites:
    // `mirror_rows` never returns an error, so a tier that is down degrades the
    // tier rather than failing a projection that Postgres already durably
    // accepted. Event-log stays primary; this only feeds the copy.
    // ⚠ DEFAULT OFF. See `sink_mirror_enabled` for why.
    if crate::handlers::ehdb_eventlog_mirror::sink_mirror_enabled() {
        crate::handlers::ehdb_eventlog_mirror::mirror_rows(&state, &inserted).await;
    }
    // The durable-log write counter (noetl/ai-meta#212). This sink is the sole
    // writer of `noetl.event` under NOETL_EVENT_INGEST_PUBLISH_ONLY, and until
    // now it emitted only a log line — so "are rows still landing in the log"
    // had no queryable answer, which is exactly the T3 cutover's gate.
    crate::metrics::record_events_projected(projected as u64, duplicates as u64);

    // Relocated orchestrator trigger (gate-on only).  For each execution whose
    // just-materialized batch carried a triggering event, fire the drive with
    // the highest such `event_id` as the trigger.  trigger_orchestrator is
    // idempotent (the orch-cache reconcile folds any events it didn't see), so
    // a redelivered batch re-triggering is a forward no-op.
    if state.config.event_ingest_publish_only {
        for (execution_id, trigger_event_id) in project_drive_triggers(&request.events) {
            if let Err(e) = crate::handlers::events::trigger_orchestrator(
                &state,
                execution_id,
                trigger_event_id,
            )
            .await
            {
                warn!(execution_id, %e, "publish-only: post-materialize orchestrator trigger failed");
            }
        }
    }

    Ok(Json(EventsProjectResponse {
        projected,
        duplicates,
    }))
}

/// `POST /api/internal/projection/advance`
///
/// CQRS read-model write (noetl/ai-meta#103 phase 2b).  For each (deduped)
/// `execution_id` the `system/projector` playbook extracted from a
/// `noetl_events` stream batch, recompute + save `projection_snapshot` via the
/// orchestrator's bounded-rebuild machinery (no command dispatch).  Idempotent
/// (monotonic snapshot upsert), so a redelivered batch is a forward no-op.  A
/// per-execution failure is reported in `failed` without aborting the batch, so
/// one bad execution can't block the projector's progress on the rest.
pub async fn projection_advance(
    State(state): State<AppState>,
    _token: RequireInternalApiToken,
    Json(request): Json<ProjectionAdvanceRequest>,
) -> AppResult<Json<ProjectionAdvanceResponse>> {
    let mut seen = std::collections::HashSet::new();
    let mut advanced = Vec::new();
    let mut failed = Vec::new();
    for execution_id in request
        .execution_ids
        .into_iter()
        .filter(|e| seen.insert(*e))
    {
        match crate::handlers::events::advance_snapshot(&state, execution_id).await {
            Ok(a) => {
                crate::metrics::record_projection_advanced(a.version);
                advanced.push(a);
            }
            Err(e) => {
                warn!(execution_id, %e, "projection/advance: execution failed");
                failed.push(ProjectionAdvanceFailure {
                    execution_id,
                    error: e.to_string(),
                });
            }
        }
    }
    info!(
        advanced = advanced.len(),
        failed = failed.len(),
        "projection/advance done"
    );
    Ok(Json(ProjectionAdvanceResponse { advanced, failed }))
}

/// `POST /api/internal/events/materialize`
///
/// CQRS write-path cutover (noetl/ai-meta#103 phase 2d).  Materializes
/// `noetl.event` rows from a batch of **native producer events** (the worker's
/// `ExecutorEvent` shape, which deserializes into `EventRequest`).  Each event
/// is normalized via the **same** `normalize_event_to_row` the synchronous
/// `POST /api/events` path applies — deriving `status`, building the `result`
/// envelope, sanitizing `meta`, resolving `catalog_id` — then batch-inserted
/// idempotently (`ON CONFLICT DO NOTHING` on the `(execution_id, event_id)` PK).
/// So the materialized log is byte-identical to the synchronous path.
///
/// Differs from `events_project` (inserts already-row-shaped envelopes, e.g. the
/// tailer's `to_jsonb` rows) by **normalizing native shapes**; differs from the
/// synchronous ingest by **not triggering the orchestrator** — the materializer
/// only writes the durable log (the orchestrator advances off the stream).
/// Is this write failure one that will fail identically on every retry?
///
/// ⚠ Deliberately a SMALL allow-list, and unclassified means TRANSIENT. Getting this
/// wrong in the permanent direction parks an event that would have succeeded — which is
/// worse than a retry loop, because a retry loop is loud and a wrongly-parked event is
/// silent. So the default is to retry and only these are parked:
///
///   23503 foreign_key_violation   — the referenced row does not exist and this
///                                   insert cannot create it
///   23502 not_null_violation      — a required column is absent from the row
///   22P02 invalid_text_representation — the value cannot be parsed into its type
///   22001 string_data_right_truncation — the value does not fit the column
///
/// `23505 unique_violation` is NOT here: the insert already carries
/// `ON CONFLICT DO NOTHING`, so a duplicate is a normal outcome rather than a failure.
/// Test seam: classify by SQLSTATE alone, without needing a live `sqlx::Error`.
///
/// ⚠ It must share the code list with the real classifier, not restate it — a second
/// copy of "which codes are permanent" is how two oracles come to disagree.
pub fn is_permanent_write_failure_for_test(code: &str) -> bool {
    PERMANENT_SQLSTATES.contains(&code)
}

/// The one list both the classifier and its test read.
const PERMANENT_SQLSTATES: &[&str] = &["23503", "23502", "22P02", "22001"];

fn is_permanent_write_failure(e: &sqlx::Error) -> bool {
    match e {
        sqlx::Error::Database(db) => db
            .code()
            .map(|c| PERMANENT_SQLSTATES.contains(&c.as_ref()))
            .unwrap_or(false),
        _ => false,
    }
}

pub async fn events_materialize(
    State(state): State<AppState>,
    _token: RequireInternalApiToken,
    Json(requests): Json<Vec<crate::handlers::events::EventRequest>>,
) -> AppResult<Json<EventsMaterializeResponse>> {
    if requests.is_empty() {
        return Ok(Json(EventsMaterializeResponse {
            materialized: 0,
            duplicates: 0,
        }));
    }
    let total = requests.len() as i64;

    // Normalize each native event into the noetl.event row shape.
    let mut rows = Vec::with_capacity(requests.len());
    for req in &requests {
        rows.push(crate::handlers::events::normalize_event_to_row(&state, req).await?);
    }

    // ⚠⚠⚠ STAMP THE CHAIN LINK. This endpoint wrote 10 columns and
    // `prev_event_id` was not among them, so every row it materialised landed with
    // a NULL prev — i.e. as a CHAIN ROOT (noetl/ai-meta#362, the #327
    // truncating-writer family).
    //
    // One NULL prev per execution is correct: that is the genesis. A second one is
    // the defect, and a writer that stamps NULL unconditionally manufactures one per
    // row. Under link-defined ordering that does not merely look untidy — it makes
    // the partition UNBUILDABLE, because nothing can say which root is real.
    //
    // Grouped per execution because `link_batch` advances one head per execution and
    // the order within a group is the order we insert.
    {
        use std::collections::BTreeMap;
        let mut by_exec: BTreeMap<i64, Vec<usize>> = BTreeMap::new();
        for (i, r) in rows.iter().enumerate() {
            by_exec.entry(r.execution_id).or_default().push(i);
        }
        for (execution_id, idxs) in by_exec {
            let ids: Vec<i64> = idxs.iter().map(|&i| rows[i].event_id).collect();
            let prevs = state.chain_heads.link_batch(execution_id, &ids).await;
            for (&i, prev) in idxs.iter().zip(prevs) {
                rows[i].prev_event_id = prev;
            }
        }
    }

    // Idempotent batch insert.  Single pool (state.db) mirrors `events_project`;
    // sharding would group by `pool_for(execution_id)` — a shared follow-up with
    // that endpoint, out of scope here.
    let mut qb = sqlx::QueryBuilder::new(
        "INSERT INTO noetl.event (event_id, execution_id, catalog_id, event_type, \
         node_id, node_name, status, result, meta, created_at, prev_event_id) ",
    );
    qb.push_values(rows.iter(), |mut b, r| {
        b.push_bind(r.event_id)
            .push_bind(r.execution_id)
            .push_bind(r.catalog_id)
            .push_bind(&r.event_type)
            .push_bind(&r.node_name)
            .push_bind(&r.node_name)
            .push_bind(&r.status)
            .push_bind(&r.result)
            .push_bind(&r.meta)
            .push_bind(r.created_at)
            .push_bind(r.prev_event_id);
    });
    qb.push(" ON CONFLICT DO NOTHING");

    // ⚠⚠⚠ A PERMANENT FAILURE MUST BE PARKED, NOT RETRIED FOREVER
    // (noetl/ai-meta#363).
    //
    // `?` here sends a 500 and the caller retries.  For a TRANSIENT fault that is
    // right.  For a PERMANENT one it is a poison loop: an event whose `catalog_id` has
    // no `noetl.catalog` row can never be inserted, so the FK fails identically on
    // every attempt, forever.  Observed in kind still retrying more than an hour after
    // publication, ~150 log lines deep.
    //
    // ⚠ And in publish-only mode this handler is the SOLE writer, so the producer has
    // already been told `ok` and holds event ids it believes are durable.  A permanent
    // failure here is invisible exactly where it matters most.
    let result = match qb.build().execute(&state.db).await {
        Ok(r) => r,
        Err(e) if is_permanent_write_failure(&e) => {
            // Park the whole batch with the reason, then report success-with-parked
            // rather than an error: returning 500 is what makes the caller retry, and
            // retrying is the defect.
            let parked: Vec<crate::services::internal::DeadLetterEvent> = rows
                .iter()
                .map(|r| crate::services::internal::DeadLetterEvent {
                    execution_id: r.execution_id,
                    event_id: r.event_id,
                    catalog_id: r.catalog_id,
                    event_type: Some(r.event_type.clone()),
                    node_name: Some(r.node_name.clone()),
                    reason: format!("materialize permanent failure: {e}"),
                    payload: r.result.clone(),
                    parked_by: Some("events_materialize".to_string()),
                })
                .collect();
            let n = parked.len() as i64;
            tracing::error!(target: "noetl_server::internal", error = %e, parked = n,
                "materialize hit a PERMANENT write failure; parking the batch in \
                 event_dead_letter instead of retrying it forever (noetl/ai-meta#363)");
            // ⚠ If parking ITSELF fails, that is transient-or-unknown and must
            // surface — swallowing it would lose the batch with no record anywhere.
            crate::services::internal::dead_letter_events(&state.db, &parked).await?;
            crate::metrics::record_materialize_outcome("parked", n as u64);
            return Ok(Json(EventsMaterializeResponse {
                materialized: 0,
                duplicates: 0,
            }));
        }
        // Transient (or unclassified): surface it so the caller retries. An
        // unclassified failure retrying is the safe default — the unsafe default is
        // parking something that would have succeeded.
        Err(e) => {
            crate::metrics::record_materialize_outcome("transient_failure", 1);
            return Err(e.into());
        }
    };
    let materialized = result.rows_affected() as i64;
    // Advance each execution's chain certificate (noetl/ai-meta#366), after the
    // INSERT succeeded. This is the materializer's writer — another site that
    // bypasses `event_write::emit_events`, so it owes the chain an observe for
    // the same reason it owes the tier a mirror.
    for r in rows.iter() {
        crate::services::certified_fold::observe(
            r.execution_id,
            r.event_id,
            &r.event_type,
            Some(r.node_name.as_str()),
            &r.status,
        );
    }
    let duplicates = (total - materialized).max(0);
    crate::metrics::record_events_materialized(materialized as u64);
    info!(materialized, duplicates, "events/materialize done");
    Ok(Json(EventsMaterializeResponse {
        materialized,
        duplicates,
    }))
}

/// `POST /api/internal/cleanup/purge`
///
/// Scheduled-cleanup entry point for the system worker pool
/// (noetl/ai-meta#96).  Reclaims clearly-transient `noetl.*` storage per the
/// retention policy in the request body: DELETE terminal `noetl.command` rows +
/// dead `noetl.runtime` worker registrations, and — opt-in only — DROP whole
/// old `noetl.event` partitions (the event log is range-partitioned by
/// execution_id, so retention drops partitions instead of scanning + deleting
/// rows).  An empty body uses safe defaults (commands 7d, runtime 60m, events
/// skipped).  Per data-access-boundary.md this is the only path the
/// `system/scheduled_cleanup` playbook uses to touch these tables.
#[tracing::instrument(skip(pool, _token))]
pub async fn cleanup_purge(
    State(pool): State<DbPool>,
    _token: RequireInternalApiToken,
    body: Option<Json<svc::CleanupPolicy>>,
) -> AppResult<Json<svc::CleanupResult>> {
    let policy = body.map(|Json(p)| p).unwrap_or_default();
    let result = svc::purge_stale(&pool, &policy).await?;
    crate::metrics::record_cleanup_purged("command", result.commands_purged);
    crate::metrics::record_cleanup_purged("runtime", result.runtime_purged);
    crate::metrics::record_cleanup_purged("event_partition", result.events_purged);
    info!(
        commands_purged = result.commands_purged,
        runtime_purged = result.runtime_purged,
        event_partitions_dropped = result.events_purged,
        dropped = ?result.event_partitions_dropped,
        command_retention_days = policy.command_retention_days,
        runtime_stale_minutes = policy.runtime_stale_minutes,
        event_retention_days = policy.event_retention_days,
        "cleanup/purge done"
    );
    Ok(Json(result))
}

// ===========================================================================
// Tests — auth extractor (the only logic that doesn't need a real DB)
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::extract::FromRequestParts;
    use axum::http::{Request, StatusCode};

    /// Helper to invoke the extractor without a router around it.
    async fn run_extractor(
        env_token: Option<&str>,
        header: Option<&str>,
    ) -> Result<RequireInternalApiToken, (StatusCode, String)> {
        // Save + override the env var (tests run sequentially-isolated via
        // the `serial_test` pattern would be cleaner; here we accept the
        // small risk because each test sets + removes its own value).
        match env_token {
            Some(v) => unsafe { env::set_var(TOKEN_ENV, v) },
            None => unsafe { env::remove_var(TOKEN_ENV) },
        }

        let mut builder = Request::builder().method("GET").uri("/test");
        if let Some(h) = header {
            builder = builder.header("authorization", h);
        }
        let req = builder.body(Body::empty()).unwrap();
        let (mut parts, _body) = req.into_parts();

        let result =
            <RequireInternalApiToken as FromRequestParts<()>>::from_request_parts(&mut parts, &())
                .await;

        unsafe { env::remove_var(TOKEN_ENV) };
        result
    }

    // Tests touch the process-global ``NOETL_INTERNAL_API_TOKEN``
    // env var — they must run sequentially or one test's setenv races
    // another's getenv.  ``#[serial]`` from ``serial_test`` serialises
    // these without forcing the whole suite to single-threaded mode.

    #[tokio::test]
    #[serial_test::serial]
    async fn rejects_when_env_unset() {
        let err = run_extractor(None, Some("Bearer foo")).await.unwrap_err();
        assert_eq!(err.0, StatusCode::SERVICE_UNAVAILABLE);
        assert!(err.1.contains(TOKEN_ENV));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn rejects_when_env_blank() {
        let err = run_extractor(Some("   "), Some("Bearer foo"))
            .await
            .unwrap_err();
        assert_eq!(err.0, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn rejects_when_no_authorization_header() {
        let err = run_extractor(Some("secret-123"), None).await.unwrap_err();
        assert_eq!(err.0, StatusCode::FORBIDDEN);
        assert!(err.1.contains("Bearer"));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn rejects_non_bearer_scheme() {
        let err = run_extractor(Some("secret-123"), Some("Basic secret-123"))
            .await
            .unwrap_err();
        assert_eq!(err.0, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn rejects_wrong_token() {
        let err = run_extractor(Some("secret-123"), Some("Bearer wrong"))
            .await
            .unwrap_err();
        assert_eq!(err.0, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn accepts_valid_token() {
        let result = run_extractor(Some("secret-123"), Some("Bearer secret-123")).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn accepts_valid_token_case_insensitive_scheme() {
        let result = run_extractor(Some("secret-123"), Some("bearer secret-123")).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn rejects_empty_token_after_bearer() {
        let err = run_extractor(Some("secret-123"), Some("Bearer "))
            .await
            .unwrap_err();
        assert_eq!(err.0, StatusCode::FORBIDDEN);
    }

    fn envelope(event_id: i64, event_type: &str) -> svc::EventEnvelope {
        svc::EventEnvelope {
            event_id,
            execution_id: Some(1),
            event_type: Some(event_type.to_string()),
            node_name: Some("start".to_string()),
            status: Some("COMPLETED".to_string()),
            ..Default::default()
        }
    }

    /// The synthetic exit of an empty `start` loop (noetl/server#668).
    fn empty_start_exit(event_id: i64) -> svc::EventEnvelope {
        svc::EventEnvelope {
            meta: Some(serde_json::json!({
                "emitted_by": "execute_handler",
                "reason": "empty_loop",
            })),
            ..envelope(event_id, "step.exit")
        }
    }

    #[test]
    fn project_drive_trigger_accepts_completions_and_the_empty_start_exit() {
        assert!(is_project_drive_trigger(&envelope(1, "command.completed")));
        assert!(is_project_drive_trigger(&envelope(1, "command.failed")));
        assert!(is_project_drive_trigger(&empty_start_exit(1)));
    }

    /// noetl/server#669: under publish-only this is the only trigger a container
    /// callback gets.
    #[test]
    fn project_drive_trigger_accepts_only_the_call_done_of_a_callback() {
        for resumed_by in ["container_callback", "await_park"] {
            let mut e = envelope(7, "call.done");
            e.meta = Some(serde_json::json!({ "resumed_by": resumed_by }));
            assert!(is_project_drive_trigger(&e), "{resumed_by}");
            assert_eq!(
                project_drive_triggers(&[e]),
                std::collections::HashMap::from([(1, 7)])
            );
        }

        // A container callback written before the marker; a failed one counts.
        let mut unmarked = envelope(1, "call.done");
        unmarked.status = Some("FAILED".to_string());
        unmarked.result = Some(serde_json::json!({
            "status": "FAILED",
            "context": { "job_name": "j", "terminal_state": "failed_oom" }
        }));
        assert!(is_project_drive_trigger(&unmarked));

        let mut ordinary = envelope(1, "call.done");
        assert!(!is_project_drive_trigger(&ordinary));
        ordinary.meta = Some(serde_json::json!({ "command_id": "1:s:2" }));
        ordinary.result = Some(serde_json::json!({
            "status": "COMPLETED", "context": { "command_id": "1:s:2", "result": {} }
        }));
        assert!(!is_project_drive_trigger(&ordinary));
    }

    /// The drive that ends a cursor loop or an empty list leaves the routing to
    /// the next one. Under publish-only this row landing is what starts it.
    #[test]
    fn project_drive_trigger_accepts_the_exit_of_a_loop_the_engine_ended() {
        let exit = |op: serde_json::Value| {
            let mut e = envelope(9, "step.exit");
            e.node_name = Some("looped".to_string());
            e.meta = Some(serde_json::json!({
                "emitted_by": "orchestrator", "flow": { "v": 1, "seq": 4, "op": op }
            }));
            e
        };
        let drained = exit(serde_json::json!({ "kind": "exit", "data": 3 }));
        assert!(is_project_drive_trigger(&drained));
        assert_eq!(
            project_drive_triggers(&[envelope(4, "step.enter"), drained.clone()]),
            std::collections::HashMap::from([(1, 9)])
        );

        // Any other decision, or the same meta from somebody else, is not one.
        assert!(!is_project_drive_trigger(&exit(
            serde_json::json!({ "kind": "route" })
        )));
        let mut forged = drained.clone();
        forged.meta.as_mut().unwrap()["emitted_by"] = serde_json::json!("worker");
        assert!(!is_project_drive_trigger(&forged));
        let mut enter = drained;
        enter.event_type = Some("step.enter".to_string());
        assert!(!is_project_drive_trigger(&enter));
    }

    /// Every step exit without the engine's own record of a finished loop.
    #[test]
    fn project_drive_trigger_rejects_every_other_step_exit() {
        for (case, meta) in [
            ("unmarked", serde_json::Value::Null),
            ("worker", serde_json::json!({"command_id": "1:start:2"})),
            (
                "orchestrator",
                serde_json::json!({"emitted_by": "orchestrator", "reason": "empty_loop"}),
            ),
            (
                "no reason",
                serde_json::json!({"emitted_by": "execute_handler"}),
            ),
        ] {
            let mut e = empty_start_exit(1);
            e.meta = Some(meta);
            assert!(!is_project_drive_trigger(&e), "{case} exit");
        }

        let mut no_meta = empty_start_exit(1);
        no_meta.meta = None;
        assert!(!is_project_drive_trigger(&no_meta));

        let mut other_step = empty_start_exit(1);
        other_step.node_name = Some("looped".to_string());
        assert!(!is_project_drive_trigger(&other_step));

        let mut not_completed = empty_start_exit(1);
        not_completed.status = Some("FAILED".to_string());
        assert!(!is_project_drive_trigger(&not_completed));

        // The marker does not promote another event type.
        let mut enter = empty_start_exit(1);
        enter.event_type = Some("step.enter".to_string());
        assert!(!is_project_drive_trigger(&enter));
    }

    #[test]
    fn project_drive_triggers_keep_the_highest_id_per_execution() {
        let mut other_execution = empty_start_exit(20);
        other_execution.execution_id = Some(2);
        let mut no_execution = empty_start_exit(50);
        no_execution.execution_id = None;

        let triggers = project_drive_triggers(&[
            envelope(30, "command.completed"),
            envelope(10, "command.failed"),
            // Higher, but not a trigger.
            envelope(40, "step.exit"),
            other_execution,
            no_execution,
        ]);
        assert_eq!(
            triggers,
            std::collections::HashMap::from([(1, 30), (2, 20)])
        );
    }
}
