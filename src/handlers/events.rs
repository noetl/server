//! Event handling API handlers.
//!
//! Handles worker events and command retrieval endpoints.
//!
//! SECURITY: All event payloads are sanitized before storage to prevent
//! sensitive data (bearer tokens, passwords, API keys) from being persisted.

use axum::{
    extract::{Path, State},
    Json,
};
use serde::{Deserialize, Serialize};
use sqlx::Row;
use tracing::{debug, error, info, warn};

use noetl_orchestrate_core::EngineMeta;

use crate::error::{AppError, AppResult};
use crate::sanitize::sanitize_sensitive_data;
use crate::services::drive_fence;
use crate::state::{AppState, DriveReply, LogPosition};

/// Deserialize a snowflake-id field that may arrive on the wire as
/// either a JSON string (the historical browser-facing shape) or a
/// JSON integer (the shape `noetl-events::ExecutorEvent` emits over
/// `.json(&event)`).  Both decode to `String` so the rest of the
/// handler is unchanged.
///
/// Why the lax decoder: the worker's canonical envelope types
/// `execution_id` / `event_id` as `i64`, the Rust server's request
/// shape kept them as `String` for browser JSON-number precision,
/// and the Python server (Pydantic v2 lax mode) coerced int→str
/// silently for over a year — so the drift only manifested once
/// Rust-on-both-ends went through the same path.  See
/// `noetl/ai-meta#55` for the surfacing in Phase F R5.
fn deserialize_string_or_i64<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::{self, Visitor};
    use std::fmt;

    struct StringOrI64;

    impl<'de> Visitor<'de> for StringOrI64 {
        type Value = String;

        fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            formatter.write_str("a string or signed/unsigned integer representing a snowflake id")
        }

        fn visit_str<E>(self, v: &str) -> std::result::Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(v.to_string())
        }

        fn visit_string<E>(self, v: String) -> std::result::Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(v)
        }

        fn visit_i64<E>(self, v: i64) -> std::result::Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(v.to_string())
        }

        fn visit_u64<E>(self, v: u64) -> std::result::Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(v.to_string())
        }
    }

    deserializer.deserialize_any(StringOrI64)
}

/// `Option<String>` variant of [`deserialize_string_or_i64`] for
/// optional id fields like `EventRequest.event_id`.  Accepts
/// missing / null / string / integer.
fn deserialize_optional_string_or_i64<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::{self, Visitor};
    use std::fmt;

    struct OptStringOrI64;

    impl<'de> Visitor<'de> for OptStringOrI64 {
        type Value = Option<String>;

        fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            formatter.write_str(
                "null, a string, or a signed/unsigned integer representing an optional snowflake id",
            )
        }

        fn visit_none<E>(self) -> std::result::Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(None)
        }

        fn visit_unit<E>(self) -> std::result::Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(None)
        }

        fn visit_some<D2>(self, deserializer: D2) -> std::result::Result<Self::Value, D2::Error>
        where
            D2: serde::Deserializer<'de>,
        {
            deserialize_string_or_i64(deserializer).map(Some)
        }

        fn visit_str<E>(self, v: &str) -> std::result::Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(Some(v.to_string()))
        }

        fn visit_string<E>(self, v: String) -> std::result::Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(Some(v))
        }

        fn visit_i64<E>(self, v: i64) -> std::result::Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(Some(v.to_string()))
        }

        fn visit_u64<E>(self, v: u64) -> std::result::Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(Some(v.to_string()))
        }
    }

    deserializer.deserialize_any(OptStringOrI64)
}

/// Worker event request.
///
/// The shared subset of fields with the canonical
/// [`noetl_events::ExecutorEvent`] envelope (from the
/// `noetl-events` crate published off
/// [noetl/cli](https://github.com/noetl/cli)) — `execution_id`,
/// `step`, `event_type` (with `name` alias), `payload`/`context`,
/// `meta`, `worker_id`, `event_id`, `status`, `created_at` — is
/// wire-format compatible.  The wire-compat test
/// `wire_compat_round_trips_shared_subset_with_executor_event`
/// guards this property.  EE-4 (noetl/ai-meta#49) extracted the
/// shared envelope into the dedicated `noetl-events` crate and
/// added a direct dep on it here so the wire shape has a single
/// source of truth instead of being held in sync by hand-aligned
/// doc comments.
///
/// `EventRequest` keeps several server-only fields beyond the
/// canonical envelope: `result_kind`, `result_uri`, `event_ids`
/// (drive the constraint-compliant `{status, reference}` /
/// `{status, context}` result shape per noetl/server#29);
/// `actionable`, `informative` (control orchestrator dispatch +
/// log-only persistence).  Wire-encodes `execution_id` /
/// `event_id` as `String` for JSON-number precision in browser
/// clients, vs the envelope's `i64` — the `From` / `TryFrom`
/// impls below handle the conversion at the boundary.
///
/// Pre-EE-2 (`name`-field) worker / CLI clients keep working via
/// `#[serde(alias = "name")]`; producers that omit
/// `event_id` / `status` / `created_at` get sensible server-side
/// fallbacks (DB-side `snowflake_id()` for `event_id`, the
/// name-derived `status` returned by `event_status_from_name`,
/// `Utc::now()` for `created_at`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventRequest {
    /// Execution ID.  Wire format is `String` (matches the Python
    /// `EventEmitRequest` and avoids JSON-number precision loss
    /// for large snowflakes in browser clients); parsed to `i64`
    /// before the DB write.
    ///
    /// The `deserialize_with` adapter accepts the worker's canonical
    /// `noetl-events::ExecutorEvent.execution_id: i64` wire shape
    /// as well, so Rust-on-both-ends doesn't fail at the boundary.
    /// See `noetl/ai-meta#55` for the drift this fixes.
    #[serde(deserialize_with = "deserialize_string_or_i64")]
    pub execution_id: String,
    /// Step name.
    pub step: String,
    /// Event type (e.g. `step.enter`, `call.done`, `step.exit`,
    /// `command.completed`).  R-1.2 PR-EE-2: renamed from `name`;
    /// the alias keeps pre-PR-EE clients working.
    #[serde(alias = "name")]
    pub event_type: String,
    /// Event payload/result data.
    ///
    /// R-1.2 PR-EE-2: `context` alias accepted so producers that
    /// send the executor's `ExecutorEvent.context` field
    /// deserialize cleanly into this `payload`.
    #[serde(default, alias = "context")]
    pub payload: serde_json::Value,
    /// Additional metadata.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meta: Option<serde_json::Value>,
    /// Worker ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,
    /// Result kind: "data", "ref", or "refs".
    #[serde(default = "default_result_kind")]
    pub result_kind: String,
    /// Result URI for ref kind.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_uri: Option<String>,
    /// Event IDs for refs kind.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_ids: Option<Vec<i64>>,
    /// If true, server should take action.
    #[serde(default = "default_true")]
    pub actionable: bool,
    /// If true, event is for logging/observability.
    #[serde(default = "default_true")]
    pub informative: bool,
    /// Application-side snowflake ID for this event.  Per
    /// `agents/rules/observability.md` Principle 3, the emitting
    /// process generates this BEFORE the row hits the database so
    /// spans / metrics / cross-component correlation can use it
    /// immediately.  Wire format is `String` to avoid JSON-number
    /// precision loss; parsed to `i64` for the DB write.
    /// `None` falls back to the server-side `noetl.snowflake_id()`
    /// function (the existing default).
    ///
    /// Accepts both the `String` wire shape (browser clients) and
    /// the `i64` wire shape (worker's canonical envelope).  See
    /// `noetl/ai-meta#55`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_optional_string_or_i64"
    )]
    pub event_id: Option<String>,
    /// Lifecycle status (`STARTED` / `RUNNING` / `COMPLETED` /
    /// `FAILED`).  `None` falls back to name-based derivation in
    /// `event_status_from_name`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Wall-clock when the event was produced.  `None` falls back
    /// to `chrono::Utc::now()`.  Stamping at emit time preserves
    /// per-component ordering across server-clock skew (matters
    /// when multiple workers emit in tight bursts).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
}

fn default_result_kind() -> String {
    "data".to_string()
}

fn default_true() -> bool {
    true
}

/// Project the canonical `noetl_events::ExecutorEvent` envelope (the
/// shape every NoETL Rust producer emits through `EventSink`) into
/// the server's wire request shape.
///
/// Server-only fields (`result_kind`, `result_uri`, `event_ids`,
/// `actionable`, `informative`) get the same defaults the handler
/// applies when a producer omits them.  `execution_id` + `event_id`
/// flip to `String` because that's the wire format the server has
/// always exposed to browser clients (JSON-number precision).
impl From<noetl_events::ExecutorEvent> for EventRequest {
    fn from(ev: noetl_events::ExecutorEvent) -> Self {
        Self {
            execution_id: ev.execution_id.to_string(),
            step: ev.step,
            event_type: ev.event_type,
            payload: ev.context,
            meta: ev.meta,
            worker_id: ev.worker_id,
            result_kind: default_result_kind(),
            result_uri: None,
            event_ids: None,
            actionable: true,
            informative: true,
            event_id: ev.event_id.map(|id| id.to_string()),
            status: Some(ev.status),
            created_at: Some(ev.created_at),
        }
    }
}

/// Inverse of [`From<noetl_events::ExecutorEvent>`].  `TryFrom`
/// rather than `From` because the wire-shape `String` execution_id
/// and `String` event_id can fail to parse — the server returns 400
/// in that case in the actual handler.  Server-only fields
/// (`result_kind`, `result_uri`, `event_ids`, `actionable`,
/// `informative`) drop on the floor here — the canonical envelope
/// doesn't model them.  When `status` / `created_at` are absent on
/// the request, the conversion fills them with the same fallbacks
/// the handler uses (`event_status_from_name`, `Utc::now()`).
impl TryFrom<&EventRequest> for noetl_events::ExecutorEvent {
    type Error = anyhow::Error;

    fn try_from(req: &EventRequest) -> std::result::Result<Self, Self::Error> {
        let execution_id: i64 = req.execution_id.parse().map_err(|e| {
            anyhow::anyhow!(
                "execution_id {:?} not parseable as i64: {e}",
                req.execution_id
            )
        })?;
        let event_id = req
            .event_id
            .as_deref()
            .map(|s| s.parse::<i64>())
            .transpose()
            .map_err(|e| {
                anyhow::anyhow!("event_id {:?} not parseable as i64: {e}", req.event_id)
            })?;
        let status = req
            .status
            .clone()
            .unwrap_or_else(|| event_status_from_name(&req.event_type).to_string());
        let created_at = req.created_at.unwrap_or_else(chrono::Utc::now);
        Ok(Self {
            execution_id,
            event_type: req.event_type.clone(),
            step: req.step.clone(),
            status,
            created_at,
            context: req.payload.clone(),
            event_id,
            worker_id: req.worker_id.clone(),
            meta: req.meta.clone(),
        })
    }
}

/// Response for event handling.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventResponse {
    /// Status of the operation.
    pub status: String,
    /// Event ID that was created.
    pub event_id: i64,
    /// Number of commands generated.
    pub commands_generated: i32,
}

/// Request to claim a command atomically.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaimRequest {
    /// Worker ID requesting the claim.
    pub worker_id: String,
}

/// Response for successful claim.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaimResponse {
    /// Status of the claim operation.
    pub status: String,
    /// Command event ID.
    pub event_id: i64,
    /// Execution ID.
    pub execution_id: i64,
    /// Node/step ID.
    pub node_id: String,
    /// Node/step name.
    pub node_name: String,
    /// Action/tool kind.
    pub action: String,
    /// Command context.
    pub context: serde_json::Value,
    /// Command metadata.
    pub meta: serde_json::Value,
}

/// A single batched worker event.
///
/// R-1.2 PR-EE-2: same `name` → `event_type` rename + serde alias
/// as `EventRequest`; same `context` alias for `payload`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchEventItem {
    /// Step name.
    pub step: String,
    /// Event type.
    #[serde(alias = "name")]
    pub event_type: String,
    /// Event payload/result data.
    #[serde(default, alias = "context")]
    pub payload: serde_json::Value,
    /// If true, server should take action.
    #[serde(default)]
    pub actionable: bool,
    /// If true, event is for logging/observability.
    #[serde(default = "default_true")]
    pub informative: bool,
}

/// Request for batched event ingestion.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchEventRequest {
    /// Execution ID.  Accepts both string (browser clients) and
    /// integer (worker's `noetl-events::ExecutorEvent`) wire
    /// shapes.  See `noetl/ai-meta#55`.
    #[serde(deserialize_with = "deserialize_string_or_i64")]
    pub execution_id: String,
    /// Worker ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,
    /// Events to persist.
    pub events: Vec<BatchEventItem>,
}

/// Response for batched event ingestion.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchEventResponse {
    /// Status of the operation.
    pub status: String,
    /// Inserted event IDs.
    pub event_ids: Vec<i64>,
    /// Number of generated commands.
    pub commands_generated: i32,
}

/// Command details response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandResponse {
    /// Execution ID.
    pub execution_id: i64,
    /// Node/step ID.
    pub node_id: String,
    /// Node/step name.
    pub node_name: String,
    /// Action/tool kind.
    pub action: String,
    /// Command context (tool config, args, etc.).
    pub context: serde_json::Value,
    /// Command metadata.
    pub meta: serde_json::Value,
}

/// Handle worker event.
///
/// POST /api/events
///
/// Worker reports completion with result (inline or ref).
/// Engine evaluates case/when/then and generates next commands.
///
/// Instrumented per
/// [`agents/rules/observability.md`](https://github.com/noetl/ai-meta/blob/main/agents/rules/observability.md)
/// Principle 1: a counter (`noetl_events_ingested_total{event_type,status}`)
/// and histogram (`noetl_event_ingest_duration_seconds{event_type}`) are
/// recorded on every dispatch.  See [`handle_event_inner`] for the body
/// of the handler.
pub async fn handle_event(
    state: State<AppState>,
    headers: axum::http::HeaderMap,
    request: Json<EventRequest>,
) -> Result<Json<EventResponse>, AppError> {
    // Execution-affinity (RFC noetl/ai-meta#116): single-owner write ordering.
    // When affinity is active and this replica does not own the execution, the
    // trigger (and the drive it would fire) is forwarded to the owner so the
    // off-server chain head's read→advance stays atomic per execution and never
    // forks across replicas.  Inert / owned executions fall through to local
    // processing.
    // noetl/ai-meta#332: a failed forward is a 503, NOT a local write. Under
    // embedded per-shard state the owning shard holds the only copy of this
    // execution's log, so handling it here would fork that log silently.
    match state.0.affinity.route_event(&headers, &request.0).await {
        crate::affinity::AffinityRoute::Forwarded(resp) => return Ok(Json(resp)),
        crate::affinity::AffinityRoute::OwnerUnavailable(detail) => {
            crate::metrics::record_event_ingest(&request.0.event_type, "owner_unavailable", 0.0);
            return Err(AppError::OwnerUnavailable(detail));
        }
        crate::affinity::AffinityRoute::ProcessLocally => {}
    }

    let event_type_for_metrics = request.0.event_type.clone();
    let started_at = std::time::Instant::now();

    // noetl/ai-meta#558: the completing worker announces it will drive this
    // execution's next step itself. Registered BEFORE ingest so the trigger the
    // ingest (or, under publish-only, the materializer) fires for this event is
    // suppressed. The marker rides a header, not the event body, so the event
    // log is identical with the flag on and off.
    claim_local_drive_if_marked(&state.0, &headers, &request.0);

    let result = handle_event_inner(state, request).await;

    let status_label = if result.is_ok() { "ok" } else { "error" };
    let duration_seconds = started_at.elapsed().as_secs_f64();
    crate::metrics::record_event_ingest(&event_type_for_metrics, status_label, duration_seconds);

    result
}

/// noetl/ai-meta#558 local-drive claim for a `command.completed` that carries
/// [`LOCAL_DRIVE_HEADER`]. Shared by `/api/events` and `/api/events/seq`.
fn claim_local_drive_if_marked(
    state: &AppState,
    headers: &axum::http::HeaderMap,
    request: &EventRequest,
) {
    if state.config.server_advance_api
        && request.event_type == "command.completed"
        && request.step != noetl_orchestrate_core::state::WorkflowState::ORCHESTRATE_META_STEP
        && !state.affinity.active()
        && headers
            .get(LOCAL_DRIVE_HEADER)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    {
        if let (Ok(execution_id), Some(Ok(event_id))) = (
            request.execution_id.parse::<i64>(),
            request.event_id.as_deref().map(str::parse::<i64>),
        ) {
            state.local_drive.claim(
                event_id,
                execution_id,
                std::time::Duration::from_millis(state.config.local_drive_claim_ttl_ms),
            );
            crate::metrics::record_orchestrate_drive("local_drive_claimed");
        }
    }
}

/// Inner body of [`handle_event`] — same logic, no instrumentation.
///
/// Split out so the wrapper can record metrics on both Ok and Err
/// paths without coupling the body to the recording call.
/// The normalized `noetl.event` row fields derived from an
/// [`EventRequest`] (which a native `ExecutorEvent` deserializes into).
///
/// This is the shared normalization that the synchronous ingest path
/// (`handle_event_inner`) and the CQRS write-path materializer
/// (`/api/internal/events/materialize`, noetl/ai-meta#103 phase 2d) both
/// apply — so the row materialized from a producer's *native* event is
/// byte-identical to the one the synchronous path writes.  Without a
/// single normalization point the two paths would drift (different
/// `status` derivation, `result` envelope, `meta` shape, `catalog_id`).
pub(crate) struct NormalizedEventRow {
    pub event_id: i64,
    pub execution_id: i64,
    pub catalog_id: Option<i64>,
    pub event_type: String,
    /// `noetl.event.node_id` + `node_name` both take the step name.
    pub node_name: String,
    pub status: String,
    pub result: serde_json::Value,
    pub meta: serde_json::Value,
    pub created_at: chrono::DateTime<chrono::Utc>,
    /// The chain link, stamped by the CALLER after normalization.
    ///
    /// ⚠ Normalization cannot fill this in: `link_batch` advances one head per
    /// execution and must see the whole batch for an execution at once, so the
    /// caller groups and stamps. It starts `None` and a caller that forgets writes a
    /// chain ROOT — which is why `events_materialize` produced one per row until
    /// noetl/ai-meta#362. The field exists on this struct precisely so that
    /// forgetting is visible here rather than invisible in a column list.
    pub prev_event_id: Option<i64>,
}

/// Normalize an [`EventRequest`] into the `noetl.event` row shape: derive
/// the lifecycle `status`, build + sanitize the `result` envelope, resolve
/// the `event_id` (producer-stamped or server snowflake), look up the
/// `catalog_id`, and assemble + sanitize `meta`.  Mirrors the inline logic
/// `handle_event_inner` ran before this was extracted.
pub(crate) async fn normalize_event_to_row(
    state: &AppState,
    request: &EventRequest,
) -> Result<NormalizedEventRow, AppError> {
    let execution_id: i64 = request
        .execution_id
        .parse()
        .map_err(|_| AppError::Validation("Invalid execution_id".to_string()))?;

    // Prefer the application-supplied status; fall back to name-based
    // derivation for pre-PR-EE producers.
    let status: String = request
        .status
        .clone()
        .unwrap_or_else(|| event_status_from_name(&request.event_type).to_string());

    // Result envelope (must carry a top-level string `status` for the
    // `chk_event_result_shape` constraint) + credential scrub.
    let result = sanitize_sensitive_data(&build_result_object(request, &status));

    // noetl/ai-meta#104 Phase A: shadow-accept the canonical result URI the
    // worker stamps on over-budget references (`reference.uri`).  Default-off;
    // flag-on parses + validates + records acceptance WITHOUT changing
    // resolution (Phase C) or writing the Feather tier (Phase B).  Sits on the
    // shared normalization chokepoint so the synchronous ingest and the CQRS
    // materializer accept identically — under `NOETL_EVENT_INGEST_PUBLISH_ONLY`
    // both passes run, so the accept counter advances on the publish AND the
    // materialize of the same event (a shadow counter; the duplication is
    // harmless and expected under the gate).
    if state.config.result_uri_accept {
        accept_canonical_result_uri(&result, execution_id);
    }

    // Producer-stamped event_id, else a server-side snowflake.
    let event_id: i64 = match request.event_id.as_deref() {
        Some(raw) => raw
            .parse()
            .map_err(|_| AppError::Validation(format!("Invalid event_id: {raw}")))?,
        None => state.snowflake.generate()?,
    };

    // noetl/ai-meta#155 — phase timing only; no behaviour change on this path.
    let __t = std::time::Instant::now();
    let catalog_id = get_catalog_id(state, execution_id, "get_catalog_id_single").await?;
    crate::metrics::record_event_ingest_phase("catalog_id", __t.elapsed().as_secs_f64());

    let mut meta = request
        .meta
        .clone()
        .unwrap_or_else(|| serde_json::json!({}));
    if let serde_json::Value::Object(ref mut map) = meta {
        // Only the engine's own writer may record control flow.
        EngineMeta::strip_reserved(map);
        map.insert(
            "actionable".to_string(),
            serde_json::json!(request.actionable),
        );
        map.insert(
            "informative".to_string(),
            serde_json::json!(request.informative),
        );
        if let Some(ref worker_id) = request.worker_id {
            map.insert("worker_id".to_string(), serde_json::json!(worker_id));
        }
    }
    let meta = sanitize_sensitive_data(&meta);

    let created_at = request.created_at.unwrap_or_else(chrono::Utc::now);

    Ok(NormalizedEventRow {
        event_id,
        execution_id,
        catalog_id,
        event_type: request.event_type.clone(),
        node_name: request.step.clone(),
        status,
        result,
        meta,
        created_at,
        prev_event_id: None,
    })
}

async fn handle_event_inner(
    State(state): State<AppState>,
    Json(request): Json<EventRequest>,
) -> Result<Json<EventResponse>, AppError> {
    debug!(
        "Event received: execution_id={}, step={}, event_type={}",
        request.execution_id, request.step, request.event_type
    );

    let execution_id: i64 = request
        .execution_id
        .parse()
        .map_err(|_| AppError::Validation("Invalid execution_id".to_string()))?;

    // For command.claimed, check if already claimed
    if request.event_type == "command.claimed" {
        if let Some(command_id) = get_command_id(&request) {
            let __t = std::time::Instant::now();
            let __already =
                check_already_claimed(&state, execution_id, &command_id, &request.worker_id)
                    .await?;
            crate::metrics::record_event_ingest_phase("claim_check", __t.elapsed().as_secs_f64());
            if __already {
                // Already claimed by same worker - idempotent success
                return Ok(Json(EventResponse {
                    status: "ok".to_string(),
                    event_id: 0,
                    commands_generated: 0,
                }));
            }
        }
    }

    // Normalize into the `noetl.event` row shape via the shared fn (the
    // same one the CQRS materializer applies to native producer events,
    // #103 phase 2d) so the synchronous + materialized writes are
    // byte-identical.
    let __t = std::time::Instant::now();
    let row = normalize_event_to_row(&state, &request).await?;
    crate::metrics::record_event_ingest_phase("normalize", __t.elapsed().as_secs_f64());
    let event_id = row.event_id;

    // System meta-command events are NOT workflow events — they're the
    // infrastructure of the worker-driven drive (noetl/ai-meta#108). A single
    // drive emits command.claimed/started/call.done/command.completed for
    // `__orchestrate__`; at scale (thousands of drives) persisting them would
    // burst noetl.event + Postgres for no benefit — the drive state is a pure
    // function of the *real* step events, and the result is applied from the
    // in-memory `call.done` payload, not from a persisted row. So skip the
    // write for the meta-step. (The `command.issued` that delivers the command
    // is written separately by `dispatch_orchestrate_command`; eliminating that
    // last row needs a noetl.event-free claim path — tracked as a follow-up.)
    let is_meta_command =
        request.step == noetl_orchestrate_core::state::WorkflowState::ORCHESTRATE_META_STEP;
    if !is_meta_command {
        // CQRS write-path chokepoint (#103 2d-3): INSERT (gate off, default) or
        // publish to noetl_events (gate on → materializer is the sole writer).
        // `catalog_id` is always Some here — the playbook_started event wrote
        // one before any worker event, and the column is NOT NULL.
        let ev = event_row_from_normalized(&row);
        let __t = std::time::Instant::now();
        crate::handlers::event_write::emit_event(&state, state.pools.pool_for(execution_id), ev)
            .await?;
        crate::metrics::record_event_ingest_phase("emit", __t.elapsed().as_secs_f64());
    } else {
        crate::metrics::record_orchestrate_drive("event_suppressed");
    }

    let commands_generated =
        after_event_persisted(&state, &request, execution_id, event_id, row.catalog_id).await;

    Ok(Json(EventResponse {
        status: "ok".to_string(),
        event_id,
        commands_generated,
    }))
}

/// Does an ingested event trigger the orchestrator? A workflow step's command
/// finishing, either way, or the `call.done` that resumes one parked on an
/// async callback (an ordinary `call.done` is mid-flight and does not). Shared
/// by the per-event and batch ingests; `payload` is what they store as
/// `result.context`. The orchestrate meta-step is excluded: its own events must
/// never re-issue it.
fn fires_drive(
    step: &str,
    event_type: &str,
    meta: Option<&serde_json::Value>,
    payload: &serde_json::Value,
) -> bool {
    use noetl_orchestrate_core::state::{is_callback_resume_payload, WorkflowState};
    step != WorkflowState::ORCHESTRATE_META_STEP
        && match event_type {
            "command.completed" | "command.failed" => true,
            "call.done" => is_callback_resume_payload(meta, Some(payload)),
            _ => false,
        }
}

/// Everything [`handle_event_inner`] does AFTER the row is written: the
/// "persisted" log, the parked-completion signal, the meta-step apply and the
/// orchestrator trigger. Shared by the per-event path and `/api/events/seq`
/// (noetl/ai-meta#561) so a fused ingest runs byte-for-byte the same
/// post-write logic per event, in order.
async fn after_event_persisted(
    state: &AppState,
    request: &EventRequest,
    execution_id: i64,
    event_id: i64,
    catalog_id: Option<i64>,
) -> i32 {
    // Events that should NOT trigger engine processing
    let skip_engine_events = [
        "command.claimed",
        "command.started",
        "command.completed",
        "command.failed",
        "step.enter",
    ];
    let row_catalog_id = catalog_id;
    info!(
        "Event persisted: event_id={}, execution_id={}, event_type={}",
        event_id, execution_id, request.event_type
    );

    // noetl/ai-meta#559 2b: a parent's parked completion is what a resolved
    // child waits for before resuming it.
    if state.config.playbook_await_park && request.event_type == "command.completed" {
        let parked = request
            .payload
            .get("pending_callback")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if parked {
            if let Some(cmd) = request.payload.get("command_id").and_then(|v| v.as_str()) {
                crate::services::await_park::parked_completion_seen(cmd);
            }
        }
    }

    // Process through engine if applicable
    let commands_generated = if !skip_engine_events.contains(&request.event_type.as_str()) {
        // TODO: Implement engine event handling
        // This would call the orchestrator to evaluate next steps
        debug!(
            "Would process through engine: event_type={}",
            request.event_type
        );
        0
    } else {
        debug!(
            "Skipped engine for administrative event: {}",
            request.event_type
        );
        0
    };

    // Trigger orchestrator for workflow progression.
    //
    // `command.completed` advances the workflow to the next step;
    // `command.failed` checks whether the failure should terminate
    // the playbook (noetl/ai-meta#58 — without this trigger, failed
    // steps stalled the execution forever because the orchestrator
    // never got a chance to emit `playbook.failed`).
    //
    // The earlier `step != "end"` guard treated `end` as a sentinel
    // whose completion fired playbook.completed implicitly.  After
    // the noetl/ai-meta#54 orchestrator change (end is a real step
    // with its own `tool:` block), end's command.completed MUST
    // trigger the orchestrator — that's the pass where
    // `check_completion` sees end as done and emits
    // `playbook.completed`.  Without this trigger the playbook
    // stalled at `command.completed [end]` with no terminal event.
    if request.step == noetl_orchestrate_core::state::WorkflowState::ORCHESTRATE_META_STEP {
        // Worker-driven drive (noetl/ai-meta#108 slice 3): the `system/orchestrate`
        // plug-in's output (the OrchestrationResult) rides the `call.done` event
        // — the lifecycle `command.completed`/`claimed`/`started` carry no output.
        // Apply it (emit events + issue the real commands) instead of triggering
        // the orchestrator. Those real commands' completions re-trigger the drive
        // — the loop continues; the meta-command's own events never do.
        if request.event_type == "call.done" {
            let dispatched =
                get_command_id(request).and_then(|id| orchestrate_dispatch_id(execution_id, &id));
            let Some(dispatched) = dispatched else {
                // It cannot be told from an old one, so it is never applied.
                crate::metrics::record_orchestrate_drive("superseded");
                warn!(
                    execution_id,
                    "worker-driven: result names no drive of this execution; dropped"
                );
                return commands_generated;
            };
            match apply_worker_orchestration(
                state,
                execution_id,
                event_id,
                &request.payload,
                DriveReply::Command(dispatched),
            )
            .await
            {
                Ok(cmds) => info!(
                    execution_id,
                    commands = cmds,
                    "worker-driven: applied orchestrate result"
                ),
                Err(e) => warn!(execution_id, error = %e, "worker-driven: apply failed"),
            }
        }
    } else if fires_drive(
        &request.step,
        &request.event_type,
        request.meta.as_ref(),
        &request.payload,
    ) && !crate::handlers::event_write::should_publish(state, row_catalog_id.unwrap_or(0))
        .await
    {
        // CQRS write-path cutover (#103 2d-3): when the gate is on, this event was
        // PUBLISHED, not written — `noetl.event` doesn't have it yet, so triggering
        // here would rebuild stale state. The trigger relocates to the materializer's
        // write endpoint (`handlers::internal::events_project`), which fires it AFTER
        // the row is durably inserted (read-your-writes). Gate off (default): trigger
        // inline exactly as today.
        let __t = std::time::Instant::now();
        let __trig = trigger_orchestrator(state, execution_id, event_id).await;
        crate::metrics::record_event_ingest_phase("trigger", __t.elapsed().as_secs_f64());
        match __trig {
            Ok(cmds) => {
                info!(
                    "Orchestrator generated {} commands for execution {}",
                    cmds, execution_id
                );
            }
            Err(e) => {
                warn!("Orchestrator error: {}", e);
            }
        }
    }

    commands_generated
}

/// The `EventRow` the per-event ingest writes for a normalized request. One
/// builder for `/api/events` and `/api/events/seq`, so both write the same row.
fn event_row_from_normalized(row: &NormalizedEventRow) -> crate::handlers::event_write::EventRow {
    crate::handlers::event_write::EventRow::new(
        row.event_id,
        row.execution_id,
        row.catalog_id.unwrap_or(0),
        row.event_type.clone(),
        row.status.clone(),
        row.created_at,
    )
    .with_node(row.node_name.clone())
    .with_result(row.result.clone())
    .with_meta(row.meta.clone())
}

/// `POST /api/events/seq` body: one tool's `call.done` + `command.completed`.
#[derive(Debug, Clone, Deserialize)]
pub struct EventSeqRequest {
    pub events: Vec<EventRequest>,
}

/// `POST /api/events/seq` response: the ids written, in request order.
#[derive(Debug, Clone, Serialize)]
pub struct EventSeqResponse {
    pub status: String,
    pub event_ids: Vec<i64>,
    pub commands_generated: i32,
}

/// The only shape `/api/events/seq` accepts (noetl/ai-meta#561): exactly a
/// single tool's `call.done` followed by its `command.completed` — same
/// execution, same step, producer-stamped ids, not the orchestrate meta-step,
/// not a parked completion. Anything else is refused BEFORE anything is
/// written, so a worker that gets a 4xx can safely resend per event.
pub(crate) fn validate_event_seq(events: &[EventRequest]) -> Result<i64, String> {
    let [done, completed] = events else {
        return Err(format!("expected 2 events, got {}", events.len()));
    };
    if done.event_type != "call.done" || completed.event_type != "command.completed" {
        return Err(format!(
            "expected [call.done, command.completed], got [{}, {}]",
            done.event_type, completed.event_type
        ));
    }
    if done.execution_id != completed.execution_id || done.step != completed.step {
        return Err("events must share execution_id and step".to_string());
    }
    if done.step == noetl_orchestrate_core::state::WorkflowState::ORCHESTRATE_META_STEP {
        return Err("the orchestrate meta-step is never fused".to_string());
    }
    if done.event_id.is_none() || completed.event_id.is_none() {
        return Err("both events must carry a producer event_id".to_string());
    }
    if completed
        .payload
        .get("pending_callback")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return Err("a parked completion is never fused".to_string());
    }
    done.execution_id
        .parse::<i64>()
        .map_err(|_| "Invalid execution_id".to_string())
}

/// Ingest one tool's `call.done` + `command.completed` in one request
/// (noetl/ai-meta#561 worker lifecycle fusion). Each event is normalized and
/// post-processed by exactly the per-event code; the two rows go through ONE
/// `emit_events` (so `NOETL_EVENT_PUBLISH_BATCH` publishes them as one burst).
/// The worker only calls this when `NOETL_WORKER_FUSE_LIFECYCLE` is on.
pub async fn handle_event_seq(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(request): Json<EventSeqRequest>,
) -> Result<Json<EventSeqResponse>, AppError> {
    let started_at = std::time::Instant::now();
    let execution_id = validate_event_seq(&request.events).map_err(AppError::Validation)?;
    // Affinity forwards single events to the owning replica; the fused form is
    // not forwarded — refuse it so the worker resends per event.
    if state.affinity.active() {
        return Err(AppError::Conflict(
            "events/seq is not served under execution affinity".to_string(),
        ));
    }
    let result = async {
        claim_local_drive_if_marked(&state, &headers, &request.events[1]);
        let __t = std::time::Instant::now();
        let mut normalized = Vec::with_capacity(request.events.len());
        for ev in &request.events {
            normalized.push(normalize_event_to_row(&state, ev).await?);
        }
        crate::metrics::record_event_ingest_phase("normalize", __t.elapsed().as_secs_f64());
        let rows: Vec<_> = normalized.iter().map(event_row_from_normalized).collect();
        let __t = std::time::Instant::now();
        crate::handlers::event_write::emit_events(
            &state,
            state.pools.pool_for(execution_id),
            &rows,
        )
        .await?;
        crate::metrics::record_event_ingest_phase("emit_seq", __t.elapsed().as_secs_f64());
        let mut event_ids = Vec::with_capacity(normalized.len());
        let mut commands_generated = 0;
        for (ev, row) in request.events.iter().zip(normalized.iter()) {
            commands_generated =
                after_event_persisted(&state, ev, execution_id, row.event_id, row.catalog_id).await;
            event_ids.push(row.event_id);
        }
        Ok::<_, AppError>(EventSeqResponse {
            status: "ok".to_string(),
            event_ids,
            commands_generated,
        })
    }
    .await;
    let status_label = if result.is_ok() { "ok" } else { "error" };
    let duration_seconds = started_at.elapsed().as_secs_f64();
    for ev in &request.events {
        crate::metrics::record_event_ingest(&ev.event_type, status_label, duration_seconds);
    }
    result.map(Json)
}

/// Resolve an offloaded command context back to its full `{tool_config, args,
/// render_context}` (noetl/ai-meta#114).
///
/// When a `command.issued` context exceeded the budget, `persist_engine_command`
/// stashed it in `noetl.result_store` and left a tiny
/// `{ "__context_ref__": "noetl://…" }` marker on the event + command row in its
/// place.  The budget (`command_context_max_bytes`, default 512KB) covers the
/// serialised context, not the whole event.  Both `get_command` and
/// `claim_command` call this before handing the command to the worker, so the
/// worker normally receives the full context and is oblivious to the offload.
///
/// A within-budget (un-offloaded) context has no marker and is returned
/// unchanged.  On any resolution failure the marker is returned as-is and a WARN
/// is logged with `execution_id`; the worker then surfaces a missing-config
/// error rather than the server silently substituting empty data.
async fn resolve_command_context_ref(
    state: &AppState,
    context: serde_json::Value,
) -> serde_json::Value {
    use crate::handlers::execute::COMMAND_CONTEXT_REF_KEY;
    use crate::services::result_store::{parse_noetl_ref, ResultStoreService};

    let Some(ref_uri) = context
        .get(COMMAND_CONTEXT_REF_KEY)
        .and_then(|v| v.as_str())
    else {
        return context;
    };

    let parsed = match parse_noetl_ref(ref_uri) {
        Ok(p) => p,
        Err(e) => {
            warn!(ref_uri, %e, "command context reference unparseable; left as-is (noetl/ai-meta#114)");
            return context;
        }
    };
    let result_store = ResultStoreService::new(
        state.pools.pool_for(parsed.execution_id).clone(),
        state.snowflake.clone(),
    );
    match result_store.resolve(&parsed).await {
        Ok(Some(data)) => {
            crate::metrics::record_orchestrate_drive("context_ref_resolved");
            data
        }
        Ok(None) => {
            warn!(
                execution_id = parsed.execution_id,
                ref_uri,
                "command context reference not found in store; left as-is (noetl/ai-meta#114)"
            );
            context
        }
        Err(e) => {
            warn!(
                execution_id = parsed.execution_id,
                ref_uri, %e, "command context reference resolution failed; left as-is (noetl/ai-meta#114)"
            );
            context
        }
    }
}

/// Get command details from command.issued event.
///
/// GET /api/commands/{event_id}
///
/// Workers call this to fetch command config after a command-bus notification.
pub async fn get_command(
    State(state): State<AppState>,
    Path(event_id): Path<i64>,
) -> Result<Json<CommandResponse>, AppError> {
    debug!("Getting command for event_id={}", event_id);

    // Phase F R4-4: `GET /api/commands/{event_id}` is keyed by
    // event_id alone — execution_id isn't known until after the
    // lookup.  Use the cross-shard resolver: probe every shard,
    // first hit wins.  In single-pool fallback mode this is a
    // single probe against the one pool.
    // noetl.event is authoritative for normal commands; the event-free
    // `system/orchestrate` meta-command (noetl/ai-meta#108) is served from
    // noetl.command as a fallback (`pri` ordering keeps noetl.event first).
    let found = state
        .pools
        .find_first(|_shard_idx, pool| async move {
            sqlx::query_as::<_, (i64, String, String, serde_json::Value, serde_json::Value)>(
                r#"
                SELECT execution_id, node_name, node_type, context, meta FROM (
                    SELECT execution_id, node_name, node_type, context, meta, 0 AS pri
                    FROM noetl.event WHERE event_id = $1 AND event_type = 'command.issued'
                    UNION ALL
                    SELECT execution_id, step_name AS node_name, tool_kind AS node_type,
                           context, meta, 1 AS pri
                    FROM noetl.command WHERE event_id = $1
                ) s ORDER BY pri LIMIT 1
                "#,
            )
            .bind(event_id)
            .fetch_optional(&pool)
            .await
        })
        .await?;
    let row = found.map(|(_shard_idx, r)| r);

    match row {
        Some((execution_id, node_name, node_type, context, meta)) => {
            // Resolve an offloaded context back to the full payload before the
            // worker sees it (noetl/ai-meta#114).  No-op for within-budget
            // commands.
            let context = resolve_command_context_ref(&state, context).await;
            Ok(Json(CommandResponse {
                execution_id,
                node_id: node_name.clone(),
                node_name,
                action: node_type,
                context,
                meta,
            }))
        }
        None => Err(AppError::NotFound(format!(
            "command not found: {}",
            event_id
        ))),
    }
}

/// Atomically claim command and return command details.
///
/// POST /api/commands/{event_id}/claim
pub async fn claim_command(
    State(state): State<AppState>,
    Path(event_id): Path<i64>,
    Json(request): Json<ClaimRequest>,
) -> Result<Json<ClaimResponse>, AppError> {
    debug!(
        "Claim request received: event_id={}, worker_id={}",
        event_id, request.worker_id
    );

    // Phase F R4-4: resolve event_id -> execution_id via the
    // cross-shard probe, then open the tx on the per-execution
    // pool.  Two round trips in sharded mode (one probe + one tx
    // open) is the right trade-off vs. holding the tx open
    // across a fan-out scan — keeping shard-locality on the
    // claim transaction means the second SELECT (terminal-row
    // check) and any subsequent INSERTs all hit the same shard
    // and stay within the same tx scope.
    //
    // In single-pool fallback mode the resolver short-circuits
    // (one pool, one probe).
    // Resolve event_id -> execution_id. Normal commands carry a `command.issued`
    // event in noetl.event; the worker-driven `system/orchestrate` meta-command
    // (noetl/ai-meta#108) deliberately writes NO event (it would burst Postgres
    // at scale) — its command lives only in noetl.command. The `pri` ordering
    // keeps noetl.event authoritative when present (normal commands: exact prior
    // behavior); noetl.command is the fallback that only fires for the
    // event-free meta-command.
    let resolved_execution_id: Option<i64> = state
        .pools
        .find_first(|_shard_idx, pool| async move {
            sqlx::query_scalar::<_, i64>(
                r#"
                SELECT execution_id FROM (
                    SELECT execution_id, 0 AS pri FROM noetl.event
                    WHERE event_id = $1 AND event_type = 'command.issued'
                    UNION ALL
                    SELECT execution_id, 1 AS pri FROM noetl.command WHERE event_id = $1
                ) s ORDER BY pri LIMIT 1
                "#,
            )
            .bind(event_id)
            .fetch_optional(&pool)
            .await
        })
        .await?
        .map(|(_shard_idx, eid)| eid);

    let resolved_execution_id = resolved_execution_id
        .ok_or_else(|| AppError::NotFound(format!("command not found: {}", event_id)))?;

    let mut tx = state.pools.pool_for(resolved_execution_id).begin().await?;

    let cmd_row = sqlx::query(
        r#"
        SELECT execution_id, catalog_id, node_name, node_type, context, meta FROM (
            SELECT execution_id, catalog_id, node_name, node_type, context, meta, 0 AS pri
            FROM noetl.event WHERE event_id = $1 AND event_type = 'command.issued'
            UNION ALL
            SELECT execution_id, catalog_id, step_name AS node_name, tool_kind AS node_type,
                   context, meta, 1 AS pri
            FROM noetl.command WHERE event_id = $1
        ) s ORDER BY pri LIMIT 1
        "#,
    )
    .bind(event_id)
    .fetch_optional(&mut *tx)
    .await?;

    let Some(row) = cmd_row else {
        return Err(AppError::NotFound(format!(
            "command not found: {}",
            event_id
        )));
    };

    let execution_id: i64 = row.try_get("execution_id")?;
    let catalog_id: Option<i64> = row.try_get("catalog_id")?;
    let step: String = row.try_get("node_name")?;
    let tool_kind: String = row.try_get("node_type")?;
    let context: serde_json::Value = row
        .try_get("context")
        .unwrap_or_else(|_| serde_json::json!({}));
    // Resolve an offloaded context back to the full payload before the worker
    // sees it (noetl/ai-meta#114).  No-op for within-budget commands.  Both the
    // idempotent-reclaim and the fresh-claim return paths below use this value.
    let context = resolve_command_context_ref(&state, context).await;
    let meta: serde_json::Value = row
        .try_get("meta")
        .unwrap_or_else(|_| serde_json::json!({}));
    let command_id = meta
        .get("command_id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("{}:{}:{}", execution_id, step, event_id));

    // If command already reached terminal state, skip re-claim.
    let terminal_row = sqlx::query(
        r#"
        SELECT event_type
        FROM noetl.event
        WHERE execution_id = $1
          AND event_type IN ('command.completed', 'command.failed')
          AND (meta->>'command_id' = $2 OR result->'data'->>'command_id' = $2)
        ORDER BY event_id DESC
        LIMIT 1
        "#,
    )
    .bind(execution_id)
    .bind(&command_id)
    .fetch_optional(&mut *tx)
    .await?;

    if terminal_row.is_some() {
        return Err(AppError::Conflict(
            "Command already reached terminal state".to_string(),
        ));
    }

    // If execution already cancelled, reject claim.  Match every cancel
    // spelling: the cancel API writes `playbook_cancelled`, and checking only
    // `execution.cancelled` left queued commands claimable after a cancel.
    let cancelled_row = sqlx::query(
        r#"
        SELECT 1
        FROM noetl.event
        WHERE execution_id = $1
          AND event_type = ANY($2)
        LIMIT 1
        "#,
    )
    .bind(execution_id)
    .bind(&crate::db::queries::event::CANCELLED_EVENT_TYPES[..])
    .fetch_optional(&mut *tx)
    .await?;

    if cancelled_row.is_some() {
        return Err(AppError::Conflict(
            "Execution has been cancelled".to_string(),
        ));
    }

    // Acquire advisory transaction lock by command id.
    let lock_row =
        sqlx::query("SELECT pg_try_advisory_xact_lock(hashtext($1)::bigint) AS lock_acquired")
            .bind(&command_id)
            .fetch_one(&mut *tx)
            .await?;
    let lock_acquired: bool = lock_row.try_get("lock_acquired")?;
    if !lock_acquired {
        return Err(AppError::Conflict(
            "Command is being claimed by another worker".to_string(),
        ));
    }

    // Check if already claimed by another worker.
    let existing_claim = sqlx::query(
        r#"
        SELECT worker_id, meta
        FROM noetl.event
        WHERE execution_id = $1
          AND event_type = 'command.claimed'
          AND (meta->>'command_id' = $2 OR result->'data'->>'command_id' = $2)
        ORDER BY event_id DESC
        LIMIT 1
        "#,
    )
    .bind(execution_id)
    .bind(&command_id)
    .fetch_optional(&mut *tx)
    .await?;

    if let Some(existing) = existing_claim {
        let worker_id_db: Option<String> = existing.try_get("worker_id").ok();
        let worker_id_meta = existing
            .try_get::<serde_json::Value, _>("meta")
            .ok()
            .and_then(|value| {
                value
                    .get("worker_id")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
            });
        let existing_worker = worker_id_db.or(worker_id_meta);

        if let Some(existing_worker_id) = existing_worker {
            if existing_worker_id != request.worker_id {
                return Err(AppError::Conflict(format!(
                    "Command already claimed by {}",
                    existing_worker_id
                )));
            }
            // Idempotent claim by same worker.
            tx.commit().await?;
            return Ok(Json(ClaimResponse {
                status: "ok".to_string(),
                event_id,
                execution_id,
                node_id: step.clone(),
                node_name: step,
                action: tool_kind,
                context,
                meta,
            }));
        }
    }

    let claim_event_id = state.snowflake.generate()?;
    // Constraint-compliant `{status, context}` envelope — see
    // noetl/server#29 for why `{kind, data}` was rejected.  The
    // explicit claim path was missed in v2.4.3 because the load
    // smoke only exercised handle_event; Phase D Round 2's
    // multi-step kind validation surfaced it.
    let claim_result = serde_json::json!({
        "status": "RUNNING",
        "context": {
            "command_id": command_id,
            "worker_id": request.worker_id,
        }
    });
    let claim_meta = serde_json::json!({
        "command_id": command_id,
        "worker_id": request.worker_id,
        "actionable": false,
        "informative": true,
    });

    // Suppress the `command.claimed` event for the worker-driven orchestrate
    // meta-command (noetl/ai-meta#108): it's infrastructure, not a workflow step,
    // so it must not write to noetl.event (the claim's own state lives in the tx
    // below). The `orchestrate_in_flight` guard normally keeps an execution to one
    // drive at a time. That is not strict: the guard can expire and the bus can
    // redeliver. A duplicate drive is an accepted cost (see
    // `in_flight_guard_holds`), so skipping the claimed-event idempotency anchor
    // is acceptable here.
    // CQRS write-path chokepoint (#103 2d-3).  Gate-off: the command.claimed
    // event is written INSIDE the claim transaction exactly as before (atomic
    // with the noetl.command claim update).  Gate-on: the event is PUBLISHED
    // after the tx commits (the noetl.command claim stays in-tx — it's the queue
    // the worker reads), so it materializes like every other event and the
    // claim audit isn't lost.
    let publish_claim =
        crate::handlers::event_write::should_publish(&state, catalog_id.unwrap_or(0)).await;
    let claim_created_at = chrono::Utc::now();
    // Built once and used by BOTH branches, so the row the mirror sends and the
    // row the INSERT binds cannot describe different events (noetl/ai-meta#263).
    let claim_row = crate::handlers::event_write::EventRow::new(
        claim_event_id,
        execution_id,
        catalog_id.unwrap_or(0),
        "command.claimed",
        "RUNNING",
        claim_created_at,
    )
    .with_node(step.clone())
    .with_result(claim_result)
    .with_meta(claim_meta)
    .with_worker_id(Some(request.worker_id.clone()));
    let mut claim_event_to_publish: Option<crate::handlers::event_write::EventRow> = None;
    // noetl/ai-meta#263 — the gate-off branch below writes `noetl.event` itself,
    // so it never reaches `event_write::emit_events` and therefore never reached
    // the event-log-tier mirror that lives on that chokepoint.  Carried out of
    // the transaction and mirrored after the commit, exactly like the gate-on
    // branch's post-commit `emit_event`.
    let mut claim_event_to_mirror: Option<crate::handlers::event_write::EventRow> = None;
    if step != noetl_orchestrate_core::state::WorkflowState::ORCHESTRATE_META_STEP {
        if publish_claim {
            claim_event_to_publish = Some(claim_row);
        } else {
            // One-level event chain (RFC #115 Phase 2): stamp `prev_event_id`
            // from the per-execution chain head + advance the head, EXACTLY as
            // the `event_write::emit_events` chokepoint does for every other
            // server-originated event.  This gate-off branch writes the
            // `command.claimed` row in-tx (atomic with the claim), so it never
            // passed through that chokepoint — leaving `prev_event_id = NULL`
            // AND the chain head un-advanced.  The orphan that produced
            // (noetl/ai-meta#121): the next worker event (`command.started`)
            // linked back to `command.issued`, skipping the unlinked
            // `command.claimed`, so the off-server `chain_walk_from` hit a
            // NULL-prev non-genesis head, reported the spine `Incomplete`, and
            // the server reconciler re-drove the execution in a loop.  Linking
            // here keeps the chain `command.issued → command.claimed →
            // command.started …` walkable so the off-server builder completes.
            // `link_batch` advances the head before the INSERT — the same
            // advance-then-write ordering `emit_events` already uses; a (rare)
            // commit failure leaves an advanced head re-derived on restart, no
            // worse than the chokepoint path.  Gate-on (publish) links via the
            // post-commit `emit_event` above, so this is only reached gate-off.
            let prev_event_id = state
                .chain_heads
                .link_batch(execution_id, &[claim_event_id])
                .await
                .into_iter()
                .next()
                .flatten();
            let claim_row = claim_row.with_prev_event_id(prev_event_id);
            // noetl/ai-meta#326: this site MIRRORS the full row, so it must PERSIST
            // the full row. It previously stored 12 of 17 columns while sending all
            // 17 to the tier, so the tier held `parent_execution_id` and
            // `noetl.event` did not.
            sqlx::query(
                r#"
                INSERT INTO noetl.event (
                    event_id, execution_id, catalog_id, event_type,
                    node_id, node_name, status, result, meta, worker_id,
                    prev_event_id, created_at,
                    node_type, parent_event_id, parent_execution_id, context, error
                ) VALUES (
                    $1, $2, $3, $4,
                    $5, $6, $7, $8, $9, $10,
                    $11, $12,
                    $13, $14, $15, $16, $17
                )
                "#,
            )
            .bind(claim_row.event_id)
            .bind(claim_row.execution_id)
            // The original `Option<i64>` rather than the row's `unwrap_or(0)`:
            // this column is NOT NULL in practice (`playbook_started` wrote one
            // first) and binding the Option keeps the SQL byte-identical to what
            // this site has always sent.
            .bind(catalog_id)
            .bind(&claim_row.event_type)
            .bind(&claim_row.node_id)
            .bind(&claim_row.node_name)
            .bind(&claim_row.status)
            .bind(&claim_row.result)
            .bind(&claim_row.meta)
            .bind(&claim_row.worker_id)
            .bind(claim_row.prev_event_id)
            .bind(claim_row.created_at)
            // Bound from the SAME row the mirror serialises, so the two cannot
            // disagree. A genuinely absent value stays NULL — nothing is
            // fabricated to fill the column.
            .bind(&claim_row.node_type)
            .bind(claim_row.parent_event_id)
            .bind(claim_row.parent_execution_id)
            .bind(&claim_row.context)
            .bind(&claim_row.error)
            .execute(&mut *tx)
            .await?;
            claim_event_to_mirror = Some(claim_row);
        }
    }

    tx.commit().await?;

    if let Some(ev) = claim_event_to_publish {
        crate::handlers::event_write::emit_event(&state, state.pools.pool_for(execution_id), ev)
            .await?;
    }
    // noetl/ai-meta#263 — the second mirror call site, and the only other place
    // the server writes `noetl.event` for a live execution.
    //
    // `emit_events` mirrors before its publish/insert fork, which covers every
    // event that reaches it.  This one does not reach it: `should_publish` is
    // false for every **system-pool** execution by construction
    // (`is_system_execution` — they drain the stream, so they cannot be fed by
    // it), so `system/*` playbooks always took the in-tx branch and their
    // `command.claimed` events were never mirrored.  The comparator called them
    // `mirror_expected` — correctly, in server-mirror mode every authoritative
    // event is — and reported two `missing_event`s per hourly
    // `system/scheduled_cleanup` run, on a tier that is `primary` and serving.
    //
    // This does NOT reintroduce the two-producer ordering race that moved the
    // mirror off the worker in the first place.  That race was between two
    // *processes* appending independently; this is the same server process, and
    // the append happens after the claim's commit and before the claim response
    // returns — so the worker's next event for this execution cannot be emitted,
    // let alone mirrored, until this record is already in the tier.
    if let Some(ev) = claim_event_to_mirror {
        crate::handlers::ehdb_eventlog_mirror::mirror_rows(&state, std::slice::from_ref(&ev)).await;
        // noetl/ai-meta#332 -- the embedded shadow rides the SAME bypass as the
        // mirror. `emit_events` is not the only writer: this site writes
        // `noetl.event` directly, in-transaction, on the branch `should_publish`
        // takes when it returns false -- the only branch a system-pool execution
        // can take. Measured on prod: the shadow held 12 of 14 events for an
        // hourly `system/scheduled_cleanup`, missing exactly the rows written here.
        crate::handlers::ehdb_embedded::shadow_append(std::slice::from_ref(&ev));
        // noetl/ai-meta#366 -- the chain certificate rides the SAME bypass. A
        // roller that misses these rows runs permanently short, `reconcile`
        // fails the fold skip closed, and the feature disables itself. Observed
        // AFTER the commit so the chain only covers durable events.
        crate::services::certified_fold::observe(
            ev.execution_id,
            ev.event_id,
            &ev.event_type,
            ev.node_name.as_deref(),
            &ev.status,
        );
    }

    Ok(Json(ClaimResponse {
        status: "ok".to_string(),
        event_id,
        execution_id,
        node_id: step.clone(),
        node_name: step,
        action: tool_kind,
        context,
        meta,
    }))
}

/// Handle batched worker events.
///
/// POST /api/events/batch
pub async fn handle_batch_events(
    State(state): State<AppState>,
    Json(request): Json<BatchEventRequest>,
) -> Result<Json<BatchEventResponse>, AppError> {
    if request.events.is_empty() {
        return Ok(Json(BatchEventResponse {
            status: "ok".to_string(),
            event_ids: Vec::new(),
            commands_generated: 0,
        }));
    }

    let execution_id: i64 = request
        .execution_id
        .parse()
        .map_err(|_| AppError::Validation("Invalid execution_id".to_string()))?;

    let catalog_id = get_catalog_id(&state, execution_id, "get_catalog_id_batch").await?;
    // Phase F R4-3: batch writes land on this execution's shard.
    let mut tx = state.pools.pool_for(execution_id).begin().await?;
    let mut event_ids = Vec::with_capacity(request.events.len());

    // noetl/ai-meta#102 step 1 (worker side): a worker that batches a command's
    // lifecycle events (started / call.done / completed) into one POST lands them
    // as a single multi-row INSERT here — every event preserved (full per-item
    // granularity), but the N writes collapse to one round-trip.  Build all the
    // rows first, then one `QueryBuilder` multi-row INSERT (was: N individual
    // INSERTs in the txn loop).
    struct PreparedEvent {
        event_id: i64,
        event_type: String,
        step: String,
        status: String,
        result_obj: serde_json::Value,
        meta_obj: serde_json::Value,
    }
    let mut rows: Vec<PreparedEvent> = Vec::with_capacity(request.events.len());
    for item in &request.events {
        // Batch path uses the application-side snowflake generator (Phase F R1.5
        // of noetl/ai-meta#49).  Per-item app-side event_id isn't carried in
        // BatchEventItem yet; left as a follow-up.
        let event_id = state.snowflake.generate()?;
        let status = event_status_from_name(&item.event_type);

        // Constraint-compliant `{status, context}` envelope per noetl/server#29 —
        // `context` only when payload is an object; otherwise `{status}` alone.
        let mut result_map = serde_json::Map::new();
        result_map.insert(
            "status".to_string(),
            serde_json::Value::String(status.to_string()),
        );
        if let serde_json::Value::Object(_) = item.payload {
            result_map.insert("context".to_string(), item.payload.clone());
        }
        let result_obj = sanitize_sensitive_data(&serde_json::Value::Object(result_map));

        let mut meta_obj = serde_json::json!({
            "actionable": item.actionable,
            "informative": item.informative,
        });
        if let Some(worker_id) = &request.worker_id {
            if let serde_json::Value::Object(ref mut map) = meta_obj {
                map.insert("worker_id".to_string(), serde_json::json!(worker_id));
            }
        }
        let meta_obj = sanitize_sensitive_data(&meta_obj);

        event_ids.push(event_id);
        rows.push(PreparedEvent {
            event_id,
            event_type: item.event_type.clone(),
            step: item.step.clone(),
            status: status.to_string(),
            result_obj,
            meta_obj,
        });
    }

    let now = chrono::Utc::now();
    // CQRS write-path chokepoint (#103 2d-3).  Gate-off: in-tx multi-row INSERT
    // (byte-identical).  Gate-on: publish post-commit + the orchestrator trigger
    // relocates to the materializer endpoint.
    let publish_batch =
        crate::handlers::event_write::should_publish(&state, catalog_id.unwrap_or(0)).await;
    // Built once for both branches so the gate-off INSERT and the mirror send the
    // same events (noetl/ai-meta#263).
    let event_rows: Vec<crate::handlers::event_write::EventRow> = rows
        .iter()
        .map(|r| {
            crate::handlers::event_write::EventRow::new(
                r.event_id,
                execution_id,
                catalog_id.unwrap_or(0),
                r.event_type.clone(),
                r.status.clone(),
                now,
            )
            .with_node(r.step.clone())
            .with_result(r.result_obj.clone())
            .with_meta(r.meta_obj.clone())
            .with_worker_id(request.worker_id.clone())
        })
        .collect();
    if publish_batch {
        // Commit the (possibly empty) claim tx first, then publish.
        tx.commit().await?;
        crate::handlers::event_write::emit_events(
            &state,
            state.pools.pool_for(execution_id),
            &event_rows,
        )
        .await?;
    } else {
        // Same one-level chain stamping the `event_write::emit_events`
        // chokepoint performs (noetl/ai-meta#121): this gate-off batch INSERT
        // bypasses it, so link each row's `prev_event_id` from the
        // per-execution chain head + advance the head here, in batch order, so
        // the gate-off chain stays walkable for the off-server builder.  Rows in
        // a batch share one execution.
        let ids: Vec<i64> = rows.iter().map(|r| r.event_id).collect();
        let prevs = state.chain_heads.link_batch(execution_id, &ids).await;
        let event_rows: Vec<crate::handlers::event_write::EventRow> = event_rows
            .into_iter()
            .zip(prevs.iter())
            .map(|(r, prev)| r.with_prev_event_id(*prev))
            .collect();
        let mut qb = sqlx::QueryBuilder::new(
            // noetl/ai-meta#326: this site MIRRORS the full row, so it must
            // PERSIST the full row. It previously stored 12 of 17 columns while
            // sending all 17 to the tier — the tier held `parent_execution_id`
            // and `noetl.event` did not.
            "INSERT INTO noetl.event (event_id, execution_id, catalog_id, event_type, \
             node_id, node_name, status, result, meta, worker_id, prev_event_id, created_at, \
             node_type, parent_event_id, parent_execution_id, context, error) ",
        );
        qb.push_values(event_rows.iter(), |mut b, r| {
            b.push_bind(r.event_id)
                .push_bind(r.execution_id)
                // The original `Option<i64>`, not the row's `unwrap_or(0)` — same
                // reason as the claim site above: keeps the SQL byte-identical.
                .push_bind(catalog_id)
                .push_bind(&r.event_type)
                .push_bind(&r.node_id)
                .push_bind(&r.node_name)
                .push_bind(&r.status)
                .push_bind(&r.result)
                .push_bind(&r.meta)
                .push_bind(&r.worker_id)
                .push_bind(r.prev_event_id)
                .push_bind(r.created_at)
                // Bound from the SAME rows the mirror serialises below, so the two
                // cannot disagree. A genuinely absent value stays NULL — nothing is
                // fabricated to fill a column.
                .push_bind(&r.node_type)
                .push_bind(r.parent_event_id)
                .push_bind(r.parent_execution_id)
                .push_bind(&r.context)
                .push_bind(&r.error);
        });
        qb.build().execute(&mut *tx).await?;
        tx.commit().await?;
        // noetl/ai-meta#263 — same gap as the claim site: this in-tx batch INSERT
        // bypasses `emit_events`, so without this the tier would silently miss
        // every batched event on a system-pool execution.  `scheduled_cleanup`
        // does not batch today, which is why the reported gap was exactly the two
        // `command.claimed` rows — but the bypass is the same one and closing only
        // half of it would leave the tier's completeness dependent on which
        // ingest route a future system playbook happens to use.
        crate::handlers::ehdb_eventlog_mirror::mirror_rows(&state, &event_rows).await;
        // noetl/ai-meta#332 -- same bypass, same reason as the claim site above.
        crate::handlers::ehdb_embedded::shadow_append(&event_rows);
        // noetl/ai-meta#366 -- same bypass, same reason as the claim site above.
        for r in &event_rows {
            crate::services::certified_fold::observe(
                r.execution_id,
                r.event_id,
                &r.event_type,
                r.node_name.as_deref(),
                &r.status,
            );
        }
    }

    // Trigger orchestrator for any command.completed / command.failed in the
    // batch (noetl/server#669: a batched failure must be able to end the
    // playbook, as a single one does),
    // including end (end is now a real dispatched step per
    // noetl/ai-meta#54 — its command.completed is the trigger that
    // makes check_completion emit playbook.completed).  Mirrors the
    // call site in `handle_event` above; runs once per qualifying
    // event so a batch with multiple completions can still advance
    // multi-step playbooks.  Errors are logged and swallowed so a
    // bad-state evaluation doesn't fail the whole batch ingest.
    // Gate-on (publish_batch): skip — the trigger relocates to the materializer's
    // write endpoint (events_project), which fires it after the row materializes.
    for (idx, item) in request.events.iter().enumerate() {
        // A batch item carries no `meta`.
        if fires_drive(&item.step, &item.event_type, None, &item.payload) && !publish_batch {
            let trigger_event_id = event_ids[idx];
            match trigger_orchestrator(&state, execution_id, trigger_event_id).await {
                Ok(cmds) => {
                    info!(
                        "Orchestrator (batch) generated {} commands for execution {} step {}",
                        cmds, execution_id, item.step
                    );
                }
                Err(e) => {
                    warn!(
                        "Orchestrator error in batch for execution {} step {}: {}",
                        execution_id, item.step, e
                    );
                }
            }
        }
    }

    Ok(Json(BatchEventResponse {
        status: "ok".to_string(),
        event_ids,
        commands_generated: 0,
    }))
}

/// Extract command_id from request.
fn get_command_id(request: &EventRequest) -> Option<String> {
    // Try payload first
    if let Some(id) = request.payload.get("command_id").and_then(|v| v.as_str()) {
        return Some(id.to_string());
    }
    // Try meta
    if let Some(meta) = &request.meta {
        if let Some(id) = meta.get("command_id").and_then(|v| v.as_str()) {
            return Some(id.to_string());
        }
    }
    None
}

/// Check if command is already claimed.
async fn check_already_claimed(
    state: &AppState,
    execution_id: i64,
    command_id: &str,
    worker_id: &Option<String>,
) -> AppResult<bool> {
    let row: Option<(Option<String>, Option<serde_json::Value>)> =
        sqlx::query_as::<_, (Option<String>, Option<serde_json::Value>)>(
            r#"
            SELECT worker_id, meta FROM noetl.event
            WHERE execution_id = $1
              AND event_type = 'command.claimed'
              AND (meta->>'command_id' = $2 OR result->'data'->>'command_id' = $2)
            LIMIT 1
            "#,
        )
        .bind(execution_id)
        .bind(command_id)
        .fetch_optional(state.pools.pool_for(execution_id))
        .await?;

    if let Some((existing_worker, meta)) = row {
        let existing_worker_id = existing_worker.or_else(|| {
            meta.and_then(|m| {
                m.get("worker_id")
                    .and_then(|v| v.as_str())
                    .map(String::from)
            })
        });

        if let (Some(existing), Some(current)) = (&existing_worker_id, worker_id) {
            if existing != current {
                // Different worker - reject
                return Err(AppError::Conflict(format!(
                    "Command already claimed by {}",
                    existing
                )));
            }
            // Same worker - idempotent
            return Ok(true);
        }
    }

    Ok(false)
}

/// Build the `result` JSONB envelope for a `noetl.event` row.
///
/// Shape is constrained at the DB level by
/// `chk_event_result_shape`: top-level keys are limited to
/// `status` (required string), `reference` (optional object),
/// `context` (optional object).  Anything else fails the
/// constraint.  See noetl/server#29 for the history — the
/// previous `{kind, data}` / `{kind, store_tier, logical_uri}` /
/// `{kind, event_ids, total_parts}` envelopes all violated the
/// constraint and caused every POST /api/events that reached
/// the INSERT to 500.
///
/// Mapping:
/// - `result_kind = "ref"`  + `result_uri` set
///   → `{status, reference: {store_tier, logical_uri}}`
/// - `result_kind = "refs"` + `event_ids` set
///   → `{status, reference: {event_ids, total_parts}}`
/// - default (`"data"` or unknown):
///     - `payload` is a non-null object → `{status, context: <payload>}`
///     - `payload` is null/non-object   → `{status}`
fn build_result_object(request: &EventRequest, status: &str) -> serde_json::Value {
    let mut result = serde_json::Map::new();
    result.insert(
        "status".to_string(),
        serde_json::Value::String(status.to_string()),
    );

    match request.result_kind.as_str() {
        "ref" if request.result_uri.is_some() => {
            let uri = request.result_uri.as_ref().unwrap();
            let store_tier = if uri.starts_with("gs://") {
                "gcs"
            } else if uri.starts_with("s3://") {
                "s3"
            } else {
                "artifact"
            };
            result.insert(
                "reference".to_string(),
                serde_json::json!({
                    "store_tier": store_tier,
                    "logical_uri": uri,
                }),
            );
        }
        "refs" if request.event_ids.is_some() => {
            let event_ids = request.event_ids.as_ref().unwrap();
            result.insert(
                "reference".to_string(),
                serde_json::json!({
                    "event_ids": event_ids,
                    "total_parts": event_ids.len(),
                }),
            );
        }
        _ => {
            // Constraint requires `context` (when present) to be
            // an object.  Wire-format payload may be a primitive
            // for some legacy clients — skip the key entirely in
            // that case rather than corrupting the row.
            if let serde_json::Value::Object(_) = request.payload {
                result.insert("context".to_string(), request.payload.clone());
            }
        }
    }

    serde_json::Value::Object(result)
}

/// The playbook for a drive (dispatch, in-process trigger, worker apply).
///
/// Under `NOETL_PLAYBOOK_PARSE_CACHE` the parse is shared per immutable
/// `catalog_id` (noetl/ai-meta#561 slice 2); off, it is read and parsed fresh,
/// exactly as before.
async fn load_playbook_for_drive(
    state: &AppState,
    catalog_id: i64,
) -> AppResult<std::sync::Arc<crate::playbook::types::Playbook>> {
    if state.config.playbook_parse_cache {
        crate::metrics::record_orchestrate_drive("playbook_cache_lookup");
        return crate::handlers::advance::load_playbook(state, catalog_id).await;
    }
    // Phase F R4-3: noetl.catalog is a cluster-wide table.
    let playbook_yaml: String =
        sqlx::query_scalar("SELECT content FROM noetl.catalog WHERE catalog_id = $1")
            .bind(catalog_id)
            .fetch_one(state.pools.cluster())
            .await
            .map_err(|e| {
                AppError::Internal(format!(
                    "drive: load playbook for catalog_id {catalog_id}: {e}"
                ))
            })?;
    Ok(std::sync::Arc::new(
        crate::playbook::parser::parse_playbook(&playbook_yaml)?,
    ))
}

/// Get catalog_id for an execution.
///
/// Reads `noetl.event` first (authoritative when present), then falls back to
/// `noetl.command`.  The fallback is load-bearing under the CQRS write-path
/// cutover (noetl/ai-meta#103 2d-3): with `NOETL_EVENT_INGEST_PUBLISH_ONLY` on,
/// `noetl.event` is EMPTY (events are published to `noetl_events` and not
/// INSERTed until the materializer drains them), so a worker-emitted event's
/// `normalize_event_to_row` would resolve `catalog_id = None → 0` and the
/// published row would carry `catalog_id = 0`, FK-violating
/// `event_catalog_id_fkey` when the materializer INSERTs it (→ the whole batch
/// fails + the events are lost).  `noetl.command` is written synchronously even
/// under the gate (it's the command queue the worker reads), so it always
/// carries the execution's `catalog_id`.
async fn get_catalog_id(state: &AppState, execution_id: i64, site: &str) -> AppResult<Option<i64>> {
    // RFC #115 Phase 6: under `event_read_path=audit_only`, serve catalog_id from
    // the in-memory execute-time descriptor (seeded at `playbook_started`, before
    // the first event emit) — ZERO `noetl.event` read on this per-ingest hot path.
    // A cold descriptor (server restart mid-execution) falls through to the scan
    // below (counted `scan`), so correctness never regresses.
    let pool = state.pools.pool_for(execution_id);
    if matches!(
        state.config.event_read_path,
        crate::config::EventReadPath::AuditOnly
    ) {
        // Warm descriptor → served, ZERO read.
        if let Some(desc) = state.exec_descriptors.get(execution_id).await {
            if desc.catalog_id != 0 {
                crate::metrics::record_event_hotpath_read(site, "served_descriptor");
                return Ok(Some(desc.catalog_id));
            }
        }
        // Cold descriptor (a post-terminal straggler after the descriptor was
        // evicted on terminal, or a server restart mid-execution): resolve
        // catalog_id from `noetl.command` — the **synchronous** command queue
        // (written for every command regardless of the publish-only gate, the
        // queue the worker reads) — WITHOUT scanning `noetl.event`.  So
        // get_catalog_id never reads `noetl.event` under audit_only.  We do NOT
        // re-seed the descriptor here: re-seeding an already-evicted terminal
        // execution would re-accumulate exactly the per-execution memory the
        // terminal eviction frees (the unbounded growth this RFC removes).
        crate::metrics::record_event_hotpath_read(site, "served_command");
        let row: Option<(i64,)> = sqlx::query_as::<_, (i64,)>(
            "SELECT catalog_id FROM noetl.command WHERE execution_id = $1 LIMIT 1",
        )
        .bind(execution_id)
        .fetch_optional(pool)
        .await?;
        return Ok(row.map(|(id,)| id));
    }
    // noetl/ai-meta#561 slice 2: the same warm-descriptor read under event_scan,
    // and nothing else from audit_only. A cold descriptor scans as before.
    if state.config.ingest_catalog_from_descriptor {
        if let Some(desc) = state.exec_descriptors.get(execution_id).await {
            if desc.catalog_id != 0 {
                crate::metrics::record_event_hotpath_read(site, "served_descriptor");
                return Ok(Some(desc.catalog_id));
            }
        }
    }
    crate::metrics::record_event_hotpath_read(site, "scan");

    // event_scan (default/prod): unchanged — noetl.event authoritative when
    // present, noetl.command the fallback under the publish-only gate.
    if let Some((id,)) = sqlx::query_as::<_, (i64,)>(
        "SELECT catalog_id FROM noetl.event WHERE execution_id = $1 LIMIT 1",
    )
    .bind(execution_id)
    .fetch_optional(pool)
    .await?
    {
        return Ok(Some(id));
    }
    let row: Option<(i64,)> = sqlx::query_as::<_, (i64,)>(
        "SELECT catalog_id FROM noetl.command WHERE execution_id = $1 LIMIT 1",
    )
    .bind(execution_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(id,)| id))
}

/// Map event name to status.
fn event_status_from_name(event_name: &str) -> &'static str {
    if event_name.contains("done")
        || event_name.contains("exit")
        || event_name.contains("completed")
    {
        "COMPLETED"
    } else if event_name.contains("error") || event_name.contains("failed") {
        "FAILED"
    } else {
        "RUNNING"
    }
}

/// Merge the locator accessors (`_ref`, `_store`, `_uri`) from a kept
/// `reference` block into the bounded `extracted` summary, so the flat step
/// binding (`{{ step._ref }}`, `{{ step._store }}`) carries them without the
/// bulk payload.  Only injects when `extracted` is a JSON object and the keys
/// aren't already present (the worker's own inline `{data:{_ref}}` shape wins).
/// A non-object `extracted` (scalar / array summary) is returned untouched.
fn with_ref_accessors(
    mut extracted: serde_json::Value,
    ref_block: Option<&serde_json::Value>,
) -> serde_json::Value {
    let (Some(obj), Some(reference)) = (extracted.as_object_mut(), ref_block) else {
        return extracted;
    };
    for (accessor, field) in [("_ref", "ref"), ("_store", "store"), ("_uri", "uri")] {
        if obj.contains_key(accessor) {
            continue;
        }
        if let Some(v) = reference.get(field) {
            obj.insert(accessor.to_string(), v.clone());
        }
    }
    extracted
}

/// Resolve any `{status, reference: {ref: "noetl://..."}}` results in `events`
/// back to the inline `{status, context: <data>}` shape the orchestrator reads.
///
/// Results-by-reference: the worker stages an over-budget tool result in the
/// result store and emits only a small reference on the event (keeping the
/// event log lean).  The orchestrator needs the data to evaluate `output.*`
/// guards / `set:` and to dispatch cursor bodies, so it rehydrates the
/// reference here — only for the events it's about to apply, not the whole log.
/// Inline results (no `reference`) and unresolvable refs are left untouched.
/// Resolve over-budget result references inline before the orchestrator
/// applies the events.
///
/// The worker stages results larger than its inline budget in the durable
/// result store and emits a `{data: {_ref}}` placeholder plus a sibling
/// `reference` block instead of the data (see
/// `repos/worker/src/executor/command.rs` `build_reference_or_inline`).  The
/// orchestrator's state machine (`extract_user_data`, the cursor drive,
/// `build_context`) reads the actual data out of the event — a placeholder
/// makes a cursor claim look like it returned zero rows, which stalls the
/// loop.  So before `from_events` / `evaluate_state` see the events, we swap
/// each placeholder for the resolved data.
///
/// The reference sits at one of two paths depending on how the `call.done`
/// envelope wrapped the tool result. Nested (the standard envelope) puts the
/// tool result under `context.result`, so the reference is at
/// `result.context.result.reference` and the placeholder at
/// `result.context.result.context.data._ref`. Top-level (an un-wrapped tool
/// result) puts the reference at `result.reference` and the placeholder at
/// `result.context.data._ref`.
///
/// In both cases `reference.ref` is the `noetl://` URI and the sibling
/// `context` is replaced with the resolved store payload (`{data: {...}}`),
/// then the `reference` block is dropped so the result reads like an inline
/// one.
pub(crate) async fn hydrate_result_references(
    events: &mut [crate::db::models::Event],
    result_store: &crate::services::result_store::ResultStoreService,
    keep_refs: bool,
) {
    use crate::services::result_store::parse_noetl_ref;

    enum Shape {
        /// reference at `result.context.result.reference`
        Nested,
        /// reference at `result.reference`
        TopLevel,
    }

    let mut hydrated = 0usize;
    let mut kept = 0usize;
    for ev in events.iter_mut() {
        let Some(result) = ev.result.as_mut() else {
            continue;
        };
        // Locate the reference URI + remember which envelope shape carried it.
        let (shape, ref_uri) = if let Some(u) = result
            .pointer("/context/result/reference/ref")
            .and_then(|v| v.as_str())
        {
            (Shape::Nested, u.to_string())
        } else if let Some(u) = result.pointer("/reference/ref").and_then(|v| v.as_str()) {
            (Shape::TopLevel, u.to_string())
        } else {
            continue;
        };

        // References-in-state (noetl/ai-meta#101 phase 2): when gated on AND the
        // reference carries an `extracted` predicate block (phase 1), keep the
        // reference and surface `extracted` as the readable `context.data` —
        // instead of resolving the full payload inline.  `extract_user_data`
        // then reads `extracted` for `when:`/`set:` evaluation; the reference
        // block stays on the event so `build_context` carries it and the worker
        // resolves the bulk payload at render time.  No `extracted` (pre-phase-1
        // refs) falls through to the resolve path below for back-compat.
        if keep_refs {
            let (extracted, ref_block) = match shape {
                Shape::Nested => (
                    result
                        .pointer("/context/result/reference/extracted")
                        .cloned(),
                    result.pointer("/context/result/reference").cloned(),
                ),
                Shape::TopLevel => (
                    result.pointer("/reference/extracted").cloned(),
                    result.pointer("/reference").cloned(),
                ),
            };
            if let Some(extracted) = extracted {
                // Surface the locator accessors (`_ref`, `_store`, `_uri`) on the
                // kept summary so reference-only consumers — `{{ step._ref }}`
                // (artifact.get lazy-load), `{{ step._ref is defined }}` /
                // `{{ step._store }}` (storage-tier predicates) — resolve off the
                // bounded block without pulling the bulk payload (the consume
                // side of noetl/ai-meta#115 Phase 1). The bulk stays in the store
                // behind `reference.ref`; the worker resolves it only for inputs
                // that bind the bulk (see worker `resolve_context_references`).
                let data = serde_json::json!({ "data": with_ref_accessors(extracted, ref_block.as_ref()) });
                match shape {
                    Shape::Nested => {
                        if let Some(inner) = result
                            .get_mut("context")
                            .and_then(|c| c.get_mut("result"))
                            .and_then(|r| r.as_object_mut())
                        {
                            inner.insert("context".to_string(), data);
                            kept += 1;
                        }
                    }
                    Shape::TopLevel => {
                        if let Some(obj) = result.as_object_mut() {
                            obj.insert("context".to_string(), data);
                            kept += 1;
                        }
                    }
                }
                continue; // keep the reference; do not resolve
            }
        }

        let parsed = match parse_noetl_ref(&ref_uri) {
            Ok(p) => p,
            Err(e) => {
                warn!(execution_id = ev.execution_id, ref_uri, %e, "unparseable result reference; left as-is");
                continue;
            }
        };
        let resolved = match result_store.resolve(&parsed).await {
            Ok(Some(data)) => data,
            Ok(None) => {
                warn!(
                    execution_id = ev.execution_id,
                    ref_uri, "result reference not found in store; left as-is"
                );
                continue;
            }
            Err(e) => {
                warn!(execution_id = ev.execution_id, ref_uri, %e, "result reference resolution failed; left as-is");
                continue;
            }
        };

        // Splice the resolved payload over the `{data: {_ref}}` placeholder
        // and drop the `reference` block so the event reads as inline.
        match shape {
            Shape::Nested => {
                if let Some(inner) = result
                    .get_mut("context")
                    .and_then(|c| c.get_mut("result"))
                    .and_then(|r| r.as_object_mut())
                {
                    inner.insert("context".to_string(), resolved);
                    inner.remove("reference");
                    hydrated += 1;
                }
            }
            Shape::TopLevel => {
                if let Some(obj) = result.as_object_mut() {
                    obj.insert("context".to_string(), resolved);
                    obj.remove("reference");
                    hydrated += 1;
                }
            }
        }
    }
    if hydrated > 0 || kept > 0 {
        debug!(
            hydrated,
            kept, "hydrate_result_references: resolved / kept-by-reference over-budget results"
        );
    }
}

/// Columns the orchestrator reads from `noetl.event`, in the order
/// [`parse_event_rows`] expects.
const ORCH_EVENT_COLS: &str = r#"
        SELECT event_id, execution_id, catalog_id,
               parent_event_id, parent_execution_id,
               event_type, node_id, node_name, node_type, status,
               context, meta, result, worker_id,
               NULLIF(meta->>'attempt', '')::int AS attempt,
               created_at
        FROM noetl.event "#;

/// Same projection as [`ORCH_EVENT_COLS`] plus the `prev_event_id` chain link —
/// the column the chain-walk state builder (RFC noetl/ai-meta#115 Phase 3) follows
/// one level at a time.  Only used by [`fetch_chain_node`], which always pins
/// `WHERE execution_id = $1 AND event_id = $2` (the `(execution_id, event_id)` PK),
/// so this never drives a `WHERE execution_id`-only scan.
const ORCH_EVENT_COLS_WITH_PREV: &str = r#"
        SELECT event_id, execution_id, catalog_id,
               parent_event_id, parent_execution_id,
               event_type, node_id, node_name, node_type, status,
               context, meta, result, worker_id,
               NULLIF(meta->>'attempt', '')::int AS attempt,
               created_at, prev_event_id
        FROM noetl.event "#;

/// Map rows selected via [`ORCH_EVENT_COLS`] into `Event`s.  `attempt` lives in
/// `meta` JSONB (no dedicated column), sourced via the `NULLIF(...)::int` alias.
/// Re-exported for the Phase-1 fold (ai-meta#265) so a fold from Postgres
/// builds the SAME `Event` values the orchestrator's own rebuild path does.
/// A second parser here would be a second definition of what an event IS.
pub(crate) fn parse_event_rows_for_fold(
    rows: Vec<sqlx::postgres::PgRow>,
) -> Vec<crate::db::models::Event> {
    parse_event_rows(rows)
}

/// Read `noetl.event.created_at`, coercing a tz-less column.
///
/// # The bug this fixes (ai-meta#265 Phase 1)
///
/// `noetl.event.created_at` is declared **`timestamp without time zone`**, and
/// `models::Event.created_at` is `DateTime<Utc>`. sqlx decodes `timestamptz`
/// into `DateTime<Utc>` and `timestamp` into `NaiveDateTime` — so
/// `try_get::<DateTime<Utc>>("created_at")` fails on **every row**, and the
/// previous `.unwrap_or_else(|_| Utc::now())` silently substituted the *current
/// time* for the event's real one.
///
/// The consequence is not cosmetic. `WorkflowState::apply_event` propagates
/// `event.timestamp` into `started_at`, `completed_at` and per-step
/// `entered_at`/`completed_at`, so the reconstructed state embedded **the
/// moment of the rebuild**. Measured with the determinism probe: folding one
/// 13-event execution twice, 8 ms apart, differed in exactly five fields, all
/// timestamps, all 8 ms apart — while folding the *same in-memory events* twice
/// was byte-identical. The fold was deterministic; the loader was not.
///
/// Two things follow, and the second is the reason this is a defect rather than
/// a curiosity:
///
/// 1. A re-fold can never reproduce a stored state's digest, which is the
///    premise the event-sourced read model rests on.
/// 2. **Two replicas rebuilding the same execution get different
///    `entered_at`/`completed_at`.** Anything that compares or templates on
///    those is reading fold time, not event time.
///
/// The codebase half-knew: `StepInfo::completed_event_id` and
/// `ctx_set_marks` both carry doc comments saying `completed_at` "derives from
/// the `Utc::now()` loader fallback and varies across reconstructions", and
/// ai-meta#85 worked around it by keying on `event_id`. The workaround was
/// correct; the cause was left in place. server#150 fixed the same class in
/// `replay::load_events` ("coerce created_at TIMESTAMP → TIMESTAMPTZ") and this
/// loader never got it.
///
/// # Why it still falls back rather than failing
///
/// A row whose timestamp decodes as neither type is a schema the binary does
/// not understand, and refusing the whole rebuild for it would turn a column
/// change into an outage. But the fallback is now **last**, not first, and it
/// is counted — an unattributable `now()` is what made this invisible for so
/// long.
fn created_at_from_row(r: &sqlx::postgres::PgRow) -> chrono::DateTime<chrono::Utc> {
    match created_at_of(
        r.try_get::<chrono::DateTime<chrono::Utc>, _>("created_at")
            .ok(),
        r.try_get::<chrono::NaiveDateTime, _>("created_at").ok(),
    ) {
        Some(ts) => ts,
        None => {
            crate::metrics::record_event_created_at_fallback();
            chrono::Utc::now()
        }
    }
}

/// The decision, as a pure function so it is testable without a database.
///
/// `timestamptz` wins when both decode — it is the unambiguous encoding. A
/// tz-less value is interpreted as UTC, which is what the column means here:
/// the writer stores `now()` on a UTC server and the tailer already treats it
/// that way (`services::internal`, "noetl.event.created_at is tz-less").
pub(crate) fn created_at_of(
    tz_aware: Option<chrono::DateTime<chrono::Utc>>,
    naive: Option<chrono::NaiveDateTime>,
) -> Option<chrono::DateTime<chrono::Utc>> {
    if let Some(ts) = tz_aware {
        return Some(ts);
    }
    naive.map(|n| chrono::DateTime::from_naive_utc_and_offset(n, chrono::Utc))
}

#[cfg(test)]
mod created_at_tests {
    use super::created_at_of;
    use chrono::{DateTime, NaiveDate, TimeZone, Utc};

    fn naive() -> chrono::NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 8, 26)
            .unwrap()
            .and_hms_milli_opt(3, 44, 48, 468)
            .unwrap()
    }

    /// THE TEST THAT WOULD HAVE CAUGHT IT.
    ///
    /// A tz-less row — which is what `noetl.event.created_at` actually is —
    /// must decode to the ROW'S value. Before the fix this path produced
    /// `Utc::now()`, and every existing test passed because none of them
    /// compared the result to the row.
    #[test]
    fn a_tz_less_row_decodes_to_the_rows_value_not_now() {
        let got = created_at_of(None, Some(naive())).expect("a tz-less row must decode");
        assert_eq!(
            got,
            Utc.with_ymd_and_hms(2026, 8, 26, 3, 44, 48).unwrap()
                + chrono::Duration::milliseconds(468),
            "the tz-less column must be read as UTC, not replaced by the current time"
        );
        // …and emphatically not the current time.
        assert!(
            (Utc::now() - got).num_days() > 0 || got.timestamp() != Utc::now().timestamp(),
            "decoded value must not be now()"
        );
    }

    /// A tz-aware column still works — deployments differ, and a fix that broke
    /// the other encoding would just move the outage.
    #[test]
    fn a_tz_aware_row_still_decodes_and_wins() {
        let tz: DateTime<Utc> = Utc.with_ymd_and_hms(2020, 1, 2, 3, 4, 5).unwrap();
        assert_eq!(created_at_of(Some(tz), None), Some(tz));
        // Both present: the unambiguous encoding wins.
        assert_eq!(created_at_of(Some(tz), Some(naive())), Some(tz));
    }

    /// Neither decodes ⇒ `None`, so the CALLER owns the fallback and can count
    /// it. The old code buried the fallback inside the decode, which is why an
    /// every-row failure looked like normal operation.
    #[test]
    fn neither_encoding_is_a_reported_absence_not_a_silent_now() {
        assert_eq!(created_at_of(None, None), None);
    }
}

fn parse_event_rows(rows: Vec<sqlx::postgres::PgRow>) -> Vec<crate::db::models::Event> {
    use sqlx::Row;
    rows.into_iter()
        .map(|r| crate::db::models::Event {
            id: r.try_get("event_id").unwrap_or(0),
            execution_id: r.try_get("execution_id").unwrap_or(0),
            catalog_id: r.try_get("catalog_id").unwrap_or(0),
            event_id: r.try_get("event_id").unwrap_or(0),
            parent_event_id: r.try_get("parent_event_id").ok(),
            parent_execution_id: r.try_get("parent_execution_id").ok(),
            event_type: r.try_get("event_type").unwrap_or_default(),
            node_id: r.try_get("node_id").ok(),
            node_name: r.try_get("node_name").ok(),
            node_type: r.try_get("node_type").ok(),
            status: r.try_get("status").unwrap_or_default(),
            context: r.try_get("context").ok(),
            meta: r.try_get("meta").ok(),
            result: r.try_get("result").ok(),
            worker_id: r.try_get("worker_id").ok(),
            attempt: r.try_get("attempt").ok(),
            created_at: created_at_from_row(&r),
        })
        .collect()
}

/// Outcome of a bounded state rebuild (noetl/ai-meta#101 block b).  Callers
/// set `applied_count = folded_count`: the exact number of events the rebuilt
/// `state` reflects, read in the same database snapshot as the fold's events
/// (noetl/server#652), never a count taken before or after it.
#[derive(Clone)]
struct RebuildResult {
    state: crate::engine::state::WorkflowState,
    last_event_id: i64,
    snapshot_version: i64,
    /// The interval base: the `applied_count` embodied in the persisted
    /// snapshot this rebuild started from (see
    /// `ExecOrchState::snapshot_applied_count`). 0 for a fold from scratch (no
    /// snapshot, version-0 WAL snapshot, chain walk). See
    /// [`snapshot_base_count`].
    snapshot_applied_count: i64,
    routing_meta: Option<serde_json::Value>,
    /// How many events the folded `state` reflects (noetl/server#652).
    ///
    /// - No snapshot, version-0 WAL snapshot refold, chain walk: the fold is
    ///   from scratch, so it is the number of events loaded.
    /// - Watermarked snapshot: [`COUNT_THROUGH_HEAD_SQL`] at the fold's head,
    ///   run in the SAME `REPEATABLE READ READ ONLY` transaction as the
    ///   events-since query, so a straggler that commits mid-rebuild is either
    ///   in both (folded and counted) or in neither.
    ///
    /// A certificate-skipped rebuild (`rebuild_or_skip`) returns the cached
    /// value, which stays exact because the skip is only taken when the chain
    /// has not advanced.
    folded_count: i64,
}

/// `folded_count` for the snapshot branch of [`rebuild_state_uncached`]
/// (noetl/server#652). Mirrors [`fold_after_snapshot`]: a version-0 snapshot
/// with events in hand is refolded from scratch (`from_events` is `None`
/// exactly when the slice is empty), so the loaded window is the count.
/// Otherwise the snapshot base plus the window is what the state reflects,
/// i.e. the events at or below the head, counted in the fold's own snapshot.
///
/// Not `snap.applied_count + events.len()`: the straggler margin re-loads
/// events the snapshot already holds, and legacy snapshots carry no count.
fn snapshot_folded_count(version: i64, events_len: usize, through_head: Option<i64>) -> i64 {
    if version == 0 && events_len > 0 {
        events_len as i64
    } else {
        through_head.unwrap_or(0)
    }
}

/// `snapshot_applied_count` for the snapshot branch of
/// [`rebuild_state_uncached`]: the interval base the snapshot-write gate counts
/// from.
///
/// - Version-0 (WAL) snapshot: refolded from scratch, nothing persisted backs
///   it as a watermark, so the base is 0.
/// - Watermarked snapshot: the snapshot's own `meta.applied_count`, clamped to
///   `[0, folded_count]`. A legacy row without the field reads 0, which only
///   makes the next write earlier; the upper clamp keeps the gate's delta
///   non-negative if the stored count ever exceeds what the rebuild counted.
fn snapshot_base_count(version: i64, snap_applied_count: i64, folded_count: i64) -> i64 {
    if version == 0 {
        0
    } else {
        snap_applied_count.clamp(0, folded_count.max(0))
    }
}

/// Whether the snapshot branch needs the in-transaction bounded count: every
/// case [`snapshot_folded_count`] does not answer from the window length.
fn needs_through_head_count(version: i64, events_len: usize) -> bool {
    !(version == 0 && events_len > 0)
}

/// Upper bound for the in-transaction count: the fold's head, never below the
/// snapshot's own watermark (a window holding only below-watermark stragglers
/// still sits on a base that reflects every event up to `version`).
fn through_head_bound(version: i64, last_event_id: i64) -> i64 {
    version.max(last_event_id)
}

/// Events at or below a rebuilt head. Same definition the EHDB tier uses for
/// `applied_count` at a version (`ehdb_projection_fold::bounded_fold_at`: the
/// events `1..=version`). Only ever run inside the rebuild's own
/// `REPEATABLE READ` transaction (noetl/server#652).
const COUNT_THROUGH_HEAD_SQL: &str =
    "SELECT COUNT(*) FROM noetl.event WHERE execution_id = $1 AND event_id <= $2";

/// Isolation for the watermarked rebuild's event query + bounded count: one
/// MVCC snapshot for both statements (noetl/server#652). Must be the first
/// statement in the transaction.
const REBUILD_SNAPSHOT_TX_SQL: &str = "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY";

/// Install an event-scan rebuild into the orchestrator cache and invalidate the
/// pre-rebuild consistency proof (noetl/server#652).
///
/// `applied_count` is the rebuild's exact `folded_count`. `total` was counted
/// before the rebuild's event query, so it proves nothing about the rebuilt
/// state: it is cleared so the mismatch check and the snapshot gate cannot
/// act on it this pass (`skipped_unsettled`).
///
/// `last_count_check` is deliberately left alone: the next consistency count
/// waits out the 1 s `COUNT_THROTTLE` like any other. Clearing it made every
/// rebuild force an immediate recount, and under steady arrival an event
/// landing between that count and the next query mismatches, rebuilds and
/// forces again: a rebuild loop with no throttle.
fn install_event_scan_rebuild(
    cache: &mut crate::state::ExecOrchState,
    total: &mut Option<i64>,
    r: RebuildResult,
) {
    cache.applied_count = r.folded_count;
    cache.state = Some(r.state);
    cache.last_event_id = r.last_event_id;
    cache.snapshot_version = r.snapshot_version;
    cache.snapshot_applied_count = r.snapshot_applied_count;
    cache.routing_meta = r.routing_meta;
    *total = None;
}

/// Whether this pass runs the throttled consistency `COUNT(*)`: forced, cold
/// cache, never counted, or the throttle has elapsed. A rebuild does not reset
/// the throttle (noetl/server#652, see [`install_event_scan_rebuild`]).
fn consistency_count_due(
    force: bool,
    cold: bool,
    last_check: Option<std::time::Instant>,
    now: std::time::Instant,
    throttle: std::time::Duration,
) -> bool {
    force || cold || last_check.is_none_or(|t| now.duration_since(t) >= throttle)
}

/// A fresh `total` that the applied events plus the new ones do not account
/// for: a straggler is below the watermark and a bounded rebuild is due.
fn count_mismatch(total: Option<i64>, applied_count: i64, new_events: usize) -> bool {
    matches!(total, Some(t) if applied_count + new_events as i64 != t)
}

/// Margin (seconds) the snapshot rebuild re-scans behind the snapshot's write
/// time.  A straggler that lands below the snapshot `version` *after* the
/// snapshot is written carries a recent-ish `created_at` (the column is the
/// event's emit time, not its snowflake id), so loading events with
/// `created_at > snapshot.updated_at - MARGIN` catches it.  Covers worker
/// clock skew + emit-to-insert latency; re-applying the overlap is safe because
/// cursor counters are gated by the snapshot's `cursor_issued`/`cursor_completed`
/// id-sets.  Bounded small: machine-id interleaving makes a straggler's
/// `created_at` only milliseconds off; the margin only needs to cover
/// emit-to-insert latency + worker clock skew (NTP keeps this sub-second).
const REBUILD_STRAGGLER_MARGIN_SECS: i64 = 30;

/// Rebuild orchestrator state with a **bounded** event load: from the latest
/// `projection_snapshot` + the events after it (by id, plus a `created_at`
/// margin window to catch below-watermark stragglers), or — when no snapshot
/// exists yet — the full (still-small) early log.  This replaced the unbounded
/// full-log replay that OOM'd the server at scale: a straggler below the
/// incremental watermark used to trigger a reload of the entire (growing) event
/// log on nearly every completion under high concurrency.
/// Resolve over-budget cursor claim references into inline `claim_rows` before
/// the drive runs (references-in-state, noetl/ai-meta#101 phase 2).  A referenced
/// claim has `claim_ref` set + empty `claim_rows` (the sync `apply_event` can't
/// resolve); this async pass fills the rows so the cursor fans out instead of
/// wrongly draining.  No-op unless the flag kept a claim reference.
///
/// A claim that turns out to have found nothing keeps its reference and is
/// marked: the loop may end, and its exit names what was read. One that cannot
/// be read, or holds no list of rows, stays unresolved, which the drive reports
/// as an error.
async fn resolve_cursor_claim_refs(
    ws: &mut crate::engine::state::WorkflowState,
    result_store: &crate::services::result_store::ResultStoreService,
) {
    use crate::services::result_store::parse_noetl_ref;
    for step in ws.steps.values_mut() {
        if !step.is_cursor {
            continue;
        }
        for frame in step.cursor_frames.values_mut() {
            if !frame.claim_rows.is_empty() || frame.claim_empty {
                continue;
            }
            let Some(uri) = frame.claim_ref.clone() else {
                continue;
            };
            let parsed = match parse_noetl_ref(&uri) {
                Ok(p) => p,
                Err(e) => {
                    warn!(uri, %e, "cursor claim reference unparseable");
                    continue;
                }
            };
            match result_store.resolve(&parsed).await {
                Ok(Some(data)) => resolve_found(frame, &uri, &data),
                Ok(None) => warn!(uri, "cursor claim reference not found in store"),
                Err(e) => warn!(uri, %e, "cursor claim reference resolve failed"),
            }
        }
    }
}

/// The payload a claim's reference names has been read.
fn resolve_found(
    frame: &mut crate::engine::state::CursorFrame,
    uri: &str,
    data: &serde_json::Value,
) {
    match extract_claim_rows(data) {
        Some(rows) if !rows.is_empty() => {
            frame.claim_rows = rows;
            frame.claim_ref = None;
        }
        Some(_) => frame.claim_empty = true,
        None => warn!(
            uri,
            "cursor claim reference resolved but no rows array found"
        ),
    }
}

/// Pull the claimed rows array out of a resolved claim payload, trying the
/// common shapes the store may hold for a tool result.
fn extract_claim_rows(data: &serde_json::Value) -> Option<Vec<serde_json::Value>> {
    for ptr in ["/rows", "/data/rows", "/result/rows", "/context/data/rows"] {
        if let Some(arr) = data.pointer(ptr).and_then(|v| v.as_array()) {
            return Some(arr.clone());
        }
    }
    crate::engine::state::extract_user_data(data)
        .and_then(|d| d.get("rows").and_then(|r| r.as_array()).cloned())
}

/// Cached rebuilds the chain certificate may license reuse of
/// (noetl/ai-meta#366). Empty and unused unless `NOETL_CHAIN_CERT` is on.
static REBUILD_CACHE: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<i64, RebuildResult>>,
> = std::sync::OnceLock::new();

fn rebuild_cache() -> &'static std::sync::Mutex<std::collections::HashMap<i64, RebuildResult>> {
    // Register the eviction hook the first time the cache is touched, so the
    // certificate cache can drop entries here when it bounds itself. Without
    // it this map — which holds a whole `WorkflowState` per execution —
    // outlives the certificate cache and grows without bound.
    REBUILD_CACHE.get_or_init(|| {
        crate::services::certified_fold::register_rebuild_evictor(forget_rebuild);
        std::sync::Mutex::new(std::collections::HashMap::new())
    })
}

/// Drop one execution's cached rebuild. Registered with `certified_fold` so a
/// bound enforcement or a terminal event clears both caches together.
fn forget_rebuild(execution_id: i64) {
    if let Some(m) = REBUILD_CACHE.get() {
        if let Ok(mut m) = m.lock() {
            m.remove(&execution_id);
        }
    }
}

/// Keep a cached rebuild in step with a snapshot this server just saved
/// (noetl/server#652 review follow-up).
///
/// When the chain certificate licenses reusing a cached rebuild, its
/// `snapshot_version` / `snapshot_applied_count` are installed as the interval
/// base. Without this, an entry cached before a successful save still carries
/// the OLD base, so the next certified skip re-installs it and the gate
/// re-opens on events the new snapshot already holds (a redundant write per
/// certified pass until the chain moves).
///
/// The entry is patched only when it describes exactly the fold that was
/// saved: folded up to the saved `version` (`last_event_id == version`) AND
/// embodying the saved count (`folded_count == applied`). The head alone is
/// not enough: a below-head straggler changes `folded_count` without moving
/// `last_event_id`. Any other entry is dropped instead, so a count is never
/// written into a state it does not describe; the next pass rebuilds.
/// With `NOETL_CHAIN_CERT` off the map is empty (or not yet initialised), so
/// this does nothing.
fn note_snapshot_saved(execution_id: i64, version: i64, applied: i64) {
    let Some(m) = REBUILD_CACHE.get() else {
        return;
    };
    let Ok(mut m) = m.lock() else {
        return;
    };
    match m.get_mut(&execution_id) {
        Some(r) if r.last_event_id == version && r.folded_count == applied => {
            r.snapshot_version = version;
            r.snapshot_applied_count = applied;
        }
        Some(_) => {
            m.remove(&execution_id);
        }
        None => {}
    }
}

/// The orchestrator's per-drive state rebuild — **the hot refold**.
///
/// Wrapped by the chain-certificate skip (noetl/ai-meta#366): when the digest
/// proves the chain has not advanced since the last rebuild, the whole thing
/// (snapshot load, event query, fold) is skipped. Inert unless
/// `NOETL_CHAIN_CERT` is on.
///
/// ⚠ The precondition is checked on `last_event_id`, not on an event count:
/// `rebuild_state_uncached`'s snapshot branch applies only events after the
/// snapshot and so never learns the full chain length, while both branches
/// always return the head. A guard that cannot run on the branch the hot path
/// takes is not a guard.
async fn rebuild_state(
    pool: &crate::db::DbPool,
    result_store: &crate::services::result_store::ResultStoreService,
    execution_id: i64,
    keep_refs: bool,
) -> AppResult<RebuildResult> {
    crate::services::certified_fold::rebuild_or_skip(
        execution_id,
        rebuild_cache(),
        |r: &RebuildResult| r.last_event_id,
        || rebuild_state_uncached(pool, result_store, execution_id, keep_refs),
    )
    .await
}

/// Fold the events loaded after a snapshot onto it.
///
/// ⚠⚠ **noetl/ai-meta#335.** A snapshot at `version == 0` is the WAL-sourced
/// projection (`orch_snapshot::load_latest` has no watermark to give it), so
/// `event_id > 0` loaded EVERY event — including every event the snapshot was
/// already folded from. Applying them on top applies each one twice, and
/// `apply_event`'s dedup for `iterations_dispatched` cannot absorb that: its
/// command-id set is `#[serde(skip)]` (it must stay out of
/// `canonical_state_digest`), so it arrives EMPTY on a deserialised snapshot.
/// The count doubles against a `completed` that does not, and the
/// sequential-dispatch gate stops issuing iterations.
///
/// With every event in hand, folding them from scratch IS the snapshot's state —
/// the WAL path only serves a snapshot whose re-fold of these same events
/// matched — without the second application. Same query, same number of
/// `apply_event` calls; the base is just not reused.
///
/// A snapshot with a real watermark (`version > 0`) still folds forward. Its
/// straggler margin can re-apply a `command.issued` the snapshot already holds,
/// which is the same blind dedup over a ~30 s window; closing that needs the
/// dedup set to survive serialisation, which is a digest change and not this.
fn fold_after_snapshot(
    snapshot: crate::engine::state::WorkflowState,
    version: i64,
    events: &[noetl_orchestrate_core::event::Event],
) -> crate::engine::state::WorkflowState {
    if version == 0 {
        if let Some(ws) = crate::engine::state::WorkflowState::from_events(events) {
            return ws;
        }
    }
    let mut ws = snapshot;
    for e in events {
        ws.apply_event(e);
    }
    ws
}

async fn rebuild_state_uncached(
    pool: &crate::db::DbPool,
    result_store: &crate::services::result_store::ResultStoreService,
    execution_id: i64,
    keep_refs: bool,
) -> AppResult<RebuildResult> {
    use crate::services::orch_snapshot;
    // A snapshot from an older fold lacks records this one needs. Rebuild from
    // the log instead, as for a snapshot that no longer deserialises.
    let snapshot = orch_snapshot::load_latest(pool, result_store, execution_id)
        .await?
        .filter(|snap| !orch_snapshot::must_refold(snap.fold_version));
    match snapshot {
        Some(snap) => {
            // Events after the snapshot: newer by id, OR (straggler) below the
            // version watermark but emitted within the margin of the snapshot.
            //
            // noetl/server#652: the window query and the count of events the
            // fold reflects run in ONE `REPEATABLE READ READ ONLY` transaction,
            // so a straggler committing mid-rebuild cannot be counted without
            // being folded (two READ COMMITTED statements could). Hydration
            // talks to the result store, so it runs after the snapshot ends.
            let margin_floor =
                snap.updated_at - chrono::Duration::seconds(REBUILD_STRAGGLER_MARGIN_SECS);
            let mut tx = pool.begin().await?;
            sqlx::query(REBUILD_SNAPSHOT_TX_SQL)
                .execute(&mut *tx)
                .await?;
            let mut events_since = parse_event_rows(
                sqlx::query(&format!(
                    "{ORCH_EVENT_COLS} WHERE execution_id = $1 \
                       AND (event_id > $2 OR created_at > $3) ORDER BY event_id ASC"
                ))
                .bind(execution_id)
                .bind(snap.version)
                .bind(margin_floor)
                .fetch_all(&mut *tx)
                .await?,
            );
            // The window includes everything after the snapshot, so the highest
            // loaded id is the current head.
            let last_event_id = events_since
                .iter()
                .map(|e| e.event_id)
                .max()
                .unwrap_or(snap.version);
            let through_head = if needs_through_head_count(snap.version, events_since.len()) {
                Some(
                    sqlx::query_scalar::<_, i64>(COUNT_THROUGH_HEAD_SQL)
                        .bind(execution_id)
                        .bind(through_head_bound(snap.version, last_event_id))
                        .fetch_one(&mut *tx)
                        .await?,
                )
            } else {
                None
            };
            tx.commit().await?;
            hydrate_result_references(&mut events_since, result_store, keep_refs).await;
            let core: Vec<noetl_orchestrate_core::event::Event> =
                events_since.iter().map(Into::into).collect();
            let folded_count = snapshot_folded_count(snap.version, core.len(), through_head);
            let snapshot_applied_count =
                snapshot_base_count(snap.version, snap.applied_count, folded_count);
            let ws = fold_after_snapshot(snap.state, snap.version, &core);
            if let Some(reason) = ws.flow_fault() {
                // The snapshot may have been taken before a late row that the
                // window does not reach. The whole log settles it.
                warn!(
                    execution_id,
                    reason, "snapshot and newer events do not connect; folding the whole log"
                );
                return rebuild_state_from_log(pool, result_store, execution_id, keep_refs).await;
            }
            Ok(RebuildResult {
                state: ws,
                last_event_id,
                snapshot_version: snap.version,
                snapshot_applied_count,
                routing_meta: snap.routing_meta,
                folded_count,
            })
        }
        None => rebuild_state_from_log(pool, result_store, execution_id, keep_refs).await,
    }
}

/// Fold the whole event log of an execution.
async fn rebuild_state_from_log(
    pool: &crate::db::DbPool,
    result_store: &crate::services::result_store::ResultStoreService,
    execution_id: i64,
    keep_refs: bool,
) -> AppResult<RebuildResult> {
    let mut all_events = parse_event_rows(
        sqlx::query(&format!(
            "{ORCH_EVENT_COLS} WHERE execution_id = $1 ORDER BY event_id ASC"
        ))
        .bind(execution_id)
        .fetch_all(pool)
        .await?,
    );
    hydrate_result_references(&mut all_events, result_store, keep_refs).await;
    let state = crate::engine::state::WorkflowState::from_events(
        &all_events.iter().map(Into::into).collect::<Vec<_>>(),
    )
    .ok_or_else(|| AppError::Validation("No events found for execution".to_string()))?;
    let last_event_id = all_events.last().map(|e| e.event_id).unwrap_or(0);
    let routing_meta = all_events
        .iter()
        .find(|e| e.event_type == "playbook_started")
        .and_then(|e| e.meta.clone());
    Ok(RebuildResult {
        state,
        last_event_id,
        snapshot_version: 0,
        snapshot_applied_count: 0,
        routing_meta,
        folded_count: all_events.len() as i64,
    })
}

// ── Chain-walk state builder (RFC noetl/ai-meta#115 Phase 3) ─────────────────
//
// Reconstructs `WorkflowState` by following the one-level `prev_event_id` chain
// (Phase 2) from the in-memory chain head back to the genesis event, instead of
// the `event_scan` `rebuild_state` path's `WHERE execution_id = $1 …` scans.
// Each hop is a `(execution_id, event_id)` PK point-lookup (`fetch_chain_node`);
// the collected events are sorted by `event_id` and fed to the SAME
// `WorkflowState::from_events`, so the built state is equivalent to the
// event-scan build (parity by construction).  The whole thing is gated behind
// `NOETL_STATE_BUILD_MODE=chain_walk` and falls back to event-scan on any
// completeness doubt (cold head, missing node under materializer lag, a chain
// that doesn't reach the genesis), so correctness is never sacrificed.

/// One node fetched during a chain walk: the parsed `Event` plus its
/// `prev_event_id` link (the next hop backward; `None` at the chain root).
struct ChainNode {
    event: crate::db::models::Event,
    prev_event_id: Option<i64>,
}

/// Fetch a single chain node by its `(execution_id, event_id)` primary key — the
/// only query shape the walk issues.  This is a **point lookup on the PK**, never
/// a `WHERE execution_id`-only scan.  Returns `None` when the row isn't present
/// (e.g. the event was published but not yet materialized under the publish-only
/// gate, or a dangling link) so the caller can fall back rather than build a
/// partial state.
async fn fetch_chain_node(
    pool: &crate::db::DbPool,
    execution_id: i64,
    event_id: i64,
) -> AppResult<Option<ChainNode>> {
    use sqlx::Row;
    let row = sqlx::query(&format!(
        "{ORCH_EVENT_COLS_WITH_PREV} WHERE execution_id = $1 AND event_id = $2"
    ))
    .bind(execution_id)
    .bind(event_id)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    // Read the link before the row is consumed by `parse_event_rows`.
    let prev_event_id: Option<i64> = row.try_get("prev_event_id").ok().flatten();
    let event = parse_event_rows(vec![row])
        .into_iter()
        .next()
        .expect("one row in, one event out");
    Ok(Some(ChainNode {
        event,
        prev_event_id,
    }))
}

/// The genesis (first) event type of an execution — the chain root for a
/// complete chain.  `playbook_started` is emitted first by `execute` (before any
/// `command.issued`), and the event-scan `rebuild_state` already keys
/// `routing_meta` off it, so its presence in the collected set means the walk
/// reached the true start (not just a post-restart tail).
fn chain_has_genesis(events: &[crate::db::models::Event]) -> bool {
    events.iter().any(|e| e.event_type == "playbook_started")
}

/// A successful chain-walk build: the same [`RebuildResult`] the event-scan path
/// produces, plus the per-trigger drive inputs the caller would otherwise read
/// off the event-scan window (`trigger_event_type`, `latest_ts`) and the count of
/// events the walk collected.
struct ChainWalkBuild {
    result: RebuildResult,
    collected: usize,
    trigger_event_type: String,
    latest_ts: Option<chrono::DateTime<chrono::Utc>>,
}

/// Build `WorkflowState` for `execution_id` by walking the `prev_event_id` chain
/// head→root (RFC #115 Phase 3).  Returns `None` (caller falls back to
/// event-scan) when the chain can't be trusted to be complete:
/// - the chain head is unknown (cold cache / restart / handled on another
///   replica) — `fallback_cold_head`;
/// - a walked node isn't present yet (materializer lag under the gate, dangling
///   link) — `fallback_node_missing`;
/// - the collected chain doesn't contain the genesis `playbook_started`
///   (restart-spanning tail) — `fallback_non_genesis`;
/// - the walk collected nothing — `fallback_empty`.
///
/// On success the collected events are sorted by `event_id` (the same order the
/// event-scan path applies them) and handed to the SAME `from_events`, so the
/// built state matches the event-scan build for the same execution.
async fn rebuild_state_chain_walk(
    state: &AppState,
    pool: &crate::db::DbPool,
    result_store: &crate::services::result_store::ResultStoreService,
    execution_id: i64,
    trigger_event_id: i64,
    keep_refs: bool,
) -> AppResult<Option<ChainWalkBuild>> {
    // Head from the in-memory watermark — no DB read.  Cold slot → fall back.
    let Some(head) = state.chain_heads.head(execution_id).await else {
        crate::metrics::record_state_build("chain_walk", "fallback_cold_head");
        debug!(
            execution_id,
            "chain walk: cold head, falling back to event scan"
        );
        return Ok(None);
    };

    // Walk backward head→root by PK lookup, collecting nodes.  Bounded so a
    // corrupt cycle can't spin (real chains are at most a few thousand events).
    const MAX_WALK: usize = 5_000_000;
    let mut events: Vec<crate::db::models::Event> = Vec::new();
    let mut cursor = Some(head);
    let mut guard = 0usize;
    while let Some(eid) = cursor {
        guard += 1;
        if guard > MAX_WALK {
            warn!(
                execution_id,
                head, "chain walk exceeded bound; falling back to event scan"
            );
            crate::metrics::record_state_build("chain_walk", "fallback_node_missing");
            return Ok(None);
        }
        let Some(node) = fetch_chain_node(pool, execution_id, eid).await? else {
            // Not yet present (materializer lag) or a dangling link: can't build
            // a complete state — fall back this trigger; the next trigger retries
            // once the node materializes.
            crate::metrics::record_state_build("chain_walk", "fallback_node_missing");
            debug!(
                execution_id,
                missing_event_id = eid,
                "chain walk: node not present (lag/dangling), falling back to event scan"
            );
            return Ok(None);
        };
        cursor = node.prev_event_id;
        events.push(node.event);
    }

    if events.is_empty() {
        crate::metrics::record_state_build("chain_walk", "fallback_empty");
        return Ok(None);
    }
    // Completeness guard: the walk must have reached the genesis event.  Without
    // it the in-memory head only covered a post-restart tail and the built state
    // would miss earlier events.
    if !chain_has_genesis(&events) {
        crate::metrics::record_state_build("chain_walk", "fallback_non_genesis");
        debug!(
            execution_id,
            collected = events.len(),
            "chain walk: root is not the genesis (restart-spanning tail), falling back"
        );
        return Ok(None);
    }

    // Apply in the SAME order the event-scan path uses (`event_id ASC`): the walk
    // collected head→root (descending), so sort ascending → from_events sees the
    // identical sequence → identical state.
    events.sort_by_key(|e| e.event_id);
    crate::metrics::record_state_build_chain_hops(events.len());
    hydrate_result_references(&mut events, result_store, keep_refs).await;

    let ws = crate::engine::state::WorkflowState::from_events(
        &events.iter().map(Into::into).collect::<Vec<_>>(),
    )
    .ok_or_else(|| AppError::Validation("chain walk: from_events produced no state".to_string()))?;
    let last_event_id = events.iter().map(|e| e.event_id).max().unwrap_or(head);
    let routing_meta = events
        .iter()
        .find(|e| e.event_type == "playbook_started")
        .and_then(|e| e.meta.clone());
    let trigger_event_type = events
        .iter()
        .find(|e| e.event_id == trigger_event_id)
        .map(|e| e.event_type.clone())
        .unwrap_or_else(|| "command.completed".to_string());
    let latest_ts = events.iter().map(|e| e.created_at).max();

    crate::metrics::record_state_build("chain_walk", "ok");
    Ok(Some(ChainWalkBuild {
        result: RebuildResult {
            state: ws,
            last_event_id,
            snapshot_version: 0,
            snapshot_applied_count: 0,
            routing_meta,
            folded_count: events.len() as i64,
        },
        collected: events.len(),
        trigger_event_type,
        latest_ts,
    }))
}

/// Run the shadow parity check inside ONE `REPEATABLE READ` transaction so both
/// the chain walk and the bounded event scan observe a single consistent MVCC
/// snapshot of `noetl.event` (RFC #115 Phase 3 parity proof).  This removes the
/// race against concurrent materialization — under the publish-only gate the
/// chain head runs ahead of the materialized table and worker/server `event_id`s
/// interleave, so two un-isolated reads can legitimately see different sets even
/// for an identical execution.  Inside one snapshot the two builds collect the
/// SAME events; any remaining difference is a real builder bug (logged by
/// [`parity_check_states`] with the differing state keys).
///
/// Falls through (records nothing) when the chain head is cold or a chain node
/// isn't present in the snapshot — those are the same conditions the live builder
/// falls back on, not parity failures.
async fn run_parity_check(
    state: &AppState,
    pool: &crate::db::DbPool,
    result_store: &crate::services::result_store::ResultStoreService,
    execution_id: i64,
    keep_refs: bool,
) -> AppResult<()> {
    use sqlx::Row;
    let Some(head) = state.chain_heads.head(execution_id).await else {
        return Ok(());
    };
    let mut conn = pool.acquire().await?;
    sqlx::query("BEGIN ISOLATION LEVEL REPEATABLE READ")
        .execute(&mut *conn)
        .await?;

    // (1) Walk the chain head→root on the snapshot, collecting nodes by PK.
    let mut walk_events: Vec<crate::db::models::Event> = Vec::new();
    let mut cursor = Some(head);
    let mut complete = true;
    while let Some(eid) = cursor {
        let row = sqlx::query(&format!(
            "{ORCH_EVENT_COLS_WITH_PREV} WHERE execution_id = $1 AND event_id = $2"
        ))
        .bind(execution_id)
        .bind(eid)
        .fetch_optional(&mut *conn)
        .await?;
        let Some(row) = row else {
            complete = false;
            break;
        };
        let prev: Option<i64> = row.try_get("prev_event_id").ok().flatten();
        let ev = parse_event_rows(vec![row])
            .into_iter()
            .next()
            .expect("one row");
        cursor = prev;
        walk_events.push(ev);
    }

    // (2) Bounded scan of the same snapshot up to the walk's head.
    let max_id = walk_events.iter().map(|e| e.event_id).max();
    let scan_rows = if let Some(max_id) = max_id {
        sqlx::query(&format!(
            "{ORCH_EVENT_COLS} WHERE execution_id = $1 AND event_id <= $2 ORDER BY event_id ASC"
        ))
        .bind(execution_id)
        .bind(max_id)
        .fetch_all(&mut *conn)
        .await?
    } else {
        Vec::new()
    };
    // Read-only — end the snapshot.
    let _ = sqlx::query("COMMIT").execute(&mut *conn).await;
    drop(conn);

    // Skip non-parity cases: cold/missing chain or no genesis (the live builder
    // would fall back here too).
    if !complete || walk_events.is_empty() || !chain_has_genesis(&walk_events) {
        return Ok(());
    }
    let mut scan_events = parse_event_rows(scan_rows);
    if scan_events.is_empty() {
        return Ok(());
    }

    // Build both states off the consistent snapshot, applying in event_id order.
    walk_events.sort_by_key(|e| e.event_id);
    hydrate_result_references(&mut walk_events, result_store, keep_refs).await;
    hydrate_result_references(&mut scan_events, result_store, keep_refs).await;
    let cw = crate::engine::state::WorkflowState::from_events(
        &walk_events.iter().map(Into::into).collect::<Vec<_>>(),
    );
    let es = crate::engine::state::WorkflowState::from_events(
        &scan_events.iter().map(Into::into).collect::<Vec<_>>(),
    );
    if let (Some(es), Some(cw)) = (es, cw) {
        parity_check_states(execution_id, &es, &cw);
    }
    Ok(())
}

/// Wall-clock fields on `WorkflowState` / `StepInfo` that are populated from the
/// event's `created_at`.  `parse_event_rows` reads the deployed tz-less column as
/// UTC, and falls back to `Utc::now()` only when it decodes as neither timestamp
/// type (see [`created_at_from_row`]); in that case these timestamps **vary
/// across reconstructions** in BOTH build paths.  They are not part of the logical
/// state that drives decisions, so the parity comparison excludes them — what's
/// being proven is that the chain-walk and event-scan builds produce the same
/// *decision-relevant* state, not the same build-time clock reads.
const NONDETERMINISTIC_STATE_KEYS: &[&str] = &["started_at", "completed_at", "entered_at"];

/// Canonicalize a JSON value for order-insensitive structural comparison: drop
/// the non-deterministic wall-clock keys ([`NONDETERMINISTIC_STATE_KEYS`]),
/// recurse into objects, and **sort every array** by its element's canonical
/// string form.  `WorkflowState` carries `HashSet` fields (`cursor_completed`,
/// `iteration_command_ids`) that serialize to JSON arrays in arbitrary order, so
/// a raw `serde_json::Value` array comparison would flag two logically-identical
/// states as different.  Sorting is sound for this parity check: both builds
/// apply events in the same `event_id` order, so any genuinely-ordered array is
/// already element-equal between them (sorting is a no-op); only the set-backed
/// arrays need reordering.  A real difference (different elements / lengths /
/// keys) still survives the sort.
fn canonicalize_state_json(v: &serde_json::Value) -> serde_json::Value {
    match v {
        serde_json::Value::Array(a) => {
            let mut items: Vec<serde_json::Value> = a.iter().map(canonicalize_state_json).collect();
            items.sort_by_key(|v| v.to_string());
            serde_json::Value::Array(items)
        }
        serde_json::Value::Object(o) => serde_json::Value::Object(
            o.iter()
                .filter(|(k, _)| !NONDETERMINISTIC_STATE_KEYS.contains(&k.as_str()))
                .map(|(k, val)| (k.clone(), canonicalize_state_json(val)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Shadow parity check (RFC #115 Phase 3): compare an event-scan-built state with
/// a chain-walk-built state for the same execution.  Equality is **structural**
/// via canonicalized `serde_json::Value` (order-insensitive for the state's maps
/// AND its `HashSet`-backed arrays).  Records
/// `noetl_state_build_parity_total{match|mismatch}` and, on mismatch, logs a WARN
/// naming the differing top-level state keys (with `execution_id`).
/// Observation-only — the drive uses the configured `state_build_mode` result, so
/// a parity bug can never change drive behavior.
fn parity_check_states(
    execution_id: i64,
    event_scan: &crate::engine::state::WorkflowState,
    chain_walk: &crate::engine::state::WorkflowState,
) {
    let a = serde_json::to_value(event_scan).map(|v| canonicalize_state_json(&v));
    let b = serde_json::to_value(chain_walk).map(|v| canonicalize_state_json(&v));
    match (a, b) {
        (Ok(a), Ok(b)) if a == b => {
            crate::metrics::record_state_build_parity("match");
            debug!(
                execution_id,
                "state-build parity OK (chain-walk == event-scan)"
            );
        }
        (Ok(a), Ok(b)) => {
            crate::metrics::record_state_build_parity("mismatch");
            // Name the differing top-level keys so a mismatch is actionable.
            let diff_keys: Vec<String> = match (&a, &b) {
                (serde_json::Value::Object(ma), serde_json::Value::Object(mb)) => {
                    let mut keys: Vec<String> = ma
                        .keys()
                        .chain(mb.keys())
                        .filter(|k| ma.get(*k) != mb.get(*k))
                        .cloned()
                        .collect();
                    keys.sort();
                    keys.dedup();
                    keys
                }
                _ => vec!["<root>".to_string()],
            };
            warn!(
                execution_id,
                diff_keys = %diff_keys.join(","),
                "state-build parity MISMATCH: chain-walk state != event-scan state"
            );
        }
        _ => {
            crate::metrics::record_state_build_parity("mismatch");
            warn!(
                execution_id,
                "state-build parity: a state failed to serialize"
            );
        }
    }
}

/// Outcome of advancing one execution's projection snapshot.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SnapshotAdvance {
    pub execution_id: i64,
    /// Snapshot version after the advance (the highest `event_id` folded).
    pub version: i64,
    /// Events folded into the saved snapshot (the execution's event count).
    pub events: i64,
}

/// Advance one execution's `projection_snapshot` from the event log — the
/// CQRS read-model write the `system/projector` playbook drives
/// (noetl/ai-meta#103 phase 2b) via `POST /api/internal/projection/advance`.
///
/// This is the orchestrator's snapshot-write half **without** command dispatch:
/// load the latest snapshot + apply events-since (the bounded [`rebuild_state`]
/// path) and re-save it.  Reuses the block-b machinery verbatim, so the snapshot
/// the projector writes is byte-for-byte what the orchestrator would have written
/// itself — the orchestrator just stops doing so when
/// `projector_owns_snapshot` is set, and reads this instead.
///
/// Idempotent: [`orch_snapshot::save`] is a monotonic upsert, so re-advancing
/// an execution (a redelivered stream batch) is a no-op or a forward move.
pub(crate) async fn advance_snapshot(
    state: &AppState,
    execution_id: i64,
) -> AppResult<SnapshotAdvance> {
    let pool = state.pools.pool_for(execution_id);
    let result_store = crate::services::result_store::ResultStoreService::new(
        pool.clone(),
        state.snowflake.clone(),
    );
    let r = rebuild_state(
        pool,
        &result_store,
        execution_id,
        state.config.refs_in_state,
    )
    .await?;
    // noetl/server#652: the rebuild's own exact count, read in the same
    // database snapshot as its events. A second query here, however bounded,
    // could count a straggler that committed after the fold.
    let count = r.folded_count;
    crate::services::orch_snapshot::save(
        pool,
        execution_id,
        r.last_event_id,
        count,
        r.routing_meta.as_ref(),
        &r.state,
    )
    .await?;
    // Reached only on a successful save (`?` above): keep a reusable cached
    // rebuild's interval base in step with the row just written.
    note_snapshot_saved(execution_id, r.last_event_id, count);
    Ok(SnapshotAdvance {
        execution_id,
        version: r.last_event_id,
        events: count,
    })
}

/// Trigger orchestrator for workflow progression.
///
/// Phase D Round 2 of noetl/ai-meta#49 — wires the previously-
/// stubbed orchestrator to the real
/// [`crate::engine::WorkflowOrchestrator::evaluate_state`] pipeline.
///
/// Pipeline:
///
/// 1. Off-server drive with a warm execution descriptor whose
///    `catalog_id` is nonzero and passes `should_publish`
///    (publishing on, EHDB event writers configured, not a
///    `system/` playbook): dispatch `system/orchestrate` to a
///    worker, which builds the state, without reading
///    `noetl.event` here.  Otherwise bring the cached
///    [`crate::engine::WorkflowState`] up to date: normally by
///    applying only newer events, or by a rebuild when it is cold
///    or inconsistent (or on every trigger in chain-walk mode).
/// 2. Resolve `catalog_id` from the descriptor or the cached
///    state, load the playbook YAML, parse to
///    [`crate::playbook::types::Playbook`].
/// 3. With the worker-driven drive on, a worker evaluates and
///    steps 4-6 run when its result comes back.  Otherwise call
///    `evaluate_state` here with the trigger event's type
///    (`command.completed` if that event was already folded in).
/// 4. For each [`crate::engine::orchestrator::EventToEmit`]
///    returned (e.g. `step.enter` rows
///    for the next step), write it through the `emit_event`
///    chokepoint, or, when `NOETL_EVENT_PUBLISH_BATCH` fuses the
///    writes, collect it to be written ahead of the
///    `command.issued` rows through `emit_events` in
///    `persist_engine_commands_batch` (step 5).  Either way it is
///    published to EHDB when `should_publish` is true, otherwise
///    INSERTed into `noetl.event`.
/// 5. Pass the returned [`crate::engine::commands::Command`]s to
///    [`crate::handlers::execute::persist_engine_commands_batch`],
///    which looks up each matching
///    [`crate::playbook::types::Step`] in the playbook, writes
///    the `command.issued` events the same way, INSERTs the
///    `noetl.command` rows, and publishes the command-bus
///    notifications (a successful local-drive handoff skips its
///    notification).  Row content matches the single-command path
///    `/api/execute` uses, so the wire format stays consistent.
/// 6. If `result.should_complete` is set, emit a final
///    `playbook.completed` or `playbook.failed` event so
///    downstream consumers can observe terminal state.
///
/// `trigger_event_id` is the `event_id` of the event that
/// triggered this evaluation pass (usually the `command.completed`
/// row).  It's used as the `parent_event_id` for newly-inserted
/// events so the event log forms a proper causal chain.
pub(crate) async fn trigger_orchestrator(
    state: &AppState,
    execution_id: i64,
    trigger_event_id: i64,
) -> AppResult<i32> {
    // noetl/ai-meta#558: the worker that produced this completion is driving it
    // (or has). Only event-specific triggers are suppressed; the reconcile
    // poller (`trigger_orchestrator_inner` with `i64::MAX`) is untouched and
    // stays the safety net for a worker that dies mid-drive.
    if state.config.server_advance_api
        && state.local_drive.suppresses(
            trigger_event_id,
            std::time::Duration::from_millis(state.config.local_drive_claim_ttl_ms),
        )
    {
        crate::metrics::record_orchestrate_drive("local_drive_suppressed");
        debug!(
            execution_id,
            trigger_event_id, "trigger suppressed: the completing worker drives this step"
        );
        return Ok(0);
    }
    trigger_orchestrator_inner(state, execution_id, trigger_event_id, false).await
}

/// Request header a worker sets on its `command.completed` when it will drive
/// the next step itself (noetl/ai-meta#558).
/// Request-body cap for the execution routes (`/api/events`, `/api/events/seq`,
/// `/api/events/batch`, `/api/execute`, `/api/executions/{id}/advance`).
///
/// adiona/frontend#122: these routes inherited axum's 2 MB default. The worker
/// keeps the `__orchestrate__` drive result inline by design (worker
/// `executor/command.rs`, noetl/ai-meta#154/#155 — offloading it wedged runs), and
/// that result carries the accumulated context base64-encoded, so it is several
/// times the size of the largest step result in it. A parked playbook step whose
/// child returned ~300 KB+ (Duffel offers ~1.2 MB, HotelBeds hotels ~0.8 MB)
/// produced a drive `call.done` over 2 MB; the server answered 413, the worker
/// retried three times and gave up, the in-flight guard expired and re-drove, and
/// the execution stayed RUNNING forever. Match the 64 MB cap the result-store and
/// object-store routes already use for the same payloads.
pub const EXECUTION_ROUTES_BODY_LIMIT_BYTES: usize = 64 * 1024 * 1024;

pub const LOCAL_DRIVE_HEADER: &str = "x-noetl-local-drive";

/// Background reconcile poller (noetl/ai-meta#101 block b — small-tier
/// resilience).  Guarantees the orchestrator never permanently stalls.
///
/// The hot path advances state incrementally and only does the (O(events))
/// consistency `COUNT` on a throttle, so a non-triggering straggler that lands
/// in a throttle gap can leave a cursor unable to fan out — and once the cursor
/// stops, no further `command.completed` events arrive, so there is no trigger
/// to retry on.  On a constrained backend (e.g. a small Cloud SQL tier behind
/// PgBouncer, where DB latency widens the gap) this is exactly the deadlock that
/// stopped a 10×1000 run.
///
/// This task periodically force-reconciles every cached (non-terminal)
/// execution: a fresh `COUNT` + bounded rebuild folds in any missed straggler
/// and re-evaluates, so processing always resumes — slow under backpressure is
/// fine; stopping is not.  Cost is bounded: one cheap rebuild per active
/// execution per tick.
/// What the reconcile poller should do with an execution it has just polled
/// (noetl/ai-meta#315).
///
/// Returns `(new_noop_count, give_up)`.
///
/// Pure and separate from the poller so the cap can be tested exhaustively —
/// the loop itself needs an `AppState`, a database and a worker pool, so a test
/// that exercised it end-to-end would be testing everything except this.
pub(crate) fn reconcile_decision(advanced: bool, noops_before: u32, cap: u32) -> (u32, bool) {
    if advanced {
        // Any progress at all resets the budget. The cap is for executions that
        // cannot advance, not for slow ones.
        return (0, false);
    }
    let n = noops_before.saturating_add(1);
    // `cap == 0` disables the cap entirely: re-drive forever, which is the
    // pre-fix behaviour and the negative control the tests need.
    (n, cap != 0 && n >= cap)
}

/// Has a no-progress streak lasted long enough, in WALL-CLOCK time, to give up?
/// (noetl/ai-meta#315.)
///
/// [`reconcile_decision`] caps POLLS, which equals the intended time only while
/// a tick takes `interval`. The poller awaits every drive in series, so a slow
/// drive stretches every tick — prod measured ~299 s against a designed 8 s,
/// turning "225 polls ≈ 30 min" into ~18.7 h. This caps the same budget in time:
/// `cap × interval`, i.e. what the poll cap was sized to mean.
///
/// At least [`MIN_POLLS_BEFORE_TIMED_GIVE_UP`] polls are required as well, so a
/// single pathological tick cannot give up on an execution polled only once.
/// `cap == 0` still disables the cap entirely.
pub(crate) fn reconcile_give_up_by_time(
    cap: u32,
    noops: u32,
    quiet_for: std::time::Duration,
    interval: std::time::Duration,
) -> bool {
    cap != 0 && noops >= MIN_POLLS_BEFORE_TIMED_GIVE_UP && quiet_for >= interval.saturating_mul(cap)
}

pub(crate) const MIN_POLLS_BEFORE_TIMED_GIVE_UP: u32 = 3;

/// The poller's designed tick. The time cap is sized from it.
pub(crate) const RECONCILE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(8);

/// Does the in-flight guard still hold, or has it expired? — noetl/server#447.
///
/// ⚠⚠ The guard has exactly one clear path — on apply — and before this it had
/// **no timeout**. A drive that was dispatched and never applied therefore
/// stranded its execution *permanently*: the event log looked clean, no error
/// was raised, and the execution simply never advanced. Reproduced in kind, and
/// it never recovered.
///
/// ⚠ This is a deliberate trade, not a free fix. Expiring the guard admits the
/// possibility of a **duplicate drive** — the thing the guard exists to prevent.
/// That is the right trade because the two failures are not comparable: a
/// duplicate drive issues commands that are idempotent by execution+step id and
/// costs some wasted work, while a leaked guard is an execution that never
/// finishes and that nothing reports.
///
/// ⚠ A guard with **no timestamp** is treated as EXPIRED. That state should be
/// unreachable since noetl/server#448 stamps every set site, but if it ever
/// occurs it is precisely the unbounded case being eliminated: a guard whose age
/// cannot be known is one that can never be shown to be stale. It is counted
/// separately so the impossible case is visible rather than silent.
pub(crate) fn in_flight_guard_holds(cache: &crate::state::ExecOrchState) -> bool {
    if !cache.orchestrate_in_flight {
        return false;
    }
    match cache.orchestrate_in_flight_since {
        Some(since) => since.elapsed() < IN_FLIGHT_STALE_AFTER,
        None => false,
    }
}

/// Release an expired guard and record why, so the expiry is never silent.
pub(crate) fn expire_in_flight_guard(cache: &mut crate::state::ExecOrchState, execution_id: i64) {
    let age = cache
        .orchestrate_in_flight_since
        .map(|t| t.elapsed().as_secs())
        .unwrap_or(0);
    let reason = if cache.orchestrate_in_flight_since.is_some() {
        "expired"
    } else {
        "expired_no_timestamp"
    };
    crate::metrics::record_orchestrate_drive(reason);
    warn!(
        execution_id,
        age_seconds = age,
        reason,
        "orchestrate in-flight guard EXPIRED and was released; the drive it \
         represented was dispatched and never applied, and without this the \
         execution would never advance again (noetl/server#447)"
    );
    cache.orchestrate_in_flight = false;
    cache.orchestrate_in_flight_since = None;
}

/// A guard held this long is reported as stale and no longer holds
/// ([`in_flight_guard_holds`]) — noetl/server#447.
///
/// Five reconcile intervals. A healthy drive is dispatched and applied within
/// one worker hop; anything still held after five polls has missed every chance
/// a working system would have taken. Deliberately generous: erring long only
/// delays the report and the recovery, while erring short risks a duplicate
/// drive.
pub(crate) const IN_FLIGHT_STALE_AFTER: std::time::Duration = std::time::Duration::from_secs(40);

/// Classify held-guard ages into `(held, stale, oldest_seconds)`.
///
/// Pure, so the arithmetic is testable without a cache or a clock.
pub(crate) fn classify_in_flight(
    ages: &[std::time::Duration],
    stale_after: std::time::Duration,
) -> (i64, i64, i64) {
    let held = ages.len() as i64;
    let stale = ages.iter().filter(|a| **a >= stale_after).count() as i64;
    let oldest = ages.iter().max().map(|d| d.as_secs() as i64).unwrap_or(0);
    (held, stale, oldest)
}

/// Sample how long each cached execution has held the in-flight guard.
///
/// ⚠ Observation only: this takes each slot's lock briefly and reads two fields.
/// It never clears a guard, never dispatches, and never skips — releasing a
/// stale guard would be a semantics change (noetl/server#447 options 1 and 2)
/// and is not done here.
async fn sample_in_flight_ages(state: &AppState) -> Vec<(i64, std::time::Duration)> {
    let now = std::time::Instant::now();
    let mut out = Vec::new();
    for execution_id in state.orch_cache.active_executions() {
        let slot = state.orch_cache.entry(execution_id);
        let cache = slot.lock().await;
        if cache.orchestrate_in_flight {
            let age = cache
                .orchestrate_in_flight_since
                .map(|t| now.saturating_duration_since(t))
                .unwrap_or_default();
            out.push((execution_id, age));
        }
    }
    out
}

pub fn spawn_orchestrator_reconciler(state: AppState) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(RECONCILE_INTERVAL).await;

            // noetl/server#447 — publish the guard population before driving, so
            // a leak is visible even while the poller is being skipped for every
            // stranded execution. Reporting only; nothing below acts on it.
            let samples = sample_in_flight_ages(&state).await;
            let ages: Vec<std::time::Duration> = samples.iter().map(|(_, a)| *a).collect();
            let (held, stale, oldest) = classify_in_flight(&ages, IN_FLIGHT_STALE_AFTER);
            crate::metrics::record_orchestrate_in_flight(held, stale, oldest);
            if stale > 0 {
                let stuck: Vec<i64> = samples
                    .iter()
                    .filter(|(_, a)| *a >= IN_FLIGHT_STALE_AFTER)
                    .map(|(id, _)| *id)
                    .take(10)
                    .collect();
                warn!(
                    stale,
                    held,
                    oldest_seconds = oldest,
                    executions = ?stuck,
                    "orchestrate in-flight guard held past the stale threshold; \
                     these executions cannot advance until it clears and nothing \
                     clears it but an applied drive (noetl/server#447)"
                );
            }

            for execution_id in state.orch_cache.active_executions() {
                // Execution-affinity (RFC noetl/ai-meta#116): only the owner
                // replica drives an execution.  Under affinity the orch_cache on a
                // replica holds only owned executions anyway (events are forwarded
                // to the owner), but guard explicitly so a transiently-cached
                // non-owned execution (e.g. one seeded here before forwarding) is
                // never driven from two replicas' pollers.
                if state.affinity.active() && !state.affinity.owns(execution_id) {
                    continue;
                }
                // `i64::MAX` as the trigger id keeps the immediate-straggler
                // shortcut from firing on an already-applied event.
                let advanced = match trigger_orchestrator_inner(
                    &state,
                    execution_id,
                    i64::MAX,
                    true,
                )
                .await
                {
                    Ok(n) if n > 0 => {
                        info!(
                            execution_id,
                            commands = n,
                            "reconcile poller advanced a stuck execution"
                        );
                        true
                    }
                    Ok(_) => false,
                    Err(e) => {
                        warn!(execution_id, %e, "reconcile poller: orchestrator trigger failed");
                        false
                    }
                };

                // noetl/ai-meta#315 — bound the re-driving.
                //
                // `dispatch_offserver_stateless_drive` documents an incomplete WAL
                // chain as "a benign no-op that the reconcile poller re-drives once
                // the drain catches up — so progress is guaranteed". That holds only
                // while the missing events are still COMING. When they never will —
                // a truncated log, an event write that failed permanently, planned
                // log retention — the no-op is re-driven every 8s forever, because
                // `evict` runs only on a terminal event. On 2026-09-01 that was 53
                // executions pinning the system pool at lag 78-86 and taking a burst
                // from p50 199ms to 1997ms with 23 of 60 requests timing out.
                //
                // Giving up is deliberately NOT destructive: it drops a cache entry,
                // emits nothing, and self-heals — a later real event calls
                // `orch_cache.entry`, which recreates the slot and resumes driving.
                // Terminating the execution is a different job, owned by
                // `nonconvergence_sweep`, on a 24h grace and default-off.
                let cap = state.config.reconcile_max_noops;
                // ⚠⚠ The budget is read from and written to `drive_tombstones`,
                // NOT the orch_cache slot. It used to live in the slot
                // (`ExecOrchState::consecutive_reconcile_noops`), and there are
                // SIX `orch_cache.evict` sites — every one reset it to zero, so
                // it could never reach the cap and the give-up never fired.
                //
                // Measured in prod 2026-09-24, 47 minutes after shipping the
                // tombstone that hangs off give-up: giveup=0, tombstone=0, and
                // offserver_retry 473 -> 787 (~21/min, unchanged). The cap was
                // due at ~05:42 and did not fire. Moving the RECORD of a give-up
                // out of the slot was necessary but insufficient while the
                // BUDGET that triggers it still lived inside.
                // ⚠ The chain read is awaited HERE, outside the decision
                // block. `block_on` inside it would park a runtime worker on
                // I/O for every execution on every tick.
                let chain_action = match state.chain_source.as_ref() {
                    Some(src) => {
                        let before = state.drive_tombstones.noops(execution_id);
                        crate::chain_advance::poller_action(src.as_ref(), execution_id, before)
                            .await
                    }
                    None => None,
                };

                let (noops, give_up) = {
                    let before = state.drive_tombstones.noops(execution_id);

                    // noetl/ai-meta chain-advance: when NOETL_CHAIN_ADVANCE is
                    // on and a chain source can supply this execution's chain,
                    // the decision comes from FOLLOWING the chain rather than
                    // from a boolean derived from a command count.
                    //
                    // ⭐ The behavioural difference that matters: a
                    // `BlockedAtGap` leaves the budget UNCHANGED. It is not a
                    // no-op to be retried, it is a wait on a named key — so it
                    // spends no budget and can never reach the cap.
                    //
                    // With the flag off, or with no chain source configured,
                    // this is `None` and the existing path runs untouched.
                    match chain_action {
                        Some(action) => {
                            if let Some(ref key) = action.waiting_on {
                                info!(
                                    execution_id,
                                    missing_event_id = %key,
                                    decision = action.decision,
                                    "chain-advance: execution is BLOCKED AT A NAMED KEY, not                                      re-driven — the budget is untouched and no cap applies"
                                );
                            }
                            if action.terminal {
                                info!(
                                    execution_id,
                                    decision = action.decision,
                                    "chain-advance: execution is terminal; stop polling"
                                );
                                state.orch_cache.evict(execution_id);
                            }
                            state.drive_tombstones.set_noops(execution_id, action.noops);
                            (action.noops, action.give_up)
                        }
                        None => {
                            let (n, give_up) = reconcile_decision(advanced, before, cap);
                            state.drive_tombstones.set_noops(execution_id, n);
                            let quiet = state
                                .drive_tombstones
                                .quiet_for(execution_id)
                                .unwrap_or_default();
                            let by_time =
                                reconcile_give_up_by_time(cap, n, quiet, RECONCILE_INTERVAL);
                            (n, give_up || by_time)
                        }
                    }
                };
                if give_up {
                    warn!(
                        execution_id,
                        polls = noops,
                        quiet_seconds = state
                            .drive_tombstones
                            .quiet_for(execution_id)
                            .map_or(0, |d| d.as_secs()),
                        "reconcile poller: giving up — this execution has not advanced for \
                         NOETL_RECONCILE_MAX_NOOPS consecutive polls (or that many polls' \
                         worth of wall-clock time), so re-driving it is \
                         only costing system-pool capacity. It stays non-terminal; a later \
                         real event resumes it (noetl/ai-meta#315)"
                    );
                    crate::metrics::record_reconcile_giveup("max_noops");
                    // ⚠⚠ Record the give-up BEFORE evicting. `consecutive_reconcile_noops`
                    // used to live IN the slot being evicted, so without this the
                    // next `orch_cache.entry` recreated it at zero and the budget
                    // restarted — a sawtooth, not a halt. That is why prod showed
                    // 0.17 give-ups/min against 15.9 retries/min, and why 32 of 43
                    // executions were still being re-driven 14 hours later.
                    state
                        .drive_tombstones
                        .mark(execution_id, crate::state::TombstoneReason::GaveUp);
                    state.orch_cache.evict(execution_id);
                }
            }
        }
    });
}

/// Stateless off-server drive dispatch (RFC #115 Phase 4 remainder,
/// noetl/ai-meta#107 step 2).  Routes a `system/orchestrate` command to the
/// worker pool WITHOUT the server building `WorkflowState` — the worker
/// constructs state from the `noetl_events` WAL spine (the wasm `run` /
/// from_events entry).  The server performs ZERO `noetl.event` reads here:
///
/// - `catalog_id` + `routing` come from the execute-time descriptor.
/// - `expected_head` (the staleness-guard watermark) comes from the in-memory
///   [`crate::state::ChainHeads`] — the highest event the server has emitted for
///   this execution — not from a counted/scanned state.
/// - terminal detection comes from the descriptor's `terminal` flag, stamped at
///   the emit chokepoint (cancel / finalize / playbook completed|failed).
/// - the worker resolves `trigger_event_type` off its WAL index from
///   `trigger_event_id` (no server-side event read to classify the trigger).
///
/// No server-built `state` rides the command (the warm path ships none); an
/// incomplete WAL chain on the worker after its bounded retry is a benign no-op
/// that the reconcile poller re-drives once the drain catches up — so progress is
/// guaranteed and no partial state is ever built.  Loading the playbook YAML by
/// `catalog_id` from `noetl.catalog` is a PK lookup on the cluster catalog table,
/// NOT a `noetl.event` read.
async fn dispatch_offserver_stateless_drive(
    state: &AppState,
    execution_id: i64,
    trigger_event_id: i64,
    desc: &crate::state::ExecDescriptor,
) -> AppResult<i32> {
    // ⚠⚠ Tombstone guard (noetl/ai-meta#315) — checked BEFORE the descriptor,
    // because the descriptor is exactly what eviction destroys.
    //
    // A poller tick passes `i64::MAX` as the trigger id; a real event passes a
    // real one. That existing distinction is the self-heal the give-up comment
    // always promised: a real event clears the tombstone and the execution
    // resumes, while a poller tick cannot resurrect it.
    if trigger_event_id == i64::MAX {
        if let Some(reason) = state.drive_tombstones.get(execution_id) {
            crate::metrics::record_orchestrate_drive(match reason {
                crate::state::TombstoneReason::Terminal => "tombstone_terminal_skip",
                crate::state::TombstoneReason::GaveUp => "tombstone_gaveup_skip",
            });
            debug!(
                execution_id,
                ?reason,
                "stateless drive: tombstoned; not re-driving (noetl/ai-meta#315)"
            );
            return Ok(0);
        }
    } else if state.drive_tombstones.clear(execution_id) {
        debug!(
            execution_id,
            "stateless drive: a real event cleared the tombstone; resuming"
        );
    }

    // Terminal guard — no event read.  A cancel/finalize/completion already
    // stamped the descriptor; stop re-dispatching and free the in-memory state.
    if desc.terminal {
        // ⚠ Record it BEFORE evicting, or the eviction below destroys the only
        // record that this execution is terminal — the original defect.
        state
            .drive_tombstones
            .mark(execution_id, crate::state::TombstoneReason::Terminal);
        state.exec_descriptors.evict(execution_id).await;
        state.orch_cache.evict(execution_id);
        state.chain_heads.evict(execution_id).await;
        state.chain_tails.evict(execution_id); // noetl/ai-meta#156: drop the tail ring too
        crate::metrics::record_orchestrate_drive("stateless_terminal_skip");
        debug!(
            execution_id,
            "stateless drive: execution terminal (descriptor flag); evicted, no dispatch"
        );
        return Ok(0);
    }

    // Per-execution serialise: reuse the orch_cache slot purely as the in-flight
    // lock (we never build `cache.state` on this path).  Two near-simultaneous
    // triggers / the reconcile poller must not double-issue the drive.
    let cache_slot = state.orch_cache.entry(execution_id);
    let mut cache = cache_slot.lock().await;
    if cache.orchestrate_in_flight && !in_flight_guard_holds(&cache) {
        expire_in_flight_guard(&mut cache, execution_id);
    }
    if cache.orchestrate_in_flight {
        crate::metrics::record_orchestrate_drive("skipped_in_flight");
        // noetl/ai-meta#155: the in-flight drive was computed against the head as
        // it stood when it was dispatched, so it does not cover this trigger.
        // Record that a re-drive is owed instead of dropping the wakeup and
        // waiting out the 8s reconcile poller.
        if state.config.orch_retrigger_on_clear {
            cache.orchestrate_retrigger_pending = true;
            crate::metrics::record_orchestrate_drive("retrigger_recorded");
        }
        debug!(
            execution_id,
            "stateless drive: orchestrate already in flight; skip"
        );
        return Ok(0);
    }

    let catalog_id = desc.catalog_id;
    let routing = desc
        .routing_meta
        .as_ref()
        .map(crate::handlers::execute::CommandRouting::from_started_meta)
        .unwrap_or_default();

    // Dispatch watermark from the in-memory chain head — NO DB read.  The worker
    // serves the WAL build only once its pool-side index has caught up to this,
    // so the off-server state is never staler than the server's view.
    let expected_head = state.chain_heads.head(execution_id).await.unwrap_or(0);

    // Playbook content — PK lookup on the cluster `noetl.catalog` table (not a
    // `noetl.event` read).
    let playbook = load_playbook_for_drive(state, catalog_id).await?;

    // noetl/ai-meta#156: attach the per-execution event tail the server just
    // published so the worker advances its WAL index to `expected_head`
    // immediately — drain-independent — instead of parking on the global-stream
    // drain to catch up (the source of the per-hop variance).  Empty when the
    // accelerator is off or the ring holds nothing (cold dispatch) → the worker
    // falls back to today's drain-served path, so worst case equals today.
    // noetl/ai-meta#156: scope the accelerator to the allowlisted playbooks
    // (planner + MCP children).  Auth/login executions fall here with the master
    // flag on but no prefix match → empty tail → today's drain-served path, so the
    // 15s-gateway-timeout login regression cannot recur.
    let tail_attach = state.config.tail_attach_applies(
        playbook.metadata.path.as_deref().unwrap_or(""),
        &playbook.metadata.name,
    );
    let tail_events = if tail_attach {
        state.chain_tails.snapshot(execution_id)
    } else {
        Vec::new()
    };
    if !tail_attach && state.config.offserver_attach_tail {
        crate::metrics::record_offserver_tail_scoped_out();
    } else {
        crate::metrics::record_offserver_tail_attached(tail_events.len());
    }

    let mut input = serde_json::json!({
        "__offserver_build__": true,
        // No server-built `state` fallback rides the stateless command; the
        // worker self-sources the spine from the WAL.  The marker tells the
        // worker that an incomplete chain is a no-op (reconcile re-drives),
        // not a fall-through to a (now absent) server-built state.
        "__stateless__": true,
        "execution_id": execution_id,
        // The worker resolves `trigger_event_type` off its WAL index from this
        // id (no server event read to classify the trigger).
        "trigger_event_id": trigger_event_id,
        "playbook": &playbook,
        "expected_head": expected_head,
        // noetl/ai-meta#156: the recently-published events for this execution
        // (oldest→newest).  The worker applies them to its WAL index before
        // building, so a warm-index hop serves on the first build attempt.
        "tail_events": tail_events,
    });
    // noetl/server#623: the template typing mode read at startup, for the
    // worker to forward onto the `OrchestrateInput` it builds. Sent only when
    // on, so the default payload is unchanged (absent means off).
    crate::handlers::execute::insert_template_strict(
        &mut input,
        state.config.template_options.strict_types,
    );

    let dispatch_id = crate::handlers::execute::dispatch_orchestrate_command(
        state,
        execution_id,
        catalog_id,
        trigger_event_id,
        input,
        &playbook,
        &routing,
    )
    .await?;
    cache.await_drive(dispatch_id);
    crate::metrics::record_orchestrate_drive("dispatched_offserver_stateless");
    debug!(
        execution_id,
        expected_head, "stateless drive: dispatched system/orchestrate (no server state build)"
    );
    Ok(0)
}

/// How long an execution waits for the rows that the recorded control flow
/// builds on, before it is given up. A stream delivers them within seconds.
const FLOW_FAULT_GRACE: std::time::Duration = std::time::Duration::from_secs(60);

/// Why the cached state's recorded control flow cannot be trusted, if so.
fn flow_fault(cache: &crate::state::ExecOrchState) -> Option<String> {
    cache.state.as_ref()?.flow_fault()
}

/// Something is missing that should arrive by itself. Is there still time?
/// The first call starts the clock; a drive that got through resets it.
fn is_within_grace(cache: &mut crate::state::ExecOrchState) -> bool {
    let since = cache
        .flow_fault_since
        .get_or_insert_with(std::time::Instant::now);
    since.elapsed() < FLOW_FAULT_GRACE
}

/// Did the drive fail only because of rows that may still arrive? Then it is
/// not over: the reconcile poller drives again.
fn is_worth_waiting(cache: &mut crate::state::ExecOrchState, drive_error: &str) -> bool {
    noetl_orchestrate_core::state::may_pass(drive_error) && is_within_grace(cache)
}

/// A drive got through. An error if it has lacked something for too long, see
/// `OrchestrationResult::waits_for`. Until then, what it decided holds. What a
/// worker evaluated may be outdated, see [`judge_overdue`].
fn check_overdue(
    cache: &mut crate::state::ExecOrchState,
    result: &noetl_orchestrate_core::orchestrator::OrchestrationResult,
) -> Result<(), String> {
    cache.disagreement = None;
    match &result.waits_for {
        None => cache.flow_fault_since = None,
        Some(missing) if !is_within_grace(cache) => return Err(missing.clone()),
        Some(missing) => warn!(missing, "drive waits for a row that should still arrive"),
    }
    Ok(())
}

/// Does the event log hold the end of this execution?
async fn has_ended(pool: &crate::db::DbPool, execution_id: i64) -> AppResult<bool> {
    let finished = [
        "playbook.completed",
        "playbook_completed",
        "playbook.failed",
        "playbook_failed",
    ];
    let terminal = [
        &finished[..],
        &crate::db::queries::event::CANCELLED_EVENT_TYPES[..],
    ]
    .concat();
    let ended = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM noetl.event \
         WHERE execution_id = $1 AND event_type = ANY($2))",
    )
    .bind(execution_id)
    .bind(terminal)
    .fetch_one(pool)
    .await?;
    Ok(ended)
}

/// Free everything kept in memory for an execution that is over.
async fn evict_execution(state: &AppState, execution_id: i64) {
    state.orch_cache.evict(execution_id);
    state.chain_heads.evict(execution_id).await; // RFC #115 §4: drop the chain head too
    state.chain_tails.evict(execution_id); // noetl/ai-meta#156: drop the tail ring too
    state.exec_descriptors.evict(execution_id).await; // RFC #115 Phase 4 remainder
}

/// Orchestrator trigger.  `force_count` is set by the background reconcile
/// poller ([`spawn_orchestrator_reconciler`]): it forces a fresh consistency
/// `COUNT` (bypassing the throttle) and proceeds to evaluate even when no new
/// events arrived, so a stuck execution — one whose cursor missed a
/// non-triggering straggler and therefore stopped emitting events, leaving no
/// trigger to retry on — is reconciled and advanced.  The poller passes
/// `trigger_event_id = i64::MAX` so the immediate-straggler shortcut is skipped.
pub(crate) async fn trigger_orchestrator_inner(
    state: &AppState,
    execution_id: i64,
    trigger_event_id: i64,
    force_count: bool,
) -> AppResult<i32> {
    use crate::engine::WorkflowOrchestrator;

    debug!(
        execution_id,
        trigger_event_id, force_count, "trigger_orchestrator: loading events"
    );

    // Stateless off-server drive edge (RFC #115 Phase 4 remainder,
    // noetl/ai-meta#107 step 2).  Under `NOETL_STATE_BUILDER=offserver` +
    // worker-driven drive, when we hold a warm execute-time descriptor (catalog_id
    // + routing seeded at `playbook_started`), route the drive WITHOUT building
    // `WorkflowState` on the server — state CONSTRUCTION runs on the worker pool
    // from the WAL spine.  The server reads ZERO `noetl.event` rows on this path:
    // catalog_id + routing come from the descriptor, the dispatch watermark
    // (`expected_head`) from the in-memory `ChainHeads`, terminal detection from
    // the descriptor's emit-stamped flag.  A cold descriptor (server restart) or
    // the in-process drive falls through to the server-built path below — which
    // re-seeds the descriptor and ships the built state as the worker's
    // incomplete-WAL fallback — so correctness never regresses below today.
    if state.config.orchestrate_plugin_drive
        && matches!(
            state.config.state_builder,
            crate::config::StateBuilder::Offserver
        )
    {
        if let Some(desc) = state.exec_descriptors.get(execution_id).await {
            // The stateless off-server drive builds `WorkflowState` from the
            // `noetl_events` WAL spine on the worker.  ONLY events that PUBLISH
            // reach that stream — and `should_publish` is false for system-pool
            // executions (`system/...`), whose events are INSERTed straight to
            // `noetl.event` and never enter the WAL (they drain the stream, so
            // they can't depend on it).  Routing a system execution to the
            // stateless drive means the worker's WAL build can NEVER complete →
            // it returns the `__offserver_retry__` no-op forever and the
            // reconciler re-drives in a loop (noetl/ai-meta#121: the wedged
            // `system/scheduled_cleanup` execs).  Gate the stateless drive on
            // `should_publish(catalog_id)` so system executions fall through to
            // the server-built path below — which reads `noetl.event` (where the
            // system events DO live) and ships the built state to the worker.
            if desc.catalog_id != 0
                && crate::handlers::event_write::should_publish(state, desc.catalog_id).await
            {
                return dispatch_offserver_stateless_drive(
                    state,
                    execution_id,
                    trigger_event_id,
                    &desc,
                )
                .await;
            }
        }
        // Cold/incomplete descriptor, or a system execution whose events never
        // reach the WAL → fall through to the server-built path, which re-seeds
        // the descriptor and (for system execs) ships the built state so the
        // worker drives off `run_state` instead of an unservable WAL spine.
    }

    // 1. Incremental state with bounded rebuild (noetl/ai-meta#100, #101 block b).
    //
    // The cached `WorkflowState` advances by applying only events newer than
    // `last_event_id` behind a per-execution lock (serialising one execution's
    // triggers).  When the cache is cold, or a straggler is detected (an event
    // below the incremental watermark — workers' snowflake ids from different
    // machines in the same millisecond interleave), it rebuilds from the latest
    // `projection_snapshot` + events-since (bounded), NOT the whole event log:
    // the unbounded replay spiked memory and OOM'd the server at scale.  See
    // `rebuild_state` + `services::orch_snapshot`.

    let pool = state.pools.pool_for(execution_id);
    // Results-by-reference: an over-budget tool result is stored in the result
    // store and the event carries `{status, reference}` (no inline data).  The
    // orchestrator resolves those references back to inline data before reading
    // them so referenced results are transparent to state/templates.
    let result_store = crate::services::result_store::ResultStoreService::new(
        pool.clone(),
        state.snowflake.clone(),
    );

    // Per-execution lock: serialises this execution's concurrent completion
    // triggers so only one advances the cached state at a time.
    let cache_slot = state.orch_cache.entry(execution_id);
    let mut cache = cache_slot.lock().await;

    // State-construction outputs shared by both build modes (event-scan and
    // chain-walk).  Hoisted so the chain-walk branch and the event-scan block
    // below assign the same locals the downstream drive reads.
    let mut total: Option<i64> = None;
    let mut did_rebuild = false;
    let mut straggler_applied = false;
    let mut new_events: Vec<crate::db::models::Event> = Vec::new();
    let mut trigger_event_type = String::new();
    let mut latest_ts: Option<chrono::DateTime<chrono::Utc>> = None;

    // RFC noetl/ai-meta#115 Phase 3 — chain-walk state build (flagged).  When
    // `NOETL_STATE_BUILD_MODE=chain_walk`, rebuild `WorkflowState` for this
    // trigger by walking the `prev_event_id` chain head→root (PK lookups, no
    // `noetl.event` scan) and skip the event-scan block entirely.  Any
    // completeness doubt (cold head, missing node under materializer lag, a chain
    // that doesn't reach the genesis) falls back to event-scan for this trigger —
    // so correctness is never sacrificed.  The drive logic downstream is
    // identical; only HOW `cache.state` is built changes.
    let mut chain_built = false;
    if matches!(
        state.config.state_build_mode,
        crate::config::StateBuildMode::ChainWalk
    ) {
        if let Some(cw) = rebuild_state_chain_walk(
            state,
            pool,
            &result_store,
            execution_id,
            trigger_event_id,
            state.config.refs_in_state,
        )
        .await?
        {
            cache.state = Some(cw.result.state);
            cache.last_event_id = cw.result.last_event_id;
            cache.applied_count = cw.collected as i64;
            cache.snapshot_version = cw.result.snapshot_version;
            cache.snapshot_applied_count = cw.result.snapshot_applied_count;
            cache.routing_meta = cw.result.routing_meta;
            cache.last_count_check = Some(std::time::Instant::now());
            // The full chain rebuild always reflects the latest state, so treat
            // every chain-walk build like a rebuild: the drive evaluates this
            // trigger (the drive is idempotent against the current state, gated by
            // the `orchestrate_in_flight` flag + cursor id-sets).
            did_rebuild = true;
            trigger_event_type = cw.trigger_event_type;
            latest_ts = cw.latest_ts;
            // total stays None → the projection-snapshot persistence gate below
            // (`total == Some(applied_count)`) is skipped; chain-walk doesn't
            // depend on or maintain `projection_snapshot`.
            chain_built = true;
        }
        // else: fell back (metric recorded inside the builder) → run event-scan.
    }

    // Parity proof (RFC #115 Phase 3): when `NOETL_STATE_BUILD_PARITY_CHECK` is
    // on, shadow-build the state BOTH ways from ONE consistent DB snapshot and
    // assert they match — observation only (the drive keeps using whichever mode
    // built `cache.state`).  Reading both representations inside a single
    // `REPEATABLE READ` transaction removes the race against concurrent
    // materialization (and the cross-machine `event_id` interleave), so a
    // mismatch is a real builder bug, not a timing artifact.  Validation switch;
    // off in prod.
    if state.config.state_build_parity_check {
        if let Err(e) = run_parity_check(
            state,
            pool,
            &result_store,
            execution_id,
            state.config.refs_in_state,
        )
        .await
        {
            debug!(execution_id, %e, "parity check skipped (read error)");
        }
    }

    if !chain_built {
        // Event-scan path: this trigger uses the `noetl.event`-scanning state
        // construction block.  RFC #115 tenet 3 no-scan proof — with chain_walk
        // on and no fallback, this counter's delta over a run stays 0.
        crate::metrics::record_state_build_event_scan();
    }

    // ===== event-scan state construction (skipped when the chain walk built) ===
    if !chain_built {
        // The consistency `COUNT(*)` over this execution's event partition is
        // O(events) — ≈27ms at 60k events — and only detects a *non-triggering*
        // straggler (an event type that doesn't fire the orchestrator, inserted
        // below the high-water mark).  Running it on every trigger throttles the
        // whole orchestrator on a large log.  So throttle it: a fresh `total` gates
        // the mismatch→rebuild + snapshot paths; between checks the incremental
        // apply + the immediate straggler handling below carry correctness.  Cold
        // cache always counts (its `total` is then cleared by the rebuild, which
        // seeds `applied_count` from its exact `folded_count`).
        const COUNT_THROTTLE: std::time::Duration = std::time::Duration::from_millis(1000);
        let now = std::time::Instant::now();
        let do_count = consistency_count_due(
            force_count,
            cache.state.is_none(),
            cache.last_count_check,
            now,
            COUNT_THROTTLE,
        );
        total = if do_count {
            cache.last_count_check = Some(now);
            Some(
                sqlx::query_scalar("SELECT COUNT(*) FROM noetl.event WHERE execution_id = $1")
                    .bind(execution_id)
                    .fetch_one(pool)
                    .await?,
            )
        } else {
            None
        };

        // Warm a cold cache from the latest snapshot + events-since (bounded), or
        // the full (still-small) early log when no snapshot exists yet.
        did_rebuild = false;
        if cache.state.is_none() {
            let r = rebuild_state(
                pool,
                &result_store,
                execution_id,
                state.config.refs_in_state,
            )
            .await?;
            // Also clears `total`, so the mismatch check below cannot fire a
            // second rebuild off a count taken before this one (noetl/server#652).
            install_event_scan_rebuild(&mut cache, &mut total, r);
            did_rebuild = true;
        }

        // Immediate straggler: the event that fired this trigger is at/below the
        // watermark (a late insert below the high-water mark — interleaved snowflake
        // ids).  It is not in the `> watermark` load below, so apply it directly.
        // Only a command's outcome triggers (`command.completed`/`failed`, or a
        // callback's `call.done`), or the synthetic `step.exit` that
        // `/api/execute` writes for an empty `start` loop, which has no command
        // (noetl/server#668), so this
        // catches the cursor-relevant stragglers (body completions) with no COUNT
        // and no rebuild.  Idempotent: cursor counters are gated by the
        // `cursor_issued`/`cursor_completed` id-sets.
        straggler_applied = false;
        if !did_rebuild && trigger_event_id <= cache.last_event_id {
            let mut strag = parse_event_rows(
                sqlx::query(&format!(
                    "{ORCH_EVENT_COLS} WHERE execution_id = $1 AND event_id = $2"
                ))
                .bind(execution_id)
                .bind(trigger_event_id)
                .fetch_all(pool)
                .await?,
            );
            hydrate_result_references(&mut strag, &result_store, state.config.refs_in_state).await;
            if let Some(ws) = cache.state.as_mut() {
                for e in &strag {
                    ws.apply_event(&e.into());
                }
            }
            straggler_applied = !strag.is_empty();
            // Count the straggler so the next consistency check matches and does NOT
            // fire an (expensive) bounded rebuild for an event we already applied.
            // The straggler is below the watermark, so it is never in the
            // `> watermark` load — no double count.  A rare double-trigger overcount
            // self-heals: the next check mismatches once and the rebuild resets
            // `applied_count` to its exact `folded_count`.
            cache.applied_count += strag.len() as i64;
        }

        // Events newer than what's applied.
        new_events = parse_event_rows(
            sqlx::query(&format!(
                "{ORCH_EVENT_COLS} WHERE execution_id = $1 AND event_id > $2 ORDER BY event_id ASC"
            ))
            .bind(execution_id)
            .bind(cache.last_event_id)
            .fetch_all(pool)
            .await?,
        );
        hydrate_result_references(&mut new_events, &result_store, state.config.refs_in_state).await;

        // Trigger type + drain timestamp.  The trigger event is normally among the
        // new events; after a cold rebuild / straggler apply that already folded it
        // in, fall back to a default type (and a None drain timestamp).
        trigger_event_type = new_events
            .iter()
            .find(|e| e.event_id == trigger_event_id)
            .map(|e| e.event_type.clone())
            .unwrap_or_else(|| "command.completed".to_string());
        latest_ts = new_events.last().map(|e| e.created_at);

        // Consistency.  With a fresh `total`, applying the new events should account
        // for ALL events; a shortfall means a straggler is below the watermark — and
        // crucially it may be a *non-triggering* one (the cursor claim's `call.done`
        // carrying the row batch), which would otherwise leave the cursor unable to
        // fan out and stop emitting events entirely.  A bounded rebuild re-scans the
        // recent window and folds it in.  This check runs whether or not there are
        // new events, so the reconcile poller (no new events, fresh count) still
        // catches a stuck execution.  Without a fresh `total` (throttled), trust the
        // incremental apply.
        let mismatch = count_mismatch(total, cache.applied_count, new_events.len());
        if mismatch {
            let r = rebuild_state(
                pool,
                &result_store,
                execution_id,
                state.config.refs_in_state,
            )
            .await?;
            // `total` predates this rebuild's event query: it is cleared, so
            // the snapshot gate below stays shut this pass; the next throttled
            // count settles it (noetl/server#652).
            install_event_scan_rebuild(&mut cache, &mut total, r);
            did_rebuild = true;
        } else if !new_events.is_empty() {
            let ws = cache.state.as_mut().unwrap();
            for e in &new_events {
                ws.apply_event(&e.into());
            }
            cache.applied_count += new_events.len() as i64;
            cache.last_event_id = new_events
                .last()
                .map(|e| e.event_id)
                .unwrap_or(cache.last_event_id);
        }

        // Applied one by one, a row can arrive before the one it builds on.
        // The incremental fold does not guess: it marks the state, and a
        // rebuild folds the rows in their causal order.
        // The same if the table did not have our own latest rows before.
        if !did_rebuild && (flow_fault(&cache).is_some() || cache.is_behind()) {
            let r = rebuild_state(
                pool,
                &result_store,
                execution_id,
                state.config.refs_in_state,
            )
            .await?;
            install_event_scan_rebuild(&mut cache, &mut total, r);
            did_rebuild = true;
        }
    } // end event-scan state construction (`if !chain_built`)

    // Terminal-state guard (noetl/ai-meta#113 facet 2).  A cancel
    // (`playbook_cancelled`) — or any terminal event — transitions the cached
    // `WorkflowState` to a terminal `ExecutionState` via `apply_event`.  Once
    // terminal, no further `__orchestrate__` must be dispatched: a straggler
    // `command.completed` from an in-flight command, or the background reconcile
    // poller (which forces a re-trigger on every still-cached execution), would
    // otherwise keep re-issuing the drive for a cancelled execution forever —
    // before this guard only a `rollout restart` of the server cleared the
    // in-memory loop.  Evicting the slot also drops it from
    // `active_executions()`, so the reconcile poller stops re-visiting it.  This
    // runs ahead of the early-exit below so the forced-reconcile path is caught
    // even when no new events arrived this pass.
    if cache
        .state
        .as_ref()
        .is_some_and(|ws| ws.state.is_terminal())
    {
        let st = cache.state.as_ref().map(|ws| ws.state);
        drop(cache);
        evict_execution(state, execution_id).await;
        debug!(
            execution_id,
            state = ?st,
            "drive: execution is terminal; evicted orch cache, no further orchestrate dispatch"
        );
        return Ok(0);
    }

    // Nothing changed and this is not a forced reconcile → exit early.  A forced
    // reconcile still evaluates (to drive a cursor that may now advance).
    if new_events.is_empty() && !did_rebuild && !straggler_applied && !force_count {
        debug!(
            execution_id,
            "No new events to evaluate — orchestrator exit early"
        );
        return Ok(0);
    }

    // A row the recorded control flow builds on may still be on its way from the
    // stream to the table. Wait for it: the reconcile poller comes back. Past
    // the grace period the drive below fails the execution with the reason.
    if let Some(reason) = flow_fault(&cache) {
        if is_within_grace(&mut cache) {
            warn!(
                execution_id,
                reason, "recorded control flow is incomplete; waiting for the missing events"
            );
            return Ok(0);
        }
    } else {
        // What this server wrote last is not in the table yet. Driving now
        // would issue it again. Every row that lands, and the reconcile
        // poller, come back here.
        if cache.is_behind() {
            crate::metrics::record_orchestrate_drive("state_behind");
            warn!(
                execution_id,
                "the event table lacks rows this server has written; waiting for them"
            );
            return Ok(0);
        }
    }

    // Persist a snapshot once enough events have accrued since the last one,
    // gated on a *fresh* `total` confirming the state is fully consistent (no
    // outstanding straggler) — so the snapshot is a clean base for rebuilds.
    // Best-effort: a snapshot failure must not fail the trigger.
    //
    // CQRS read-model ownership (noetl/ai-meta#103 phase 2b): when
    // `projector_owns_snapshot` is set, the system/projector playbook folds the
    // `noetl_events` stream and advances `projection_snapshot` (via
    // `/api/internal/projection/advance`), so the orchestrator stops self-writing
    // it here and only reads it.  Default off → the orchestrator self-writes
    // exactly as block-b does.
    const SNAPSHOT_INTERVAL_EVENTS: i64 = 500;
    // noetl/ai-meta#265 G4 — the coverage denominator, recorded at the GATE.
    //
    // Measured: a 13-event execution completes and `noetl.projection_snapshot`
    // gets no row, because `total == applied_count` requires a throttled
    // consistency COUNT to have landed in this same pass and on a short
    // execution the two never coincide. The projection tier can only hold what
    // this gate lets through, so a shadow soak reporting "0 divergences" without
    // knowing how often it opens is reporting about a population the mirror was
    // never offered.
    //
    // The reasons are recorded in the order they are evaluated, and only one
    // fires per pass, so the labels sum to the number of passes.
    let gate_outcome = snapshot_gate_outcome(
        state.config.projector_owns_snapshot,
        total,
        cache.applied_count,
        cache.snapshot_applied_count,
        SNAPSHOT_INTERVAL_EVENTS,
        cache.state.is_some(),
    );
    if let Some(outcome) = gate_outcome {
        crate::metrics::record_ehdb_projection_snapshot_gate(outcome);
    } else {
        let version = cache.last_event_id;
        let applied = cache.applied_count;
        let routing = cache.routing_meta.clone();
        let ws = cache
            .state
            .as_ref()
            .expect("gate_outcome is None only with state");
        let saved = crate::services::orch_snapshot::save(
            pool,
            execution_id,
            version,
            applied,
            routing.as_ref(),
            ws,
        )
        .await;
        match saved {
            Ok(()) => {
                cache.snapshot_version = version;
                cache.snapshot_applied_count = applied;
                // A cached rebuild the certificate may reuse must carry the
                // same base, or a certified skip re-installs the old one.
                note_snapshot_saved(execution_id, version, applied);
                crate::metrics::record_ehdb_projection_snapshot_gate("written");
            }
            Err(e) => {
                // Not counted as `written`: the row does not exist, so the tier
                // was never offered it either. Counting a failed save as
                // coverage would inflate the denominator's numerator by exactly
                // the executions most likely to diverge.
                warn!(execution_id, %e, "orch_snapshot.save failed; continuing without snapshot")
            }
        }
    }

    // 2. Look up catalog_id (from the cached state) + playbook content.
    let catalog_id = cache.state.as_ref().map(|s| s.catalog_id).unwrap_or(0);
    if catalog_id == 0 {
        return Err(AppError::Internal(format!(
            "No catalog_id found for execution {execution_id}"
        )));
    }

    // Re-seed the execute-time descriptor from this server-built pass (RFC #115
    // Phase 4 remainder).  This path runs when the descriptor was cold (a server
    // restart mid-execution), so seeding catalog_id + the cached routing meta
    // here lets the NEXT trigger take the stateless branch — the server reads
    // `noetl.event` only on this recovery pass, then goes scan-free.
    state
        .exec_descriptors
        .seed(execution_id, catalog_id, cache.routing_meta.clone())
        .await;

    // Phase F R4-3: noetl.catalog is a cluster-wide table.
    let playbook = load_playbook_for_drive(state, catalog_id).await?;

    // 3. Resolve over-budget cursor claim references into inline rows before the
    //    drive reads them (noetl/ai-meta#101 phase 2) — a referenced claim has
    //    `claim_ref` set + empty `claim_rows`; without this the cursor sees 0
    //    rows and wrongly DRAINs.  No-op unless the flag kept a claim reference.
    //    Scoped so the `&mut` borrow ends before the drive branches read `cache`.
    {
        let ws = cache.state.as_mut().unwrap();
        resolve_cursor_claim_refs(ws, &result_store).await;
    }

    // Worker-driven drive (noetl/ai-meta#108 slice 3): issue `system/orchestrate`
    // to the worker pool instead of evaluating in-process.  The worker runs the
    // drive on the bounded `WorkflowState`; `apply_worker_orchestration` applies
    // its result on the command's completion.  Default off → the in-process path
    // below runs unchanged.
    if state.config.orchestrate_plugin_drive {
        // Serialise drives per execution: if one is already dispatched, don't
        // double-issue (two near-simultaneous triggers / the reconcile poller
        // would otherwise produce two orchestrate commands → duplicate work).
        if cache.orchestrate_in_flight && !in_flight_guard_holds(&cache) {
            expire_in_flight_guard(&mut cache, execution_id);
        }
        if cache.orchestrate_in_flight {
            crate::metrics::record_orchestrate_drive("skipped_in_flight");
            // noetl/ai-meta#155 — see the stateless site above.
            if state.config.orch_retrigger_on_clear {
                cache.orchestrate_retrigger_pending = true;
                crate::metrics::record_orchestrate_drive("retrigger_recorded");
            }
            debug!(
                execution_id,
                "worker-driven: orchestrate already in flight; skip"
            );
            return Ok(0);
        }
        let routing = cache
            .routing_meta
            .as_ref()
            .map(crate::handlers::execute::CommandRouting::from_started_meta)
            .unwrap_or_default();
        // Off-server drive cutover (RFC #115 Phase 4): under
        // `NOETL_STATE_BUILDER=offserver` the drive obtains its `WorkflowState`
        // from the pool-side WAL builder (the worker walks the `prev_event_id`
        // chain off the `noetl_events` WAL and feeds the spine to the wasm `run`
        // / from_events entry — state CONSTRUCTION runs off the server).  We mark
        // the command `__offserver_build__` + carry `execution_id` so the worker
        // self-sources the spine; the server-built `state` rides along as the
        // **fallback** the worker uses only when its WAL chain is incomplete
        // (lag / cold) — so progress + correctness never regress below the
        // server-built `run_state` path.  Default `server` → the state is the
        // sole drive input exactly as today.
        // Off-server WAL build applies only to executions whose events PUBLISH to
        // `noetl_events` — system executions (`should_publish` false) INSERT their
        // events and never enter the WAL (noetl/ai-meta#121), so the worker would
        // burn its retry window on an unservable WAL spine before falling back to
        // `run_state`.  Drive those purely server-built (`offserver=false` → the
        // worker uses the shipped `state` via `run_state` directly, no WAL probe).
        let offserver = matches!(
            state.config.state_builder,
            crate::config::StateBuilder::Offserver
        ) && crate::handlers::event_write::should_publish(state, catalog_id).await;
        // noetl/ai-meta#156: same tail-attach accelerator as the stateless edge —
        // only meaningful on the off-server path (`offserver` true), where the
        // worker self-sources the spine.  Empty when the flag is off or nothing is
        // buffered; the server-built `state` here is the fallback regardless.
        // noetl/ai-meta#156: scope the accelerator to the allowlisted playbooks
        // (planner + MCP children); auth executions get an empty tail even with the
        // master flag on, keeping today's drain-served path (no login regression).
        let tail_attach = offserver
            && state.config.tail_attach_applies(
                playbook.metadata.path.as_deref().unwrap_or(""),
                &playbook.metadata.name,
            );
        let tail_events = if tail_attach {
            state.chain_tails.snapshot(execution_id)
        } else {
            Vec::new()
        };
        if offserver {
            if !tail_attach && state.config.offserver_attach_tail {
                crate::metrics::record_offserver_tail_scoped_out();
            } else {
                crate::metrics::record_offserver_tail_attached(tail_events.len());
            }
        }
        let mut input = serde_json::json!({
            "state": cache.state.as_ref().expect("state present after rebuild"),
            "latest_ts": latest_ts,
            "playbook": &playbook,
            "trigger_event_type": trigger_event_type,
            "__offserver_build__": offserver,
            "execution_id": execution_id,
            // noetl/ai-meta#156: recently-published tail for this execution; the
            // worker applies it to its WAL index before building.
            "tail_events": tail_events,
            // The server's dispatch watermark (the highest event applied to the
            // server-built state).  The worker's WAL build serves only once its
            // pool-side index has caught up to this head — so the off-server
            // state is never staler than the server's view, which prevents a
            // lag-induced re-issue of a fan-in barrier step (RFC #115 Phase 4).
            "expected_head": cache.last_event_id,
            // With the watermark, what a drive of this state is evaluated from.
            // The plug-in hands both back with an error, see `DriveError`.
            "event_count": cache.applied_count,
            // RFC #115 Phase 5: carry the atomic-item-context flag so the
            // off-server drive narrows worker-bound command contexts too.  The
            // server-built `run_state` fallback reads it directly; the worker
            // forwards it onto its from_events `OrchestrateInput` (Phase 5b).
            "atomic_item_context": state.config.atomic_item_context,
        });
        // noetl/server#623: the guest has no environment; carry the template
        // typing mode the server read at startup. Sent only when on, so the
        // default payload is unchanged; the plug-in defaults it to off when
        // absent (older hosts too).
        crate::handlers::execute::insert_template_strict(
            &mut input,
            state.config.template_options.strict_types,
        );
        let dispatch_id = crate::handlers::execute::dispatch_orchestrate_command(
            state,
            execution_id,
            catalog_id,
            trigger_event_id,
            input,
            &playbook,
            &routing,
        )
        .await?;
        cache.await_drive(dispatch_id);
        crate::metrics::record_orchestrate_drive(if offserver {
            "dispatched_offserver"
        } else {
            "dispatched"
        });
        debug!(
            execution_id,
            offserver, "worker-driven: dispatched system/orchestrate to the pool"
        );
        return Ok(0);
    }

    // In-process drive (the `NOETL_ORCHESTRATE_PLUGIN_DRIVE=false` fallback).
    // RFC noetl/ai-meta#115 Phase 5: narrow each command's worker-bound context
    // to the minimal working-item slice when the atomic-item-context flag is on.
    // noetl/server#623: same template options as the plug-in drive gets.
    let orchestrator = WorkflowOrchestrator::with_options(
        state.config.atomic_item_context,
        state.config.template_options,
    );
    let ws = cache.state.as_mut().unwrap();
    let input = ws.progress();
    let fence = drive_fence::PgLedgers { pool, catalog_id };
    let evaluated = orchestrator
        .evaluate_state(ws, latest_ts, &playbook, Some(trigger_event_type.as_str()))
        .map_err(|e| e.to_string())
        .and_then(|r| check_overdue(&mut cache, &r).map(|()| r));
    let result = match evaluated {
        Ok(r) => r,
        Err(e) if is_worth_waiting(&mut cache, &e) => {
            warn!(execution_id, error = %e, "drive lacks something that may still arrive; waiting");
            return Ok(0);
        }
        Err(e) => {
            // A deterministic orchestrator evaluate failure (invalid
            // template in a step body, unknown step in a `next` arc,
            // malformed routing) fails identically on every retry.
            // Emitting only a WARN here strands the execution in RUNNING
            // forever — the next step is never issued and no terminal
            // event is written, so `/api/executions/{id}` reports RUNNING
            // indefinitely.  Instead write a terminal `playbook.failed`
            // event so the run resolves to FAILED with the error surfaced
            // to the client.
            //
            // noetl/ai-meta#54 (e2e regression sweep): `test_vars_template_access`
            // hung after `set_variables` because an invalid `{{ ctx.* }}`
            // template in a downstream step's `code` body tripped minijinja
            // inside `evaluate`, and the WARN-only path left no terminal
            // event.  This mirrors the noetl/ai-meta#58 `command.failed`
            // stall class — a deterministic failure must still produce a
            // terminal event.
            let msg = format!("Orchestrator evaluate failed: {e}");
            warn!(
                execution_id,
                error = %msg,
                "Orchestrator evaluate error is deterministic — terminating execution as FAILED"
            );
            let claim = drive_fence::Claim {
                id: state.snowflake.generate()?,
                origin: drive_fence::Origin::Here,
                input: Some(input),
                first_seq: None,
            };
            let failure = write_failure(state, execution_id, catalog_id, trigger_event_id, &msg);
            let outcome = drive_fence::apply_once(&fence, execution_id, claim, failure).await?;
            if let drive_fence::Outcome::Behind(on_record) = outcome {
                note_behind(&mut cache, execution_id, on_record);
            }
            return Ok(0);
        }
    };

    info!(
        execution_id,
        trigger_event_id,
        new_commands = result.commands.len(),
        new_events = result.events_to_emit.len(),
        should_complete = result.should_complete,
        "Orchestrator evaluate complete"
    );

    // Recover the per-execution routing (dedicated pool segment + W3C trace)
    // the `/api/execute` caller supplied, persisted on the `playbook_started`
    // event meta, so every follow-up command lands on the same segment and
    // carries the same trace context (noetl/ai-meta#90 Phase 2).
    let routing = cache
        .routing_meta
        .as_ref()
        .map(crate::handlers::execute::CommandRouting::from_started_meta)
        .unwrap_or_default();

    if is_stale_drive(cache.applied.facts, &result) {
        crate::metrics::record_orchestrate_drive("stale");
        warn!(
            execution_id,
            "drive was computed from an outdated event log; dropped, reconcile will re-drive"
        );
        return Ok(0);
    }

    // 4-6. Apply the orchestration result — emit pure events, issue commands,
    // write the terminal event. Extracted (noetl/ai-meta#108) so the
    // worker-driven drive can apply a result computed on a worker identically.
    if !has_effects(&result) {
        return Ok(0);
    }
    let claim = drive_fence::Claim {
        id: state.snowflake.generate()?,
        origin: drive_fence::Origin::Here,
        input: Some(input),
        first_seq: stamped_range(&result).map(|(first, _)| first),
    };
    let write = write_result(
        state,
        execution_id,
        catalog_id,
        trigger_event_id,
        &result,
        &playbook,
        &routing,
    );
    let commands_generated =
        match drive_fence::apply_once(&fence, execution_id, claim, write).await? {
            drive_fence::Outcome::Done(commands, on_record) => {
                cache.applied = on_record;
                commands
            }
            drive_fence::Outcome::Behind(on_record) => {
                note_behind(&mut cache, execution_id, on_record);
                return Ok(0);
            }
            drive_fence::Outcome::Void => return Ok(0),
            drive_fence::Outcome::Ended => {
                drop(cache);
                evict_execution(state, execution_id).await;
                return Ok(0);
            }
        };

    // Free the cached state for a terminal execution (noetl/ai-meta#100). The
    // caller owns the cache guard, so the evict lives here, not in the apply fn.
    if result.should_complete {
        drop(cache);
        evict_execution(state, execution_id).await;
        return Ok(commands_generated);
    }

    drop(cache);
    if ends_a_loop(&result) {
        spawn_redrive(state, execution_id);
    }
    Ok(commands_generated)
}

/// Would applying this result write anything?
fn has_effects(result: &noetl_orchestrate_core::orchestrator::OrchestrationResult) -> bool {
    result.should_complete || !result.commands.is_empty() || !result.events_to_emit.is_empty()
}

/// Another result is on record that this drive did not see. Nothing is driven
/// from a state that lacks it ([`crate::state::ExecOrchState::is_behind`]).
fn note_behind(
    cache: &mut crate::state::ExecOrchState,
    execution_id: i64,
    on_record: crate::engine::state::Progress,
) {
    cache.applied = cache.applied.merge(on_record);
    crate::metrics::record_orchestrate_drive("stale");
    warn!(
        execution_id,
        "drive was computed without rows that are, or are being, written; dropped, \
         reconcile will re-drive"
    );
}

/// [`apply_orchestration_result`] in the terms of the fence.
async fn write_result(
    state: &AppState,
    execution_id: i64,
    catalog_id: i64,
    trigger_event_id: i64,
    result: &noetl_orchestrate_core::orchestrator::OrchestrationResult,
    playbook: &crate::playbook::types::Playbook,
    routing: &crate::handlers::execute::CommandRouting,
) -> AppResult<(i32, drive_fence::Written)> {
    let commands = apply_orchestration_result(
        state,
        execution_id,
        catalog_id,
        trigger_event_id,
        result,
        playbook,
        routing,
    )
    .await?;
    let written = drive_fence::Written {
        last_seq: stamped_range(result).map(|(_, last)| last),
        commands,
        ended: result.should_complete,
    };
    Ok((commands, written))
}

/// [`emit_playbook_failed`] in the terms of the fence.
async fn write_failure(
    state: &AppState,
    execution_id: i64,
    catalog_id: i64,
    trigger_event_id: i64,
    error: &str,
) -> AppResult<((), drive_fence::Written)> {
    let ended =
        emit_playbook_failed(state, execution_id, catalog_id, trigger_event_id, error).await?;
    let written = drive_fence::Written {
        ended,
        ..Default::default()
    };
    Ok(((), written))
}

/// Apply an [`OrchestrationResult`](noetl_orchestrate_core::orchestrator::OrchestrationResult)
/// to the event log: emit the pure events (`step.enter` etc.) in causal order,
/// issue the new commands (batched), then write the terminal
/// `playbook.completed`/`failed` event when the drive says the run is done.
///
/// Extracted verbatim from `trigger_orchestrator_inner` (noetl/ai-meta#108) so
/// the worker-driven drive can apply a result computed on a worker the same way
/// the in-process drive applies its own. Returns the number of commands issued.
/// The caller owns the per-execution cache guard and performs the terminal
/// evict (this fn has no cache access).
async fn apply_orchestration_result(
    state: &AppState,
    execution_id: i64,
    catalog_id: i64,
    trigger_event_id: i64,
    result: &noetl_orchestrate_core::orchestrator::OrchestrationResult,
    playbook: &crate::playbook::types::Playbook,
    routing: &crate::handlers::execute::CommandRouting,
) -> AppResult<i32> {
    // 4. Emit pure events (step.enter etc.) before issuing new
    //    commands so the causal chain is correct.
    //
    // noetl/ai-meta#561 fused ingest (`NOETL_EVENT_PUBLISH_BATCH`): instead of one
    // acknowledged publish per event, hand them to the command batch below, which
    // writes them AHEAD of its `command.issued` rows in one `emit_events` call —
    // same rows, same order, one pipelined burst.
    let fuse = state.config.event_publish_batch;
    let mut fused: Vec<crate::handlers::event_write::EventRow> = Vec::new();
    for emit in &result.events_to_emit {
        let event_id = state.snowflake.generate()?;
        let ev = engine_event_row(event_id, execution_id, catalog_id, trigger_event_id, emit);
        if fuse {
            fused.push(ev);
            continue;
        }
        crate::handlers::event_write::emit_event(state, state.pools.pool_for(execution_id), ev)
            .await?;
    }

    // 5. Issue new commands — batched (noetl/ai-meta#102 step 1).  A cursor
    //    fan-out's N body commands now persist as two multi-row INSERTs (all
    //    `command.issued` events, then all `noetl.command` rows) instead of ~2N
    //    individual round-trips through PgBouncer to Cloud SQL — the write-path
    //    bottleneck on a small tier.  (When `should_publish` is true the events
    //    are published to EHDB instead; only the command rows are INSERTed here.)
    //    Command-bus publishes still loop (in-cluster EHDB writer).
    let commands_generated = crate::handlers::execute::persist_engine_commands_batch(
        state,
        execution_id,
        catalog_id,
        trigger_event_id,
        &result.commands,
        playbook,
        routing,
        fused,
    )
    .await?;

    // 6. Emit terminal playbook event when the orchestrator says so.
    if result.should_complete {
        let (event_type, status) = match &result.completion_status {
            Some(cs) if cs.status == "FAILED" => ("playbook.failed", "FAILED"),
            _ => ("playbook.completed", "COMPLETED"),
        };
        let event_id = state.snowflake.generate()?;
        let terminal_meta = serde_json::to_value(&result.completion_status).unwrap_or_default();
        // CQRS write-path chokepoint (#103 2d-3).
        let ev = crate::handlers::event_write::EventRow::new(
            event_id,
            execution_id,
            catalog_id,
            event_type,
            status,
            chrono::Utc::now(),
        )
        .with_node("playbook")
        .with_result(serde_json::json!({"status": status}))
        .with_meta(terminal_meta)
        .with_parent_event_id(trigger_event_id);
        crate::handlers::event_write::emit_event(state, state.pools.pool_for(execution_id), ev)
            .await?;
        info!(
            execution_id,
            terminal_event = %event_type,
            "Orchestrator marked execution as terminal"
        );
    }

    Ok(commands_generated)
}

/// The `noetl.event` row for one event a drive emitted. Its `meta` carries the
/// engine's control-flow stamp, which the fold needs back unchanged.
fn engine_event_row(
    event_id: i64,
    execution_id: i64,
    catalog_id: i64,
    trigger_event_id: i64,
    emit: &noetl_orchestrate_core::orchestrator::EventToEmit,
) -> crate::handlers::event_write::EventRow {
    let status = if emit.status.is_empty() {
        "STARTED"
    } else {
        emit.status.as_str()
    };
    // The constraint-compliant {status, context} result envelope when context
    // is present, else {status} alone.
    let result = match &emit.context {
        Some(context @ serde_json::Value::Object(_)) => {
            serde_json::json!({ "status": status, "context": context })
        }
        _ => serde_json::json!({ "status": status }),
    };
    let ev = crate::handlers::event_write::EventRow::new(
        event_id,
        execution_id,
        catalog_id,
        emit.event_type.clone(),
        status,
        chrono::Utc::now(),
    )
    .with_result(result)
    .with_meta(EngineMeta::stored(emit.meta.as_ref()))
    .with_parent_event_id(trigger_event_id);
    match emit.node_name.as_deref() {
        Some(n) => ev.with_node(n),
        None => ev,
    }
}

/// The sequence numbers of the first and last control-flow stamp in a drive's
/// result.
fn stamped_range(
    result: &noetl_orchestrate_core::orchestrator::OrchestrationResult,
) -> Option<(u64, u64)> {
    let mut seqs = result
        .events_to_emit
        .iter()
        .filter_map(|e| Some(e.meta.as_ref()?.flow.as_ref()?.seq));
    let first = seqs.next()?;
    Some((first, seqs.next_back().unwrap_or(first)))
}

/// Was this result computed from a log that lacks decisions already applied?
/// Writing it would record a second, conflicting decision under a used
/// sequence number. Possible when an in-flight guard expired and its drive
/// reported after all, or when the event table lags behind the stream.
fn is_stale_drive(
    applied_seq: u64,
    result: &noetl_orchestrate_core::orchestrator::OrchestrationResult,
) -> bool {
    stamped_range(result).is_some_and(|(first, _)| first <= applied_seq)
}

/// The dispatch id in the command id of an `__orchestrate__` command of this
/// execution: `{execution_id}:__orchestrate__:{dispatch id}`.
fn orchestrate_dispatch_id(execution_id: i64, command_id: &str) -> Option<i64> {
    let (owner, rest) = command_id.split_once(':')?;
    let (step, id) = rest.split_once(':')?;
    let is_own = owner.parse() == Ok(execution_id)
        && step == noetl_orchestrate_core::state::WorkflowState::ORCHESTRATE_META_STEP;
    id.parse().ok().filter(|_| is_own)
}

/// Does the result end a loop itself (drained cursor, empty list)? The next
/// drive routes that exit, and no worker reports back to trigger it.
fn ends_a_loop(result: &noetl_orchestrate_core::orchestrator::OrchestrationResult) -> bool {
    !result.should_complete
        && result
            .events_to_emit
            .iter()
            .any(|e| e.event_type == "step.exit")
}

/// Drive `execution_id` again in the background.
///
/// Spawned, not awaited: callers are on a request path that must not get
/// longer. `i64::MAX` as the trigger id matches the reconcile poller: it keeps
/// the immediate-straggler shortcut from firing on an already-applied event.
/// Not `async`, so that `trigger_orchestrator_inner` can call it.
fn spawn_redrive(state: &AppState, execution_id: i64) {
    let st = state.clone();
    tokio::spawn(async move {
        if let Err(e) = trigger_orchestrator_inner(&st, execution_id, i64::MAX, false).await {
            warn!(execution_id, %e, "immediate re-drive failed");
        }
    });
}

/// Recursively find the `output_b64` string a wasm plug-in's tool result carries
/// (the worker base64-wraps the plug-in's output bytes; the exact nesting
/// depends on the result-envelope shape, so search rather than assume a path).
/// Find a `true` boolean flag by key anywhere in the value (the worker's
/// `call.done` result nests its data under tool-result envelopes).  Used to
/// detect the stateless-drive `__offserver_retry__` no-op marker (RFC #115
/// Phase 4 remainder).
fn find_bool_flag(v: &serde_json::Value, key: &str) -> bool {
    match v {
        serde_json::Value::Object(m) => {
            if m.get(key).and_then(|x| x.as_bool()) == Some(true) {
                return true;
            }
            m.values().any(|x| find_bool_flag(x, key))
        }
        serde_json::Value::Array(a) => a.iter().any(|x| find_bool_flag(x, key)),
        _ => false,
    }
}

fn find_output_b64(v: &serde_json::Value) -> Option<&str> {
    match v {
        serde_json::Value::Object(m) => {
            if let Some(serde_json::Value::String(s)) = m.get("output_b64") {
                return Some(s);
            }
            m.values().find_map(find_output_b64)
        }
        serde_json::Value::Array(a) => a.iter().find_map(find_output_b64),
        _ => None,
    }
}

/// Find the first durable result-store URI (`noetl://…`) carried by a `ref`
/// field anywhere in the value.  The worker stamps it on the `reference` block
/// of an over-budget `call.done` result (`build_call_done_result`'s durable
/// path).  Used to recover an offloaded `OrchestrationResult` whose
/// `output_b64` was staged to the result store instead of inlined — see
/// [`apply_worker_orchestration`] and noetl/ai-meta#113.  Matches the exact key
/// `"ref"` (the durable reference URI), not `"_ref"` (the inline navigation
/// hint) — both point at the same row, but `"ref"` is the durable contract.
fn find_noetl_ref(v: &serde_json::Value) -> Option<&str> {
    match v {
        serde_json::Value::Object(m) => {
            if let Some(serde_json::Value::String(s)) = m.get("ref") {
                if s.starts_with("noetl://") {
                    return Some(s);
                }
            }
            m.values().find_map(find_noetl_ref)
        }
        serde_json::Value::Array(a) => a.iter().find_map(find_noetl_ref),
        _ => None,
    }
}

/// Find the first canonical result URI (`noetl://…`) carried by a `uri` field
/// anywhere in the value.  The worker stamps it on the `reference` block of an
/// over-budget `call.done` result, additively alongside the legacy `ref`
/// (noetl/ai-meta#104 R02b — the stable logical Resource Locator
/// `noetl://<tenant>/<project>/results/<eid>/<step>/<frame>/<row>/<attempt>`).
/// Symmetric to [`find_noetl_ref`] but matches the `"uri"` key (the canonical
/// logical locator) rather than `"ref"` (the legacy durable store key); the
/// `reference` block can sit at `result.reference` or
/// `result.context.result.reference`, so the search recurses.
fn find_reference_uri(v: &serde_json::Value) -> Option<&str> {
    match v {
        serde_json::Value::Object(m) => {
            if let Some(serde_json::Value::String(s)) = m.get("uri") {
                if s.starts_with("noetl://") {
                    return Some(s);
                }
            }
            m.values().find_map(find_reference_uri)
        }
        serde_json::Value::Array(a) => a.iter().find_map(find_reference_uri),
        _ => None,
    }
}

/// Shadow-accept the canonical result URI (RFC noetl/ai-meta#104 Phase A).
///
/// When the built `result` carries a `reference.uri`, parse + validate it via
/// the shared [`noetl_locator`] (accepting **both** the canonical
/// logical Resource Locator and the legacy execution ref) and record the
/// outcome on `noetl_result_uri_accept_total{outcome}`.  A malformed URI is
/// logged (WARN, with `execution_id`) + counted `malformed` but **never fails
/// the event** — Phase A adds acceptance, not a failure path, and does not yet
/// resolve by the URI (Phase C) or write the Feather tier (Phase B).
///
/// The caller gates this on `NOETL_RESULT_URI_ACCEPT`; it is a no-op when no
/// `reference.uri` is present.
fn accept_canonical_result_uri(result: &serde_json::Value, execution_id: i64) {
    let Some(uri) = find_reference_uri(result) else {
        return;
    };
    match crate::services::result_store::parse_result_ref(uri) {
        Ok(parsed) => crate::metrics::record_result_uri_accept(parsed.shape()),
        Err(e) => {
            crate::metrics::record_result_uri_accept("malformed");
            warn!(
                execution_id,
                result_uri = uri,
                error = %e,
                "canonical result URI malformed; accepted as-is, not resolved (noetl/ai-meta#104 Phase A)"
            );
        }
    }
}

/// Decode a base64-wrapped `OrchestrationResult` (the worker base64-wraps the
/// `system/orchestrate` plug-in's output bytes).  Returns `None` on a missing
/// input, a base64 error, or a JSON error (an error envelope rather than a
/// result).  Shared by the inline and offloaded decode paths in
/// [`apply_worker_orchestration`].
fn decode_orchestration_result(
    b64: Option<&str>,
) -> Option<noetl_orchestrate_core::orchestrator::OrchestrationResult> {
    use base64::Engine;
    b64.and_then(|b64| base64::engine::general_purpose::STANDARD.decode(b64).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
}

/// Decode a base64-wrapped orchestrate-drive ERROR envelope (`{"error": "..."}`)
/// — the `system/orchestrate` plug-in emits this (instead of an
/// `OrchestrationResult`) when the off-server drive's `evaluate_state` returns
/// `Err`: a deterministic, every-retry failure such as an invalid step-body
/// template, an unknown `next` step, or a loop `in:` expression that does not
/// evaluate to an iterable (noetl/ai-meta#123).  Returns the error message so
/// the caller can terminate the execution as FAILED rather than treating the
/// envelope as an undecodable result and silently no-op'ing — which strands the
/// run in RUNNING forever (the observability regression #123 fixes).
///
/// A *transient* decode miss (missing `output_b64` from a race, truncated
/// base64) parses as neither an `OrchestrationResult` nor this envelope, so it
/// stays on the benign `decode_error` re-drive path — only a structured error
/// envelope is treated as terminal, and only if it still holds
/// ([`judge_drive_error`]).
fn decode_orchestrate_error(b64: Option<&str>) -> Option<DriveError> {
    use base64::Engine;
    let bytes = b64.and_then(|b64| base64::engine::general_purpose::STANDARD.decode(b64).ok())?;
    let v: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    match v.get("error") {
        Some(serde_json::Value::String(s)) if !s.is_empty() => Some(DriveError {
            error: s.clone(),
            // An unreadable part counts as absent: it is an error all the same.
            input: v
                .get("input")
                .and_then(|input| serde_json::from_value(input.clone()).ok()),
            max_event_id: v.get("max_event_id").and_then(|id| id.as_i64()),
            event_count: v.get("event_count").and_then(|n| n.as_i64()),
        }),
        _ => None,
    }
}

/// An error that a worker's drive ended with, and what it was evaluated from.
/// The plug-in of an older release does not say the latter.
#[derive(Debug, Clone, PartialEq)]
struct DriveError {
    error: String,
    input: Option<crate::engine::state::Progress>,
    max_event_id: Option<i64>,
    event_count: Option<i64>,
}

impl DriveError {
    /// The input of a drive that had seen all of this log. `None` if it had
    /// not, or does not say. The fence compares only what the engine wrote; a
    /// worker's late report shows here alone.
    fn input_if_current(&self, log: LogPosition) -> Option<crate::engine::state::Progress> {
        let is_current =
            self.max_event_id? >= log.max_event_id && self.event_count? >= log.event_count;
        self.input.filter(|_| is_current)
    }

    /// Does it say that it had not seen all of this log?
    fn is_behind(&self, log: LogPosition) -> bool {
        self.max_event_id.is_some_and(|id| id < log.max_event_id)
            || self.event_count.is_some_and(|n| n < log.event_count)
    }
}

async fn log_position(pool: &crate::db::DbPool, execution_id: i64) -> AppResult<LogPosition> {
    let (max_event_id, event_count) = sqlx::query_as(
        "SELECT COALESCE(MAX(event_id), 0), COUNT(*) FROM noetl.event WHERE execution_id = $1",
    )
    .bind(execution_id)
    .fetch_one(pool)
    .await?;
    Ok(LogPosition {
        max_event_id,
        event_count,
    })
}

/// The drive repeated here on the current log: what that holds, and the error
/// if there still is one, else what it waits for.
type Revalidated = (
    crate::engine::state::Progress,
    Result<Option<String>, String>,
);

/// The trigger to evaluate with again. This one looks at every step; without
/// one, the next item of a loop would be left out, and an error in it.
const REVALIDATE_AS: &str = "command.completed";

/// Evaluate `ws`, the current state, without writing anything.
fn evaluate_again(
    orchestrator: &noetl_orchestrate_core::orchestrator::WorkflowOrchestrator,
    ws: &mut crate::engine::state::WorkflowState,
    playbook: &crate::playbook::types::Playbook,
) -> Revalidated {
    let evaluated = orchestrator.evaluate_state(ws, None, playbook, Some(REVALIDATE_AS));
    let outcome = evaluated.map(|r| r.waits_for).map_err(|e| e.to_string());
    (ws.progress(), outcome)
}

async fn evaluate_current_state(
    state: &AppState,
    execution_id: i64,
    catalog_id: i64,
) -> AppResult<Revalidated> {
    use noetl_orchestrate_core::orchestrator::WorkflowOrchestrator;
    let pool = state.pools.pool_for(execution_id);
    let result_store = crate::services::result_store::ResultStoreService::new(
        pool.clone(),
        state.snowflake.clone(),
    );
    let rebuilt = rebuild_state(
        pool,
        &result_store,
        execution_id,
        state.config.refs_in_state,
    )
    .await?;
    let mut ws = rebuilt.state;
    resolve_cursor_claim_refs(&mut ws, &result_store).await;
    let playbook = load_playbook_for_drive(state, catalog_id).await?;
    let orchestrator = WorkflowOrchestrator::with_options(
        state.config.atomic_item_context,
        state.config.template_options,
    );
    Ok(evaluate_again(&orchestrator, &mut ws, &playbook))
}

/// What to do about a [`DriveError`], or a drive that waited for too long.
#[derive(Debug, PartialEq)]
enum ErrorVerdict {
    /// It ends the execution, if the fence lets it. Computed from `input`.
    Final {
        error: String,
        input: crate::engine::state::Progress,
    },
    /// The current log lacks a row that may still arrive.
    Waits(String),
    /// The current log does not bear it out.
    Outdated,
}

/// An error that may have been evaluated from an outdated log was evaluated
/// again, on a log that goes at least to `log`. That decides, with one
/// exception: if one awaited drive after the other fails where this server does
/// not, while the log stays the same, the two disagree for good, and the
/// execution must not hang for ever. A reply that is behind the log is no sign
/// of that, and how long a row was missing before does not count either.
fn judge_drive_error(
    cache: &mut crate::state::ExecOrchState,
    is_awaited: bool,
    reported: &DriveError,
    log: LogPosition,
    (input, revalidated): Revalidated,
) -> ErrorVerdict {
    match revalidated {
        Err(e) if is_worth_waiting(cache, &e) => ErrorVerdict::Waits(e),
        Err(error) => ErrorVerdict::Final { error, input },
        Ok(waits_for) => {
            if waits_for.is_none() {
                cache.flow_fault_since = None;
            }
            let disagrees = is_awaited && !reported.is_behind(log);
            if disagrees && !is_disagreement_within_grace(cache, log) {
                let error = reported.error.clone();
                return ErrorVerdict::Final { error, input };
            }
            ErrorVerdict::Outdated
        }
    }
}

/// Is there still time for a worker and this server to agree about `log`? The
/// first disagreement about it starts the clock.
fn is_disagreement_within_grace(cache: &mut crate::state::ExecOrchState, log: LogPosition) -> bool {
    let since = match cache.disagreement {
        Some((about, since)) if about == log => since,
        _ => std::time::Instant::now(),
    };
    cache.disagreement = Some((log, since));
    since.elapsed() < FLOW_FAULT_GRACE
}

/// A worker's drive has waited for `missing` for too long, and was evaluated
/// again. That ends the execution only if the current log still lacks the same.
/// Something else that is missing gets its own time.
fn judge_overdue(
    cache: &mut crate::state::ExecOrchState,
    missing: &str,
    (input, revalidated): Revalidated,
) -> ErrorVerdict {
    let other = match revalidated {
        Ok(None) => {
            cache.flow_fault_since = None;
            return ErrorVerdict::Outdated;
        }
        Ok(Some(still)) if still != missing => still,
        Err(e) if noetl_orchestrate_core::state::may_pass(&e) => e,
        Ok(Some(error)) | Err(error) => return ErrorVerdict::Final { error, input },
    };
    cache.flow_fault_since = Some(std::time::Instant::now());
    ErrorVerdict::Waits(other)
}

/// Apply the `OrchestrationResult` a worker computed for the worker-driven drive
/// (noetl/ai-meta#108 slice 3): decode it from the `system/orchestrate`
/// completion, then emit events + issue commands via `apply_orchestration_result`
/// — the same emission the in-process drive uses.
///
/// Whether it may be applied is settled by [`drive_fence`], across all
/// replicas. An answer that would write nothing is not put before it: it
/// neither uses up its drive nor voids another one.
pub(crate) async fn apply_worker_orchestration(
    state: &AppState,
    execution_id: i64,
    trigger_event_id: i64,
    payload: &serde_json::Value,
    reply: DriveReply,
) -> AppResult<i32> {
    let cache_slot = state.orch_cache.entry(execution_id);
    let mut cache = cache_slot.lock().await;

    // The drive is over, success or not. Clear its in-flight guard first, so a
    // decode failure doesn't wedge the execution — the reconcile can re-drive.
    // A late answer leaves the guard of the drive that is out now alone.
    let is_awaited = cache.drive_over(reply.id());
    let origin = match reply {
        DriveReply::Command(id) => drive_fence::Origin::Command(id),
        DriveReply::Local { begun, .. } => drive_fence::Origin::Begun(begun),
    };

    // Stateless off-server retry (RFC #115 Phase 4 remainder): a stateless drive
    // whose WAL chain was still incomplete after the worker's bounded retry
    // returns a benign no-op marker instead of a built result (no server-built
    // state fallback rides the stateless command).  This is NOT a decode error —
    // clear in-flight (already done) and let the reconcile poller re-drive once
    // the pool-side drain catches up.  No state read, no command issued.
    if find_bool_flag(payload, "__offserver_retry__") {
        crate::metrics::record_orchestrate_drive("offserver_retry");
        debug!(
            execution_id,
            "stateless drive: worker WAL incomplete; benign no-op, reconcile will re-drive"
        );
        return Ok(0);
    }

    // Inline path: the drive result fit the worker's inline budget
    // (`NOETL_EVENT_RESULT_CONTEXT_MAX_BYTES`, default 100KB) and rides the
    // `call.done` payload as an `output_b64` string.
    let mut decoded = decode_orchestration_result(find_output_b64(payload));
    // noetl/ai-meta#154 Leg A — set when the miss was specifically an absent ref.
    let mut orchestrate_ref_missing = false;

    // Offloaded path (noetl/ai-meta#113): a large drive result (≈ the full
    // execution context — e.g. http_to_postgres, save_edge_cases) exceeds the
    // inline budget, so the worker stages the whole tool result (which carries
    // the `output_b64`) to the durable result store and emits only a
    // `reference.ref` (`noetl://…`) — no inline `output_b64`.  Before this
    // fallback the server dropped the drive decision, re-issued `__orchestrate__`,
    // re-evaluated the same large state, re-offloaded, and never converged
    // (a runaway PENDING-orchestrate loop, no terminal event).  Resolve the ref
    // from the store (the same `result_store.resolve` the cursor/reference paths
    // already use) and decode `output_b64` from the stored result instead.
    if decoded.is_none() {
        if let Some(ref_uri) = find_noetl_ref(payload) {
            let pool = state.pools.pool_for(execution_id);
            let result_store = crate::services::result_store::ResultStoreService::new(
                pool.clone(),
                state.snowflake.clone(),
            );
            match crate::services::result_store::parse_noetl_ref(ref_uri) {
                Ok(parsed) => match result_store.resolve(&parsed).await {
                    Ok(Some(stored)) => {
                        decoded = decode_orchestration_result(find_output_b64(&stored));
                        if decoded.is_some() {
                            crate::metrics::record_orchestrate_drive("ref_resolved");
                            info!(
                                execution_id,
                                ref_uri,
                                "worker-driven: decoded offloaded OrchestrationResult from the \
                                 durable result store (over-budget drive result, noetl/ai-meta#113)"
                            );
                        } else {
                            warn!(
                                execution_id,
                                ref_uri,
                                "worker-driven: resolved orchestrate result ref but it carried no \
                                 decodable output_b64"
                            );
                        }
                    }
                    Ok(None) => {
                        // noetl/ai-meta#154 Leg A. A ref that is ABSENT from the
                        // store is a different failure from a payload that will
                        // not decode, and until now both landed on the same
                        // `decode_error` label. That mattered: the fall-through
                        // below returns Ok(0) — no commands, no terminal event —
                        // so the execution stays RUNNING and the 8s reconciler
                        // re-drives it forever. A loop that is indistinguishable
                        // in metrics from a one-off decode failure is a loop
                        // nobody can see.
                        orchestrate_ref_missing = true;
                        warn!(
                            execution_id,
                            ref_uri, "worker-driven: orchestrate result ref not found in store"
                        )
                    }
                    Err(e) => warn!(
                        execution_id,
                        ref_uri, %e,
                        "worker-driven: orchestrate result ref resolution failed"
                    ),
                },
                Err(e) => warn!(
                    execution_id,
                    ref_uri, %e,
                    "worker-driven: unparseable orchestrate result ref"
                ),
            }
        }
    }

    // An outdated answer, dropped below, says nothing about what is missing now.
    let current = decoded
        .as_ref()
        .filter(|r| !is_stale_drive(cache.applied.facts, r));
    let overdue = current.and_then(|r| check_overdue(&mut cache, r).err());
    if overdue.is_some() {
        decoded = None;
    }

    let Some(result) = decoded else {
        // noetl/ai-meta#123: distinguish a deterministic DRIVE ERROR from a
        // transient decode miss.  When the off-server drive's `evaluate_state`
        // returns `Err` (invalid template, unknown `next` step, or a loop `in:`
        // that does not evaluate to an iterable), the `system/orchestrate`
        // plug-in returns a structured `{"error": "..."}` envelope rather than an
        // `OrchestrationResult`.  Treating that as an undecodable result and
        // returning Ok(0) wedges the execution in RUNNING forever (commands=0, no
        // terminal event) — the exact silent-wedge regression #123 fixes.  The
        // in-process drive already terminates such failures as `playbook.failed`
        // (the `evaluate_state` Err arm in `trigger_orchestrator_inner`); the
        // off-server drive must do the same so a malformed playbook fails loudly.
        let reported = match overdue {
            // No error of the drive: it got through, and the wait is over.
            Some(missing) => Some((missing, None)),
            None => decode_orchestrate_error(find_output_b64(payload))
                .map(|e| (e.error.clone(), Some(e))),
        };
        if let Some((mut err_msg, drive_error)) = reported {
            if drive_error.is_some() && is_worth_waiting(&mut cache, &err_msg) {
                crate::metrics::record_orchestrate_drive("drive_waits");
                warn!(
                    execution_id,
                    error = %err_msg,
                    "worker-driven: drive lacks something that may still arrive; \
                     reconcile will re-drive"
                );
                return Ok(0);
            }
            // catalog_id for the terminal event: prefer the warm execute-time
            // descriptor (off-server apply path), else 0 — `emit_playbook_failed`
            // then resolves the real id, or refuses to emit if it cannot.
            let catalog_id = state
                .exec_descriptors
                .get(execution_id)
                .await
                .map(|d| d.catalog_id)
                .filter(|c| *c != 0);
            let catalog_id = match catalog_id {
                Some(id) => id,
                None => get_catalog_id(state, execution_id, "playbook_failed")
                    .await?
                    .unwrap_or(0),
            };
            let pool = state.pools.pool_for(execution_id);
            if has_ended(pool, execution_id).await? {
                drop(cache);
                evict_execution(state, execution_id).await;
                return Ok(0);
            }
            if catalog_id == 0 {
                // Nothing can be written for it; this says so.
                let msg = drive_failed(&err_msg);
                emit_playbook_failed(state, execution_id, 0, trigger_event_id, &msg).await?;
                return Ok(0);
            }
            // Something may have arrived since the drive was dispatched that
            // settles the error, or that the drive waited for. Only what holds
            // for the current log is final.
            let log = log_position(pool, execution_id).await?;
            let known = drive_error.as_ref().and_then(|e| e.input_if_current(log));
            let input = match known {
                Some(input) => input,
                None => {
                    let current = evaluate_current_state(state, execution_id, catalog_id).await?;
                    let verdict = match &drive_error {
                        Some(e) => judge_drive_error(&mut cache, is_awaited, e, log, current),
                        None => judge_overdue(&mut cache, &err_msg, current),
                    };
                    match verdict {
                        ErrorVerdict::Final { error, input } => {
                            err_msg = error;
                            input
                        }
                        ErrorVerdict::Waits(missing) => {
                            crate::metrics::record_orchestrate_drive("drive_waits");
                            warn!(
                                execution_id,
                                error = %missing,
                                "worker-driven: drive lacks something that may still arrive; \
                                 reconcile will re-drive"
                            );
                            return Ok(0);
                        }
                        ErrorVerdict::Outdated => {
                            crate::metrics::record_orchestrate_drive("stale");
                            warn!(
                                execution_id,
                                error = %err_msg,
                                "worker-driven: the current event log does not bear out what \
                                 this drive reported; dropped, reconcile will re-drive"
                            );
                            // What arrived meanwhile may have asked for a drive.
                            // If another one is out, it pays that debt.
                            let owed = is_awaited
                                && take_owed_redrive(
                                    state.config.orch_retrigger_on_clear,
                                    &mut cache.orchestrate_retrigger_pending,
                                );
                            drop(cache);
                            if owed {
                                crate::metrics::record_orchestrate_drive("retrigger_dispatched");
                                spawn_redrive(state, execution_id);
                            }
                            return Ok(0);
                        }
                    }
                }
            };
            let msg = drive_failed(&err_msg);
            warn!(
                execution_id,
                error = %msg,
                "worker-driven: drive returned a deterministic error envelope — \
                 terminating execution as FAILED"
            );
            crate::metrics::record_orchestrate_drive("drive_error");
            let fence = drive_fence::PgLedgers { pool, catalog_id };
            let claim = drive_fence::Claim {
                id: state.snowflake.generate()?,
                origin,
                input: Some(input),
                first_seq: None,
            };
            let failure = write_failure(state, execution_id, catalog_id, trigger_event_id, &msg);
            let outcome = drive_fence::apply_once(&fence, execution_id, claim, failure).await?;
            if !matches!(outcome, drive_fence::Outcome::Done(..)) {
                refused(state, cache, execution_id, is_awaited, outcome).await;
            }
            return Ok(0);
        }
        warn!(
            execution_id,
            "worker-driven: could not decode OrchestrationResult from orchestrate completion \
             (missing output_b64, bad base64, or an error envelope)"
        );
        // noetl/ai-meta#154 Leg A: separate the two causes. `ref_not_found`
        // means the drive result was offloaded and its object is gone — which
        // re-drives forever because this returns Ok(0) with no terminal event.
        // `decode_error` is a malformed payload. Same outcome today, different
        // cause, and only one of them loops.
        crate::metrics::record_orchestrate_drive(if orchestrate_ref_missing {
            "ref_not_found"
        } else {
            "decode_error"
        });
        return Ok(0);
    };

    if is_stale_drive(cache.applied.facts, &result) {
        crate::metrics::record_orchestrate_drive("stale");
        warn!(
            execution_id,
            "worker-driven: drive was computed from an outdated event log; dropped, \
             reconcile will re-drive"
        );
        return Ok(0);
    }

    // Stateless off-server apply (RFC #115 Phase 4 remainder): under
    // `NOETL_STATE_BUILDER=offserver` with a warm execute-time descriptor, the
    // worker built + drove the state from the WAL; applying its result needs only
    // `catalog_id` + `routing` (both from the descriptor) + the playbook —
    // `apply_orchestration_result` issues `result.commands`, it does not read
    // `cache.state`.  So skip the cold-rebuild ENTIRELY (no `noetl.event` read on
    // the apply side of the drive path either).  A cold descriptor falls through
    // to the crash-recovery rebuild below.
    let offserver_apply = if matches!(
        state.config.state_builder,
        crate::config::StateBuilder::Offserver
    ) {
        state
            .exec_descriptors
            .get(execution_id)
            .await
            .filter(|d| d.catalog_id != 0)
    } else {
        None
    };

    let (catalog_id, routing) = if let Some(desc) = offserver_apply {
        crate::metrics::record_orchestrate_drive("applied_stateless");
        (
            desc.catalog_id,
            desc.routing_meta
                .as_ref()
                .map(crate::handlers::execute::CommandRouting::from_started_meta)
                .unwrap_or_default(),
        )
    } else {
        // Cold cache on apply (noetl/ai-meta#104 — off-server-drive × gate
        // crash-recovery).  The orch_cache evicts only on terminal or a reconcile
        // give-up (noetl/ai-meta#315), so a cold slot here usually
        // means the server restarted between dispatching this `__orchestrate__`
        // command and receiving its `call.done` (the off-server round-trip — command bus →
        // worker → drive → call.done — widens that window vs the in-process drive).
        // Dropping the result would strand the execution: no next command is issued,
        // no further real event fires a trigger, and the reconcile poller only
        // re-drives executions still in `active_executions()` (empty after restart).
        // Instead rebuild `WorkflowState` from the durable log — under PUBLISH_ONLY
        // that log is the materializer's projection of the events WAL, the same source
        // the warm trigger reads — so the drive result applies onto consistent
        // committed state.  Idempotent: `apply_orchestration_result` issues commands
        // keyed by deterministic `command_id`, and the cursor counters are gated by
        // the `cursor_issued`/`cursor_completed` id-sets, so a re-applied result is a
        // forward no-op rather than a double-issue.
        if cache.state.is_none() {
            let pool = state.pools.pool_for(execution_id);
            let result_store = crate::services::result_store::ResultStoreService::new(
                pool.clone(),
                state.snowflake.clone(),
            );
            match rebuild_state(
                pool,
                &result_store,
                execution_id,
                state.config.refs_in_state,
            )
            .await
            {
                Ok(r) => {
                    // noetl/server#652: the rebuild's exact count from its own
                    // database snapshot, not a second query that could see
                    // events committed after the fold.
                    cache.last_event_id = r.last_event_id;
                    cache.applied_count = r.folded_count;
                    cache.snapshot_version = r.snapshot_version;
                    cache.snapshot_applied_count = r.snapshot_applied_count;
                    cache.routing_meta = r.routing_meta;
                    cache.state = Some(r.state);
                    crate::metrics::record_orchestrate_drive("cold_rebuild");
                    info!(
                        execution_id,
                        "worker-driven: cold cache on apply — rebuilt WorkflowState from the durable \
                         log before applying (crash-recovery, noetl/ai-meta#104)"
                    );
                }
                Err(e) => {
                    warn!(
                        execution_id,
                        error = %e,
                        "worker-driven: cold cache on apply and rebuild failed; cannot apply \
                         orchestrate result this pass (reconcile will retry)"
                    );
                    crate::metrics::record_orchestrate_drive("cold_rebuild_failed");
                    return Ok(0);
                }
            }
            // A cold descriptor under offserver → re-seed from this recovery
            // rebuild so the next trigger goes stateless again.
            if matches!(
                state.config.state_builder,
                crate::config::StateBuilder::Offserver
            ) {
                let cid = cache.state.as_ref().map(|s| s.catalog_id).unwrap_or(0);
                state
                    .exec_descriptors
                    .seed(execution_id, cid, cache.routing_meta.clone())
                    .await;
            }
        }

        let catalog_id = cache.state.as_ref().map(|s| s.catalog_id).unwrap_or(0);
        if catalog_id == 0 {
            warn!(
                execution_id,
                "worker-driven: cold cache (no catalog_id); cannot apply orchestrate result this pass"
            );
            return Ok(0);
        }
        let routing = cache
            .routing_meta
            .as_ref()
            .map(crate::handlers::execute::CommandRouting::from_started_meta)
            .unwrap_or_default();
        (catalog_id, routing)
    };

    // Phase F R4-3: noetl.catalog is a cluster-wide table.
    let playbook = load_playbook_for_drive(state, catalog_id).await?;

    // Cancelled or finished while the drive was out: nothing more is written.
    let is_over = state
        .exec_descriptors
        .get(execution_id)
        .await
        .is_some_and(|d| d.terminal)
        || cache
            .state
            .as_ref()
            .is_some_and(|ws| ws.state.is_terminal());
    if is_over {
        crate::metrics::record_orchestrate_drive("superseded");
        drop(cache);
        evict_execution(state, execution_id).await;
        return Ok(0);
    }

    let mut commands_generated = 0;
    if has_effects(&result) {
        let fence = drive_fence::PgLedgers {
            pool: state.pools.pool_for(execution_id),
            catalog_id,
        };
        let claim = drive_fence::Claim {
            id: state.snowflake.generate()?,
            origin,
            input: result.input,
            first_seq: stamped_range(&result).map(|(first, _)| first),
        };
        let write = write_result(
            state,
            execution_id,
            catalog_id,
            trigger_event_id,
            &result,
            &playbook,
            &routing,
        );
        match drive_fence::apply_once(&fence, execution_id, claim, write).await? {
            drive_fence::Outcome::Done(commands, on_record) => {
                cache.applied = on_record;
                commands_generated = commands;
            }
            outcome => {
                refused(state, cache, execution_id, is_awaited, outcome).await;
                return Ok(0);
            }
        }
    } else if !is_awaited {
        return Ok(0);
    }
    crate::metrics::record_orchestrate_drive("applied");

    // Evict on a terminal outcome.  `should_complete` covers the normal
    // completion path (the drive emits the terminal event).  `result.state` being
    // terminal also covers a drive that ran on already-terminal worker-built
    // state (RFC #115 Phase 4 remainder: a straggler that triggered a drive after
    // a cancel — the worker's WAL-built state is `Cancelled`, evaluate returns a
    // no-op with `state: Cancelled`) so the slot is freed and not re-driven.
    if result.should_complete || result.state.is_terminal() {
        drop(cache);
        // Terminal: nothing left to re-drive.  Any pending flag dies with the
        // slot.
        evict_execution(state, execution_id).await;
        return Ok(commands_generated);
    }

    // This answer came late, and a newer drive is out. It was dispatched
    // before this one was accepted, so its result is void already: drive again
    // now instead of when it reports.
    let is_replaced = !is_awaited && cache.stop_waiting();

    // noetl/ai-meta#155 — a trigger was dropped while this drive held the
    // in-flight guard.  The guard is now clear and this drive's result has been
    // applied, so re-drive immediately rather than waiting out the 8s reconcile
    // poller.  Taken (not just read) so one clear re-drives once; if the
    // re-drive loses the guard race again it re-records the flag and the next
    // clear picks it up, which terminates because each drive that wins the race
    // advances the head.
    let owed = take_owed_redrive(
        state.config.orch_retrigger_on_clear,
        &mut cache.orchestrate_retrigger_pending,
    );
    drop(cache);
    if owed {
        crate::metrics::record_orchestrate_drive("retrigger_dispatched");
        debug!(
            execution_id,
            "stateless drive: re-driving on in-flight clear (dropped trigger)"
        );
    }
    // One re-drive covers all reasons. Not recursive:
    // `trigger_orchestrator_inner` dispatches a command and returns; it never
    // calls back into this function.
    if owed || is_replaced || ends_a_loop(&result) {
        spawn_redrive(state, execution_id);
    }
    Ok(commands_generated)
}

fn drive_failed(error: &str) -> String {
    format!("Orchestrator drive failed (off-server): {error}")
}

/// The fence refused the result of a worker.
async fn refused<T>(
    state: &AppState,
    mut cache: tokio::sync::MutexGuard<'_, crate::state::ExecOrchState>,
    execution_id: i64,
    is_awaited: bool,
    outcome: drive_fence::Outcome<T>,
) {
    match outcome {
        drive_fence::Outcome::Done(..) => {}
        // The poller comes back; by then the missing rows may have landed.
        drive_fence::Outcome::Behind(on_record) => {
            note_behind(&mut cache, execution_id, on_record);
        }
        drive_fence::Outcome::Void => {
            crate::metrics::record_orchestrate_drive("superseded");
            warn!(
                execution_id,
                "worker-driven: another result was accepted since this drive was dispatched; \
                 dropped"
            );
            // The one that was accepted may not have seen what this drive was
            // dispatched for. If this is an old answer, somebody else knows.
            if is_awaited {
                cache.orchestrate_retrigger_pending = false;
                spawn_redrive(state, execution_id);
            }
        }
        drive_fence::Outcome::Ended => {
            crate::metrics::record_orchestrate_drive("superseded");
            drop(cache);
            evict_execution(state, execution_id).await;
        }
    }
}

/// Claim the owed re-drive, if one is owed and the feature is on.
///
/// **This deliberately COALESCES.** `orchestrate_retrigger_pending` is a single
/// bool per execution, so N triggers dropped while one drive held the in-flight
/// guard produce ONE re-drive when it clears. That is correct — the re-drive
/// recomputes against the current head, so it covers every dropped trigger at
/// once — and it is why `noetl_orchestrate_drive_total{stage="retrigger_recorded"}`
/// is far larger than `{stage="retrigger_dispatched"}` (40,490 vs 2,974 on prod
/// 2026-09-27).
///
/// ⚠ **That ratio is NOT a lost-wakeup rate, and must not be "fixed".** A dropped
/// trigger is covered three ways: this coalesced re-drive, the 8s reconcile
/// poller (`spawn_orchestrator_reconciler`) which re-drives every cached
/// non-terminal execution regardless of this flag, and the in-flight guard's own
/// `IN_FLIGHT_STALE_AFTER` expiry. Reading the ratio as 92.6% loss and forcing an
/// unconditional immediate re-drive would spin: on the `__offserver_retry__` path
/// the precondition (the WAL has caught up) has not changed, so the re-drive
/// fails again instantly. That path's cost is one 8s poller tick, by design.
///
/// Pure so the coalescing is pinned by a test instead of re-derived from metrics.
fn take_owed_redrive(enabled: bool, pending: &mut bool) -> bool {
    enabled && std::mem::take(pending)
}

/// Which `catalog_id` may a terminal `playbook.failed` event be written with,
/// given the one the caller passed and the one resolvable from the queue?
///
/// `None` means REFUSE TO EMIT. The one hard postcondition is that this never
/// returns `Some(0)`: `noetl.event.catalog_id` is
/// `NOT NULL REFERENCES noetl.catalog(catalog_id)` with no `catalog_id = 0`
/// row, so a zero is an event Postgres will reject for ever while it parks the
/// materializer's ordered drain for the whole cluster (see
/// [`emit_playbook_failed`]).
///
/// Pure so the postcondition is testable without a database or an `AppState`.
fn terminal_catalog_id(passed: i64, resolved: Option<i64>) -> Option<i64> {
    match (passed, resolved) {
        (0, Some(id)) if id != 0 => Some(id),
        (0, _) => None,
        (id, _) => Some(id),
    }
}

/// Emit a terminal `playbook.failed` event for an execution that hit a
/// deterministic, non-retryable orchestrator error during evaluate.
///
/// Without this an evaluate failure (invalid template in a step body,
/// unknown step in a `next` arc) leaves only a WARN in the server log
/// and strands the execution in RUNNING forever — no terminal event is
/// ever written.  The list-status aggregation in `list_executions`
/// maps `playbook.failed` -> FAILED, so writing this event resolves the
/// run and surfaces `error` to API readers.  Parented on the trigger
/// event so the causal chain stays intact.
///
/// Returns whether the event was written.
async fn emit_playbook_failed(
    state: &AppState,
    execution_id: i64,
    catalog_id: i64,
    trigger_event_id: i64,
    error: &str,
) -> AppResult<bool> {
    // `noetl.event.catalog_id` is `NOT NULL REFERENCES noetl.catalog(catalog_id)`
    // and there is no `catalog_id = 0` row, so a zero here writes an event that
    // can NEVER be inserted.  Under the publish-only gate that event still
    // reaches the `noetl_events` WAL, where the FK rejection makes the whole
    // batch un-ackable and it redelivers for ever — one such event parks the
    // ordered drain and every other execution's `command.completed` queues
    // behind it.
    //
    // Measured on prod 2026-09-27: five `playbook.failed` events emitted here
    // with `catalog_id = 0` on 2026-09-24 were still looping three days later —
    // 120,545 materializer project errors, 271s of projection lag, a 22s
    // playbook taking 290s, 1,283 executions abandoned.  The drive's own
    // fallback (`.filter(|c| *c != 0).unwrap_or(0)`) was the producer.
    //
    // So: resolve the real id from the command/event queue first, and if it is
    // still unknown, refuse to emit.  Losing one execution's terminal event is
    // strictly better than poisoning the event stream for the whole cluster —
    // and an execution with no `noetl.command` and no `noetl.event` row has
    // nothing for that event to terminate.
    let resolved = if catalog_id == 0 {
        get_catalog_id(state, execution_id, "playbook_failed").await?
    } else {
        None
    };
    let catalog_id = match terminal_catalog_id(catalog_id, resolved) {
        Some(id) => id,
        None => {
            crate::metrics::record_orchestrate_drive("playbook_failed_no_catalog");
            error!(
                execution_id,
                trigger_event_id,
                drive_error = error,
                "cannot emit playbook.failed: catalog_id is 0 and unresolvable from \
                 noetl.command / noetl.event.  Refusing to write an event that violates \
                 event_catalog_id_fkey — such an event is un-insertable and parks the \
                 materializer's ordered drain for the whole cluster."
            );
            return Ok(false);
        }
    };
    let event_id = state.snowflake.generate()?;
    // CQRS write-path chokepoint (#103 2d-3).
    let ev = crate::handlers::event_write::EventRow::new(
        event_id,
        execution_id,
        catalog_id,
        "playbook.failed",
        "FAILED",
        chrono::Utc::now(),
    )
    .with_node("playbook")
    .with_result(serde_json::json!({"status": "FAILED", "context": {"error": error}}))
    .with_meta(serde_json::json!({
        "emitted_by": "orchestrator",
        "reason": "evaluate_error",
        "error": error,
    }))
    .with_parent_event_id(trigger_event_id);
    crate::handlers::event_write::emit_event(state, state.pools.pool_for(execution_id), ev).await?;
    info!(
        execution_id,
        terminal_event = "playbook.failed",
        "Orchestrator evaluate error → execution terminated as FAILED"
    );
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── RFC #104 Phase A — shadow-accept the canonical result URI ────────────

    /// The over-budget `call.done` envelope the worker emits: the canonical
    /// `reference.uri` sits nested under `context.result.reference`, alongside
    /// the legacy `ref`.
    #[test]
    fn find_reference_uri_locates_nested_worker_shape() {
        let result = serde_json::json!({
            "status": "completed",
            "context": {
                "result": {
                    "reference": {
                        "ref": "noetl://execution/325/result/load_next_facility/9001",
                        "uri": "noetl://default/default/results/325/load_next_facility/2/4/1",
                        "extracted": { "rows": 4 }
                    },
                    "context": { "data": { "_ref": "noetl://execution/325/result/load_next_facility/9001" } }
                }
            }
        });
        assert_eq!(
            find_reference_uri(&result),
            Some("noetl://default/default/results/325/load_next_facility/2/4/1")
        );
    }

    /// Top-level (un-wrapped tool result) carries the reference at
    /// `result.reference`.
    #[test]
    fn find_reference_uri_locates_top_level_shape() {
        let result = serde_json::json!({
            "status": "completed",
            "reference": { "uri": "noetl://t_acme/p_gen/results/1/start/0/0/1" }
        });
        assert_eq!(
            find_reference_uri(&result),
            Some("noetl://t_acme/p_gen/results/1/start/0/0/1")
        );
    }

    /// An inline result (no reference) yields nothing — the hook is a no-op.
    #[test]
    fn find_reference_uri_absent_on_inline_result() {
        let result = serde_json::json!({
            "status": "completed",
            "context": { "data": { "rows": [1, 2, 3] } }
        });
        assert_eq!(find_reference_uri(&result), None);
        // A non-`noetl://` `uri` (e.g. an http response field) is ignored.
        let other =
            serde_json::json!({ "context": { "data": { "uri": "https://example.com/x" } } });
        assert_eq!(find_reference_uri(&other), None);
    }

    /// The accept hook classifies a canonical URI and advances the metric.
    #[test]
    fn accept_canonical_result_uri_records_canonical() {
        let before = crate::metrics::result_uri_accept_total()
            .with_label_values(&["canonical"])
            .get();
        let result = serde_json::json!({
            "status": "completed",
            "reference": { "uri": "noetl://default/default/results/7/start/0/0/1" }
        });
        accept_canonical_result_uri(&result, 7);
        let after = crate::metrics::result_uri_accept_total()
            .with_label_values(&["canonical"])
            .get();
        assert_eq!(
            after,
            before + 1,
            "canonical accept must increment the counter"
        );
    }

    /// A malformed `reference.uri` is counted `malformed` and does NOT panic /
    /// fail — Phase A introduces no new failure path.
    #[test]
    fn accept_canonical_result_uri_records_malformed_without_failing() {
        let before = crate::metrics::result_uri_accept_total()
            .with_label_values(&["malformed"])
            .get();
        let result = serde_json::json!({
            "status": "completed",
            "reference": { "uri": "noetl://t/p/results" } // too few segments
        });
        accept_canonical_result_uri(&result, 9);
        let after = crate::metrics::result_uri_accept_total()
            .with_label_values(&["malformed"])
            .get();
        assert_eq!(
            after,
            before + 1,
            "malformed accept must increment the counter"
        );
    }

    // ── RFC #115 Phase 3 — chain-walk state builder ──────────────────────────

    /// Minimal `Event` for the chain-walk ordering tests.
    fn ev(event_id: i64, prev: Option<i64>, event_type: &str) -> crate::db::models::Event {
        // `prev` mirrors the chain link a real walk follows; the builder doesn't
        // store it on `Event` (it's read off the row in `fetch_chain_node`), so
        // it's only used here to reconstruct the walk order.
        let _ = prev;
        crate::db::models::Event {
            id: event_id,
            execution_id: 42,
            catalog_id: 7,
            event_id,
            parent_event_id: None,
            parent_execution_id: None,
            event_type: event_type.to_string(),
            node_id: None,
            node_name: Some("start".to_string()),
            node_type: None,
            status: "ok".to_string(),
            context: None,
            meta: None,
            result: None,
            worker_id: None,
            attempt: None,
            created_at: chrono::DateTime::from_timestamp(event_id, 0).unwrap(),
        }
    }

    #[test]
    fn chain_has_genesis_detects_playbook_started() {
        let with = vec![
            ev(1, None, "playbook_started"),
            ev(2, Some(1), "command.issued"),
        ];
        assert!(chain_has_genesis(&with));
        // A restart-spanning tail (no genesis) must be rejected so the builder
        // falls back to event-scan rather than building a partial state.
        let tail = vec![
            ev(5, None, "command.completed"),
            ev(6, Some(5), "command.issued"),
        ];
        assert!(!chain_has_genesis(&tail));
    }

    #[test]
    fn canonicalize_strips_timestamps_and_sorts_arrays() {
        // Two logically-identical states that differ only in (a) the order of a
        // HashSet-backed array and (b) the non-deterministic wall-clock fields
        // must canonicalize equal — that's what makes the parity check robust to
        // serialization order + the `Utc::now()` created_at fallback.
        let a = serde_json::json!({
            "state": "InProgress",
            "started_at": "2026-06-19T22:56:40Z",
            "steps": { "s1": { "status": "done", "completed_at": "2026-06-19T22:56:41Z",
                               "cursor_completed": ["b", "a", "c"] } }
        });
        let b = serde_json::json!({
            "state": "InProgress",
            "started_at": "2026-06-19T23:03:43Z",   // different clock read
            "steps": { "s1": { "status": "done", "completed_at": "2026-06-19T23:03:44Z",
                               "cursor_completed": ["c", "b", "a"] } } // different set order
        });
        assert_eq!(
            canonicalize_state_json(&a),
            canonicalize_state_json(&b),
            "states differing only in set order + wall-clock fields must canonicalize equal"
        );
        // A real logical difference still survives canonicalization.
        let c = serde_json::json!({ "state": "Completed", "steps": {} });
        assert_ne!(canonicalize_state_json(&a), canonicalize_state_json(&c));
    }

    #[test]
    fn chain_walk_collection_matches_event_scan_order() {
        // Parity by construction: the event-scan path loads events `ORDER BY
        // event_id ASC`; the chain walk collects them head→root (descending) then
        // sorts by `event_id` ASC.  Both must hand `from_events` the identical
        // sequence → identical state.  Here we simulate both orderings and assert
        // the sorted sequences are equal (the builder calls the SAME from_events).
        let scan_order = [
            ev(10, None, "playbook_started"),
            ev(20, Some(10), "command.issued"),
            ev(30, Some(20), "command.completed"),
            ev(40, Some(30), "command.issued"),
        ];
        // The walk collects head(40)→root(10): reverse of scan order.
        let mut walk_collected: Vec<_> = scan_order.iter().rev().cloned().collect();
        walk_collected.sort_by_key(|e| e.event_id);
        let scan_ids: Vec<i64> = scan_order.iter().map(|e| e.event_id).collect();
        let walk_ids: Vec<i64> = walk_collected.iter().map(|e| e.event_id).collect();
        assert_eq!(
            scan_ids, walk_ids,
            "chain-walk sorted order must equal event-scan ORDER BY event_id ASC"
        );

        // And the states `from_events` produces from each ordering are identical.
        let scan_state = crate::engine::state::WorkflowState::from_events(
            &scan_order.iter().map(Into::into).collect::<Vec<_>>(),
        );
        let walk_state = crate::engine::state::WorkflowState::from_events(
            &walk_collected.iter().map(Into::into).collect::<Vec<_>>(),
        );
        assert_eq!(
            serde_json::to_value(&scan_state).unwrap(),
            serde_json::to_value(&walk_state).unwrap(),
            "chain-walk state must equal event-scan state (parity by construction)"
        );
    }

    #[test]
    fn with_ref_accessors_injects_locator_keys() {
        // #115 Phase 1: keep_refs surfaces `_ref`/`_store`/`_uri` on the bounded
        // summary so `{{ step._ref }}` / `{{ step._store }}` resolve without bulk.
        let extracted = serde_json::json!({ "status": "ok", "count": 500 });
        let reference = serde_json::json!({
            "ref": "noetl://execution/1/result/start/9",
            "store": "kv",
            "uri": "noetl://t/p/results/1/start/0/0/1",
            "extracted": {},
        });
        let out = with_ref_accessors(extracted, Some(&reference));
        assert_eq!(
            out["_ref"],
            serde_json::json!("noetl://execution/1/result/start/9")
        );
        assert_eq!(out["_store"], serde_json::json!("kv"));
        assert_eq!(
            out["_uri"],
            serde_json::json!("noetl://t/p/results/1/start/0/0/1")
        );
        // The summary scalars are preserved.
        assert_eq!(out["status"], serde_json::json!("ok"));
        assert_eq!(out["count"], serde_json::json!(500));
    }

    #[test]
    fn with_ref_accessors_preserves_existing_and_skips_non_object() {
        // A worker-provided inline `_ref` wins; a non-object summary is untouched.
        let extracted = serde_json::json!({ "_ref": "worker-set", "x": 1 });
        let reference = serde_json::json!({ "ref": "server-set" });
        let out = with_ref_accessors(extracted, Some(&reference));
        assert_eq!(out["_ref"], serde_json::json!("worker-set"));
        let scalar = serde_json::json!("just-a-string");
        assert_eq!(with_ref_accessors(scalar.clone(), Some(&reference)), scalar);
    }

    fn test_request_skeleton() -> EventRequest {
        EventRequest {
            execution_id: "123".to_string(),
            step: "step1".to_string(),
            event_type: "step.exit".to_string(),
            payload: serde_json::json!({}),
            meta: None,
            worker_id: None,
            result_kind: "data".to_string(),
            result_uri: None,
            event_ids: None,
            actionable: true,
            informative: true,
            event_id: None,
            status: None,
            created_at: None,
        }
    }

    #[test]
    fn test_event_request_defaults() {
        // New canonical field name `event_type`.
        let json = r#"{"execution_id": "123", "step": "step1", "event_type": "step.enter"}"#;
        let request: EventRequest = serde_json::from_str(json).unwrap();

        assert_eq!(request.event_type, "step.enter");
        assert_eq!(request.result_kind, "data");
        assert!(request.actionable);
        assert!(request.informative);
        assert!(request.event_id.is_none());
        assert!(request.status.is_none());
        assert!(request.created_at.is_none());
    }

    #[test]
    fn test_legacy_name_alias_deserializes_into_event_type() {
        // R-1.2 PR-EE-2 back-compat: pre-PR-EE worker / CLI
        // clients send `name` instead of `event_type`.  The
        // alias means they deserialize cleanly without a server
        // restart.
        let json = r#"{"execution_id": "123", "step": "step1", "name": "step.exit"}"#;
        let request: EventRequest = serde_json::from_str(json).unwrap();
        assert_eq!(request.event_type, "step.exit");
    }

    #[test]
    fn test_context_alias_deserializes_into_payload() {
        // Executor producers send the field as `context`; pre-PR
        // clients send `payload`.  Both deserialize into the same
        // field on the server side.
        let json = r#"{
            "execution_id": "123",
            "step": "step1",
            "event_type": "step.exit",
            "context": {"result": 42}
        }"#;
        let request: EventRequest = serde_json::from_str(json).unwrap();
        assert_eq!(request.payload["result"], 42);
    }

    #[test]
    fn test_new_optional_fields_accept_executor_event_shape() {
        // Wire format matching noetl-executor 0.3.1 ExecutorEvent:
        // event_id (snowflake as String), status, created_at, plus
        // the `context` alias.
        let json = r#"{
            "execution_id": "478775660589088776",
            "event_type": "command.completed",
            "step": "fetch_calendar",
            "status": "COMPLETED",
            "created_at": "2026-05-31T03:14:15Z",
            "context": {"items": 42},
            "event_id": "478775660589088777",
            "worker_id": "worker-prod-7",
            "meta": {"attempts": 2}
        }"#;
        let request: EventRequest = serde_json::from_str(json).unwrap();
        assert_eq!(request.event_type, "command.completed");
        assert_eq!(request.event_id.as_deref(), Some("478775660589088777"));
        assert_eq!(request.status.as_deref(), Some("COMPLETED"));
        assert_eq!(request.worker_id.as_deref(), Some("worker-prod-7"));
        assert!(request.created_at.is_some());
    }

    #[test]
    fn test_event_request_accepts_integer_execution_id() {
        // noetl/ai-meta#55 — the Rust worker emits
        // `noetl-events::ExecutorEvent` whose `execution_id` is
        // `i64`, so the wire shape is a JSON integer.  Without the
        // `deserialize_string_or_i64` adapter, strict serde rejects
        // it with "invalid type: integer, expected a string", and
        // every Rust-on-both-ends event emission fails.
        let json = r#"{
            "execution_id": 321079436235509760,
            "step": "start",
            "event_type": "step.start"
        }"#;
        let request: EventRequest = serde_json::from_str(json).unwrap();
        assert_eq!(request.execution_id, "321079436235509760");
        assert_eq!(request.step, "start");
    }

    #[test]
    fn test_event_request_accepts_string_execution_id() {
        // Legacy browser-client wire shape (snowflake as JSON
        // string).  Confirms the lax decoder didn't regress the
        // documented `String` wire format that EE-2 / EE-4 kept
        // for browser JSON-number precision.
        let json = r#"{
            "execution_id": "321079436235509760",
            "step": "start",
            "event_type": "step.start"
        }"#;
        let request: EventRequest = serde_json::from_str(json).unwrap();
        assert_eq!(request.execution_id, "321079436235509760");
    }

    #[test]
    fn test_event_request_accepts_integer_event_id() {
        // event_id is optional + `Option<String>`; the worker emits
        // `Option<i64>` from `noetl-events`.  Same drift as
        // execution_id, same fix.
        let json = r#"{
            "execution_id": "1",
            "step": "s",
            "event_type": "e",
            "event_id": 478775660589088777
        }"#;
        let request: EventRequest = serde_json::from_str(json).unwrap();
        assert_eq!(request.event_id.as_deref(), Some("478775660589088777"));
    }

    #[test]
    fn test_event_request_event_id_null_is_none() {
        // Explicit null should land as None.  Optional decoder
        // sanity check.
        let json = r#"{
            "execution_id": "1",
            "step": "s",
            "event_type": "e",
            "event_id": null
        }"#;
        let request: EventRequest = serde_json::from_str(json).unwrap();
        assert!(request.event_id.is_none());
    }

    #[test]
    fn test_batch_event_request_accepts_integer_execution_id() {
        // BatchEventRequest is the second worker→server inbound
        // type with execution_id on it (the worker uses it for
        // batched event emission).  Same drift as the per-event
        // shape; same lax decoder.
        let json = r#"{
            "execution_id": 321079436235509760,
            "worker_id": "worker-rust-pool-0",
            "events": [
                {
                    "step": "start",
                    "event_type": "step.start"
                }
            ]
        }"#;
        let request: BatchEventRequest = serde_json::from_str(json).unwrap();
        assert_eq!(request.execution_id, "321079436235509760");
        assert_eq!(request.events.len(), 1);
    }

    #[test]
    fn test_event_request_rejects_garbage_execution_id() {
        // The lax decoder should still reject obviously-bogus
        // shapes (arrays, objects, floats) — only `string` and
        // `integer` are valid for a snowflake id field.  Floats
        // are rejected because the precision loss makes them
        // ambiguous (a Pythonish `12345.0` decodes via visit_f64
        // which we don't implement).
        let bogus_shapes = [
            r#"{"execution_id": [1,2,3], "step": "s", "event_type": "e"}"#,
            r#"{"execution_id": {"id": 1}, "step": "s", "event_type": "e"}"#,
        ];
        for json in bogus_shapes {
            let result: std::result::Result<EventRequest, _> = serde_json::from_str(json);
            assert!(result.is_err(), "Expected reject for {}", json);
        }
    }

    // build_result_object — constraint-compliant shape per
    // noetl/server#29.  The DB constraint allows only
    // `status` (required string), `reference` (optional object),
    // `context` (optional object); nothing else.

    #[test]
    fn test_build_result_object_data() {
        let request = EventRequest {
            payload: serde_json::json!({"output": "success"}),
            ..test_request_skeleton()
        };

        let result = build_result_object(&request, "COMPLETED");
        assert_eq!(result["status"], "COMPLETED");
        assert_eq!(result["context"]["output"], "success");
        // No disallowed top-level keys.
        assert!(result.get("kind").is_none());
        assert!(result.get("data").is_none());
        assert!(result.get("reference").is_none());
    }

    #[test]
    fn test_build_result_object_data_with_null_payload_omits_context() {
        let request = EventRequest {
            payload: serde_json::Value::Null,
            ..test_request_skeleton()
        };
        let result = build_result_object(&request, "STARTED");
        assert_eq!(result["status"], "STARTED");
        assert!(
            result.get("context").is_none(),
            "context must not be set when payload is non-object: {result}"
        );
    }

    #[test]
    fn test_build_result_object_data_with_primitive_payload_omits_context() {
        // Constraint: when present, context must be an object.
        // Wrap-it-or-omit-it — we chose omit.
        let request = EventRequest {
            payload: serde_json::json!("just a string"),
            ..test_request_skeleton()
        };
        let result = build_result_object(&request, "RUNNING");
        assert!(result.get("context").is_none());
    }

    #[test]
    fn test_build_result_object_ref() {
        let request = EventRequest {
            result_kind: "ref".to_string(),
            result_uri: Some("gs://bucket/path/to/result".to_string()),
            ..test_request_skeleton()
        };

        let result = build_result_object(&request, "COMPLETED");
        assert_eq!(result["status"], "COMPLETED");
        let reference = &result["reference"];
        assert_eq!(reference["store_tier"], "gcs");
        assert_eq!(reference["logical_uri"], "gs://bucket/path/to/result");
        // No disallowed top-level keys.
        assert!(result.get("kind").is_none());
        assert!(result.get("store_tier").is_none());
        assert!(result.get("logical_uri").is_none());
    }

    #[test]
    fn test_build_result_object_refs() {
        let request = EventRequest {
            result_kind: "refs".to_string(),
            event_ids: Some(vec![100, 200, 300]),
            ..test_request_skeleton()
        };

        let result = build_result_object(&request, "COMPLETED");
        assert_eq!(result["status"], "COMPLETED");
        let reference = &result["reference"];
        assert_eq!(reference["event_ids"][0], 100);
        assert_eq!(reference["total_parts"], 3);
        assert!(
            result.get("event_ids").is_none(),
            "event_ids should be nested under reference, not top-level"
        );
    }

    #[test]
    fn test_build_result_object_constraint_top_level_keys_only() {
        // The DB constraint allows ONLY {status, reference, context}
        // at the top level.  Walk all output shapes and assert none
        // emit anything else.
        let allowed: std::collections::HashSet<&str> =
            ["status", "reference", "context"].iter().copied().collect();

        let cases: Vec<(&str, EventRequest)> = vec![
            (
                "data with object payload",
                EventRequest {
                    payload: serde_json::json!({"k": "v"}),
                    ..test_request_skeleton()
                },
            ),
            (
                "data with null payload",
                EventRequest {
                    payload: serde_json::Value::Null,
                    ..test_request_skeleton()
                },
            ),
            (
                "ref",
                EventRequest {
                    result_kind: "ref".to_string(),
                    result_uri: Some("gs://foo".to_string()),
                    ..test_request_skeleton()
                },
            ),
            (
                "refs",
                EventRequest {
                    result_kind: "refs".to_string(),
                    event_ids: Some(vec![1, 2]),
                    ..test_request_skeleton()
                },
            ),
        ];
        for (label, req) in cases {
            let r = build_result_object(&req, "OK");
            let obj = r.as_object().expect("result must be object");
            for k in obj.keys() {
                assert!(
                    allowed.contains(k.as_str()),
                    "[{label}] disallowed top-level key: {k} (full result: {r})"
                );
            }
            assert_eq!(r["status"], "OK", "[{label}] status must be present");
        }
    }

    #[test]
    fn test_batch_event_item_legacy_name_alias() {
        let json = r#"{"step": "s", "name": "call.done", "payload": {}}"#;
        let item: BatchEventItem = serde_json::from_str(json).unwrap();
        assert_eq!(item.event_type, "call.done");
    }

    #[test]
    fn test_event_response_serialization() {
        let response = EventResponse {
            status: "ok".to_string(),
            event_id: 12345,
            commands_generated: 2,
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("ok"));
        assert!(json.contains("12345"));
    }

    #[test]
    fn test_command_response_serialization() {
        let response = CommandResponse {
            execution_id: 12345,
            node_id: "step1".to_string(),
            node_name: "step1".to_string(),
            action: "python".to_string(),
            context: serde_json::json!({"tool_config": {}}),
            meta: serde_json::json!({"attempt": 1}),
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("step1"));
        assert!(json.contains("python"));
    }

    // ---- EE-4 (noetl/ai-meta#49) wire-compat with noetl-events --------
    //
    // The server's `EventRequest` and the canonical
    // `noetl_events::ExecutorEvent` share a subset of fields that
    // make up the wire envelope every NoETL Rust producer emits.
    // The four tests below pin the round-trip semantics so a future
    // change to either type that breaks compat fails the build
    // here instead of in a kind-validation cycle.

    #[test]
    fn ee4_executor_event_converts_into_event_request() {
        let executor_event = noetl_events::ExecutorEvent {
            execution_id: 478775660589088776,
            event_type: "command.completed".to_string(),
            step: "fetch_calendar".to_string(),
            status: "COMPLETED".to_string(),
            created_at: chrono::DateTime::parse_from_rfc3339("2026-05-31T03:14:15Z")
                .unwrap()
                .with_timezone(&chrono::Utc),
            context: serde_json::json!({"items": 42}),
            event_id: Some(478775660589088777),
            worker_id: Some("worker-prod-7".to_string()),
            meta: Some(serde_json::json!({"attempts": 2})),
        };
        let req: EventRequest = executor_event.clone().into();
        // String wire format for browser precision.
        assert_eq!(req.execution_id, "478775660589088776");
        assert_eq!(req.event_id.as_deref(), Some("478775660589088777"));
        // Shared subset round-trips field-for-field.
        assert_eq!(req.event_type, executor_event.event_type);
        assert_eq!(req.step, executor_event.step);
        assert_eq!(req.status.as_deref(), Some(executor_event.status.as_str()));
        assert_eq!(req.created_at, Some(executor_event.created_at));
        assert_eq!(req.payload, executor_event.context);
        assert_eq!(req.worker_id, executor_event.worker_id);
        assert_eq!(req.meta, executor_event.meta);
        // Server-only fields take handler defaults.
        assert_eq!(req.result_kind, "data");
        assert!(req.result_uri.is_none());
        assert!(req.event_ids.is_none());
        assert!(req.actionable);
        assert!(req.informative);
    }

    #[test]
    fn ee4_event_request_converts_into_executor_event() {
        let req = EventRequest {
            execution_id: "478775660589088776".to_string(),
            step: "fetch_calendar".to_string(),
            event_type: "command.completed".to_string(),
            payload: serde_json::json!({"items": 42}),
            meta: Some(serde_json::json!({"attempts": 2})),
            worker_id: Some("worker-prod-7".to_string()),
            result_kind: "data".to_string(),
            result_uri: None,
            event_ids: None,
            actionable: true,
            informative: true,
            event_id: Some("478775660589088777".to_string()),
            status: Some("COMPLETED".to_string()),
            created_at: Some(
                chrono::DateTime::parse_from_rfc3339("2026-05-31T03:14:15Z")
                    .unwrap()
                    .with_timezone(&chrono::Utc),
            ),
        };
        let ev: noetl_events::ExecutorEvent =
            (&req).try_into().expect("convert with explicit fields");
        assert_eq!(ev.execution_id, 478775660589088776_i64);
        assert_eq!(ev.event_id, Some(478775660589088777_i64));
        assert_eq!(ev.status, "COMPLETED");
        assert_eq!(ev.created_at, req.created_at.unwrap());
        assert_eq!(ev.context, req.payload);
        assert_eq!(ev.worker_id, req.worker_id);
        assert_eq!(ev.meta, req.meta);
    }

    #[test]
    fn ee4_try_from_event_request_fills_defaults_for_missing_status_and_created_at() {
        // Producers that don't stamp `status` / `created_at` are
        // valid on the wire; the conversion must apply the same
        // fallbacks the handler uses, so callers building an
        // `ExecutorEvent` for downstream emit don't see surprises.
        let mut req = test_request_skeleton();
        req.event_type = "command.completed".to_string();
        req.status = None;
        req.created_at = None;
        let ev: noetl_events::ExecutorEvent = (&req).try_into().expect("convert with defaults");
        assert_eq!(ev.status, "COMPLETED"); // name-derived fallback
                                            // created_at falls back to now(); just assert it's non-zero
                                            // and recent enough to be sane.
        let age = chrono::Utc::now() - ev.created_at;
        assert!(age.num_seconds() >= 0 && age.num_seconds() < 60);
    }

    #[test]
    fn ee4_try_from_event_request_rejects_non_numeric_execution_id() {
        // The wire shape is "stringified i64".  Anything else is a
        // bug at the producer; the conversion surfaces it instead of
        // silently dropping the event into the log with execution_id=0.
        let req = EventRequest {
            execution_id: "not-a-number".to_string(),
            ..test_request_skeleton()
        };
        let err = noetl_events::ExecutorEvent::try_from(&req).unwrap_err();
        assert!(
            err.to_string().contains("execution_id"),
            "error should mention the field name: {err}"
        );
    }

    // --- noetl/ai-meta#113: offloaded OrchestrationResult recovery ---

    #[test]
    fn find_output_b64_walks_nested_inline_payload() {
        // Inline (under-budget) drive: `output_b64` nests inside the
        // call.done result envelope.
        let payload = serde_json::json!({
            "command_id": "c1",
            "result": { "status": "COMPLETED", "context": { "data": {
                "output_b64": "aGVsbG8=", "flush": { "errors": [] }
            }}}
        });
        assert_eq!(find_output_b64(&payload), Some("aGVsbG8="));
    }

    #[test]
    fn find_noetl_ref_finds_durable_ref_when_inline_absent() {
        // Offloaded (over-budget) drive: no `output_b64`, only the durable
        // `reference.ref` URI — exactly the noetl/ai-meta#113 shape the worker
        // emits from `build_call_done_result`'s durable path.
        let payload = serde_json::json!({
            "command_id": "c1",
            "result": {
                "status": "COMPLETED",
                "context": { "data": { "_ref": "noetl://execution/9/result/__orchestrate__/1" } },
                "reference": {
                    "kind": "result_ref",
                    "ref": "noetl://execution/9/result/__orchestrate__/2",
                    "store": "db"
                }
            }
        });
        assert_eq!(find_output_b64(&payload), None);
        // Matches the durable `ref` (not the `_ref` navigation hint).
        assert_eq!(
            find_noetl_ref(&payload),
            Some("noetl://execution/9/result/__orchestrate__/2")
        );
    }

    #[test]
    fn find_noetl_ref_ignores_non_noetl_and_shm_only_reference() {
        // Degraded shm-only path carries an `arrow_ipc` hint with no resolvable
        // `noetl://` ref — the server can't read another node's shm, so it must
        // not mistake a non-URI string for a durable ref.
        let payload = serde_json::json!({
            "result": { "status": "COMPLETED", "reference": {
                "kind": "arrow_ipc", "shm_name": "noetl-shm-abc", "byte_length": 42
            }}
        });
        assert_eq!(find_noetl_ref(&payload), None);
    }

    #[test]
    fn decode_orchestration_result_round_trips_b64_json() {
        use base64::Engine;
        // A minimal OrchestrationResult JSON, base64-wrapped exactly as the
        // worker wraps the plug-in's output bytes.
        let or_json = serde_json::json!({
            "state": "completed",
            "commands": [],
            "should_complete": true,
            "events_to_emit": []
        });
        let b64 =
            base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(&or_json).unwrap());
        let decoded = decode_orchestration_result(Some(&b64))
            .expect("valid base64 + JSON decodes to an OrchestrationResult");
        assert!(decoded.should_complete);
        assert!(decoded.commands.is_empty());

        // None / garbage / non-result JSON → None (the error-envelope path).
        assert!(decode_orchestration_result(None).is_none());
        assert!(decode_orchestration_result(Some("not base64!!!")).is_none());
        let not_a_result =
            base64::engine::general_purpose::STANDARD.encode(b"{\"unexpected\":true}");
        assert!(decode_orchestration_result(Some(&not_a_result)).is_none());
    }

    #[test]
    fn decode_orchestrate_error_extracts_drive_error_envelope() {
        // noetl/ai-meta#123: the off-server drive returns `{"error": "..."}` when
        // `evaluate_state` fails (e.g. a non-iterable loop `in:`).  The server
        // must recognise it so it can terminate the run as FAILED instead of
        // silently no-op'ing on an undecodable result.
        use base64::Engine;
        let envelope = serde_json::json!({
            "error": "evaluate_state: Validation error: loop step 'process': \
                      Loop expression '{{ workload.batch_slots }}' did not evaluate to an \
                      iterable (got null)"
        });
        let b64 = base64::engine::general_purpose::STANDARD
            .encode(serde_json::to_vec(&envelope).unwrap());
        let msg = decode_orchestrate_error(Some(&b64))
            .expect("envelope decodes to its message")
            .error;
        assert!(msg.contains("did not evaluate to an iterable"), "{msg}");
        assert!(msg.contains("process"), "{msg}");

        // A real OrchestrationResult is NOT an error envelope → None (stays on the
        // success path, never mis-classified as a failure).
        let or_json = serde_json::json!({
            "state": "completed", "commands": [], "should_complete": true, "events_to_emit": []
        });
        let or_b64 =
            base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(&or_json).unwrap());
        assert!(decode_orchestrate_error(Some(&or_b64)).is_none());

        // Transient decode misses (None / bad base64 / empty error) stay on the
        // benign re-drive path, NOT the terminal-fail path.
        assert!(decode_orchestrate_error(None).is_none());
        assert!(decode_orchestrate_error(Some("not base64!!!")).is_none());
        let empty_err = base64::engine::general_purpose::STANDARD.encode(b"{\"error\":\"\"}");
        assert!(decode_orchestrate_error(Some(&empty_err)).is_none());
    }
}

/// The orchestrator's snapshot-write gate, as a pure function
/// (noetl/ai-meta#265 G4).
///
/// Extracted from `trigger_orchestrator_inner` so the coverage labels can be
/// TESTED. The end-to-end path is not reachable in the kind gate — that cluster
/// carries a large command backlog and its executions do not arrive here — and a
/// counter that has never once fired is indistinguishable from a counter that
/// cannot fire. Pinning the series at 0 proves it exists; these tests prove it
/// would carry the right label.
///
/// `None` means the gate OPENS and a snapshot is written. Exactly one reason
/// fires per pass, in evaluation order, so the labels sum to the number of
/// passes and the ratio `written / total` is the tier's coverage denominator.
///
/// The interval is a count of EVENTS applied since the last persisted
/// snapshot: `applied_count - applied_at_snapshot` (the cache's
/// `snapshot_applied_count`). It is never an event-id distance: ids are
/// snowflakes (ms timestamp << 22), so two events 1 ms apart already differ by
/// more than 4 million and an id-based interval almost never held a write back.
pub(crate) fn snapshot_gate_outcome(
    projector_owns_snapshot: bool,
    total: Option<i64>,
    applied_count: i64,
    applied_at_snapshot: i64,
    interval: i64,
    has_state: bool,
) -> Option<&'static str> {
    if projector_owns_snapshot {
        Some("skipped_projector_owns")
    } else if total != Some(applied_count) {
        Some("skipped_unsettled")
    } else if applied_count.saturating_sub(applied_at_snapshot) < interval {
        Some("skipped_interval")
    } else if !has_state {
        Some("skipped_no_state")
    } else {
        None
    }
}

#[cfg(test)]
mod owed_redrive_tests {
    use super::take_owed_redrive;

    /// The coalescing is the CONTRACT, not a bug.
    ///
    /// Many dropped triggers become one re-drive, because the re-drive recomputes
    /// against the current head and so covers all of them. This is why
    /// `retrigger_recorded` (40,490 on prod) dwarfs `retrigger_dispatched`
    /// (2,974) — a ratio that reads like a 92.6% lost-wakeup rate and is not one.
    /// Pinned here so nobody "fixes" it into an immediate-re-drive spin.
    #[test]
    fn many_dropped_triggers_coalesce_into_one_redrive() {
        let mut pending = false;
        for _ in 0..40 {
            pending = true; // 40 triggers dropped while a drive held the guard
        }
        assert!(
            take_owed_redrive(true, &mut pending),
            "an owed re-drive must be claimed when the guard clears"
        );
        assert!(
            !take_owed_redrive(true, &mut pending),
            "and claimed ONCE — the flag is taken, not read, so one clear cannot \
             dispatch twice"
        );
    }

    /// Nothing owed, nothing dispatched — the common case, and the positive
    /// control: without it, `fn take_owed_redrive(..) -> true` would satisfy the
    /// test above while re-driving on every single guard clear.
    #[test]
    fn nothing_is_claimed_when_nothing_was_dropped() {
        let mut pending = false;
        assert!(!take_owed_redrive(true, &mut pending));
    }

    /// The feature gate wins, and must not consume the flag — flipping
    /// `NOETL_ORCH_RETRIGGER_ON_CLEAR` off is a revert, and a revert that silently
    /// ate pending state would not be one.
    #[test]
    fn the_gate_short_circuits_without_consuming() {
        let mut pending = true;
        assert!(!take_owed_redrive(false, &mut pending));
        assert!(
            pending,
            "a disabled gate must leave the flag alone, so re-enabling resumes \
             correctly instead of having lost a wakeup"
        );
    }
}

#[cfg(test)]
mod terminal_catalog_id_tests {
    use super::terminal_catalog_id;

    /// The postcondition that matters: **never `Some(0)`**.
    ///
    /// `noetl.event.catalog_id` is `NOT NULL REFERENCES noetl.catalog(catalog_id)`
    /// and no `catalog_id = 0` row exists, so a zero is an event Postgres will
    /// reject on every redelivery — for ever — while it holds the head of the
    /// materializer's ordered drain.  On prod (2026-09-27) five such
    /// `playbook.failed` events from 2026-09-24 were still looping three days
    /// later: 120,545 project errors, 271s of projection lag, a 22s playbook
    /// taking 290s, 1,283 executions abandoned by the reconcile poller.
    ///
    /// Exhaustive over the interesting shapes of both inputs, so no combination
    /// can sneak a zero through.
    #[test]
    fn a_zero_catalog_id_is_never_emitted() {
        for passed in [0i64, 1, 717_028_015_384_821_801, -1] {
            for resolved in [None, Some(0i64), Some(1), Some(717_028_015_384_821_801)] {
                assert_ne!(
                    terminal_catalog_id(passed, resolved),
                    Some(0),
                    "passed={passed} resolved={resolved:?} would emit an event that \
                     violates event_catalog_id_fkey and parks the drain for the cluster"
                );
            }
        }
    }

    /// The positive control: without it, `fn terminal_catalog_id(_,_) -> None`
    /// passes the postcondition above while silently swallowing every terminal
    /// event — an execution stuck at RUNNING for ever, which is the
    /// noetl/ai-meta#123 regression this function must not reintroduce.
    #[test]
    fn a_known_catalog_id_is_always_emitted() {
        assert_eq!(terminal_catalog_id(42, None), Some(42));
        assert_eq!(terminal_catalog_id(42, Some(0)), Some(42));
        // A caller that passed nothing but whose execution IS resolvable still
        // gets its terminal event — the drive's cold-descriptor case.
        assert_eq!(terminal_catalog_id(0, Some(99)), Some(99));
    }

    /// Refusal is reserved for the one case where there is no usable id at all.
    #[test]
    fn refusal_is_only_for_a_genuinely_unknown_catalog() {
        assert_eq!(terminal_catalog_id(0, None), None);
        assert_eq!(terminal_catalog_id(0, Some(0)), None);
    }
}

#[cfg(test)]
mod snapshot_gate_tests {
    use super::snapshot_gate_outcome;

    /// The gate opens only when everything lines up.
    ///
    /// The positive control: without it every assertion below is satisfied by a
    /// function that never opens, which would make the coverage denominator
    /// read 0% forever and look like a finding about the platform.
    #[test]
    fn the_gate_opens_when_settled_and_past_the_interval() {
        assert_eq!(
            snapshot_gate_outcome(false, Some(500), 500, 0, 500, true),
            None
        );
    }

    /// THE FINDING THIS COUNTER EXISTS FOR. A short execution never has its
    /// throttled consistency COUNT land in the same pass, so `total` and
    /// `applied_count` do not coincide and no snapshot is ever written — which
    /// is why "0 divergences" over such a population means nothing.
    #[test]
    fn an_unsettled_pass_is_the_dominant_skip_on_short_executions() {
        assert_eq!(
            snapshot_gate_outcome(false, None, 13, 0, 500, true),
            Some("skipped_unsettled")
        );
        assert_eq!(
            snapshot_gate_outcome(false, Some(12), 13, 0, 500, true),
            Some("skipped_unsettled")
        );
    }

    #[test]
    fn each_skip_reason_is_distinguishable() {
        assert_eq!(
            snapshot_gate_outcome(true, Some(600), 600, 0, 500, true),
            Some("skipped_projector_owns")
        );
        assert_eq!(
            snapshot_gate_outcome(false, Some(10), 10, 0, 500, true),
            Some("skipped_interval")
        );
        assert_eq!(
            snapshot_gate_outcome(false, Some(600), 600, 0, 500, false),
            Some("skipped_no_state")
        );
    }

    /// `applied_count - applied_at_snapshot` saturates: a base above the count
    /// (a negative delta) holds the write back, and extreme inputs cannot
    /// overflow or panic; a saturated delta still opens a settled pass.
    #[test]
    fn the_interval_delta_saturates() {
        assert_eq!(
            snapshot_gate_outcome(false, Some(100), 100, 600, 500, true),
            Some("skipped_interval")
        );
        assert_eq!(
            snapshot_gate_outcome(false, Some(i64::MIN), i64::MIN, i64::MAX, 500, true),
            Some("skipped_interval")
        );
        assert_eq!(
            snapshot_gate_outcome(false, Some(i64::MAX), i64::MAX, i64::MIN, 500, true),
            None
        );
        assert_eq!(
            snapshot_gate_outcome(false, Some(i64::MAX), i64::MAX, i64::MIN, i64::MAX, true),
            None,
            "a delta saturated at i64::MAX meets an interval of i64::MAX"
        );
        assert_eq!(
            snapshot_gate_outcome(false, None, i64::MAX, i64::MIN, 500, true),
            Some("skipped_unsettled")
        );
    }

    /// Every label the gate can emit must be pinned, and nothing else.
    ///
    /// A pinned set that omits one value reintroduces the absent-series bug on
    /// exactly that value while the rest read 0 and look complete.
    #[test]
    fn every_gate_label_is_pinned() {
        let emitted = [
            snapshot_gate_outcome(true, Some(1), 1, 0, 1, true),
            snapshot_gate_outcome(false, None, 1, 0, 1, true),
            snapshot_gate_outcome(false, Some(1), 1, 1, 1, true),
            snapshot_gate_outcome(false, Some(1), 1, 0, 1, false),
        ];
        for e in emitted {
            let label = e.expect("each of these inputs must skip");
            assert!(
                crate::metrics::EHDB_PROJECTION_SNAPSHOT_GATE_OUTCOMES.contains(&label),
                "{label} is emitted by the gate but not pinned; its series would be \
                 absent until it fires"
            );
        }
        // …and `written`, the one the open path records.
        assert!(crate::metrics::EHDB_PROJECTION_SNAPSHOT_GATE_OUTCOMES.contains(&"written"));
        assert_eq!(
            crate::metrics::EHDB_PROJECTION_SNAPSHOT_GATE_OUTCOMES.len(),
            emitted.len() + 1,
            "the pinned set must be exactly the four skips plus `written`"
        );
    }
}

#[cfg(test)]
mod reconcile_cap_tests {
    use super::{
        reconcile_decision, reconcile_give_up_by_time, MIN_POLLS_BEFORE_TIMED_GIVE_UP,
        RECONCILE_INTERVAL,
    };
    use crate::state::{DriveTombstones, TombstoneReason};

    /// ⭐ The property #315 is actually about: a fixed set of stuck executions
    /// must DECAY TO ZERO under the cap, not oscillate forever.
    ///
    /// This models the shipped loop: `reconcile_decision` decides, and on
    /// give-up the slot is evicted — which is precisely what used to destroy the
    /// counter. The tombstone is what survives that eviction.
    ///
    /// ⚠ Without the tombstone this test does not merely fail, it never
    /// terminates in the meaningful sense: the set stays at its original size
    /// for any number of rounds. The bounded round count makes that a loud
    /// failure rather than a hang.
    #[test]
    fn a_stuck_set_decays_to_zero_under_the_cap() {
        const CAP: u32 = 225;
        const STUCK: i64 = 43; // the population measured in prod
        let tombs = DriveTombstones::default();
        // Per-execution noop budget, destroyed on eviction exactly like the slot.
        let mut budget: std::collections::HashMap<i64, u32> =
            (0..STUCK).map(|i| (i, 0u32)).collect();

        let mut drives: std::collections::HashMap<i64, usize> = Default::default();
        let mut still_driven = STUCK as usize;
        let mut rounds = 0u32;
        while still_driven > 0 {
            rounds += 1;
            assert!(
                rounds <= CAP * 4,
                "after {rounds} polls {still_driven} executions are STILL being \
                 re-driven — the set is not decaying; this is the sawtooth"
            );
            still_driven = 0;
            for id in 0..STUCK {
                // The shipped guard: a poller tick never re-drives a tombstoned id.
                if tombs.get(id).is_some() {
                    continue;
                }
                still_driven += 1;
                *drives.entry(id).or_insert(0) += 1;
                let before = *budget.get(&id).unwrap_or(&0);
                let (n, give_up) = reconcile_decision(false, before, CAP);
                budget.insert(id, n);
                if give_up {
                    tombs.mark(id, TombstoneReason::GaveUp);
                    budget.remove(&id); // eviction destroys the counter
                }
            }
        }
        let max_drives = drives.values().copied().max().unwrap_or(0);
        assert_eq!(
            tombs.len(),
            STUCK as usize,
            "every stuck execution must end tombstoned"
        );
        // The bound that matters: NO execution is driven more than the cap.
        // `rounds` is CAP+1 because the final round is the one that observes
        // zero still-driven — the 225th drive is what trips the cap.
        assert_eq!(
            rounds,
            CAP + 1,
            "decay took {rounds} rounds; expected {} drives plus one round to \
             observe zero",
            CAP
        );
        assert!(
            max_drives <= CAP as usize,
            "an execution was driven {max_drives} times against a cap of {CAP} — \
             the budget is being reset, which is the sawtooth"
        );
    }

    /// ⭐⭐ The test that would have caught the half-fix: decay must hold **while
    /// the orch_cache slot is being evicted**, which is what production does.
    ///
    /// The first version of this fix moved only the give-up RECORD out of the
    /// slot and left the budget inside. Six `orch_cache.evict` sites then reset
    /// it every time, so the cap never fired. Deployed to prod it changed
    /// nothing measurable in 47 minutes: `giveup=0`, `tombstone=0`, and
    /// `offserver_retry` 473 -> 787 (~21/min, unchanged from pre-fix).
    ///
    /// This models that: the slot is evicted on EVERY poll. If the budget lives
    /// in the slot the loop never terminates; the bounded round count turns that
    /// into a loud failure instead of a hang.
    #[test]
    fn decay_survives_orch_cache_eviction_on_every_poll() {
        const CAP: u32 = 225;
        const STUCK: i64 = 43;
        let tombs = DriveTombstones::default();

        let mut still_driven = STUCK as usize;
        let mut rounds = 0u32;
        while still_driven > 0 {
            rounds += 1;
            assert!(
                rounds <= CAP * 4,
                "after {rounds} polls {still_driven} executions are STILL driven — \
                 the budget is being reset by eviction, which is exactly what the \
                 half-fix did in production"
            );
            still_driven = 0;
            for id in 0..STUCK {
                if tombs.get(id).is_some() {
                    continue;
                }
                still_driven += 1;
                // The budget is read from the eviction-surviving store...
                let before = tombs.noops(id);
                let (n, give_up) = reconcile_decision(false, before, CAP);
                tombs.set_noops(id, n);
                if give_up {
                    tombs.mark(id, TombstoneReason::GaveUp);
                }
                // ...and the slot is evicted every single poll. This is the line
                // that kills the half-fix and leaves this one standing.
            }
        }
        assert_eq!(tombs.len(), STUCK as usize, "all must end tombstoned");
        assert_eq!(rounds, CAP + 1, "decay must still take exactly the cap");
        assert_eq!(
            tombs.budget_len(),
            0,
            "budgets must be freed once the tombstone is set"
        );
    }

    /// ⚠⚠ The THIRD place this same defect hid, and the one that shipped.
    ///
    /// `dispatch_offserver_stateless_drive` calls `clear()` for every real event
    /// — as the `else if` CONDITION, so it runs whether or not a tombstone
    /// exists — and `clear()` used to drop the budget along with the tombstone.
    /// A single event anywhere in a 225-poll window therefore reset the count to
    /// zero.
    ///
    /// Measured in prod 2026-09-24, 34 minutes after noetl/ai-meta#462 shipped:
    /// `retrigger_recorded` ran at 79.6/min across ~101 in-flight executions —
    /// one real event per execution every ~76s — against a budget needing 1800s
    /// of quiet. `reconcile_giveup` stayed 0 and `offserver_retry` held 24.7/min,
    /// its pre-deploy rate. The cap could not be reached by construction.
    ///
    /// A real event is NOT progress. Progress is an applied drive, which zeroes
    /// the budget through `reconcile_decision(advanced = true)`. An execution
    /// that keeps receiving events and still never advances is the exact
    /// population the cap exists to bound.
    #[test]
    fn decay_survives_a_real_event_that_does_not_advance() {
        const CAP: u32 = 225;
        // Prod cadence: a real event roughly every 9-10 polls of the 8s loop.
        const REAL_EVENT_EVERY: u32 = 10;
        const ID: i64 = 7;
        let tombs = DriveTombstones::default();

        let mut rounds = 0u32;
        let mut real_events = 0u32;
        while tombs.get(ID).is_none() {
            rounds += 1;
            assert!(
                rounds <= CAP * 4,
                "after {rounds} polls ({real_events} real events) the execution is \
                 STILL being driven — a real event that did not advance it refilled \
                 the budget, which is exactly what shipped in noetl/ai-meta#462"
            );
            // A real event arrives and does NOT advance the execution.
            if rounds.is_multiple_of(REAL_EVENT_EVERY) {
                tombs.clear(ID);
                real_events += 1;
            }
            let before = tombs.noops(ID);
            let (n, give_up) = reconcile_decision(false, before, CAP);
            tombs.set_noops(ID, n);
            if give_up {
                tombs.mark(ID, TombstoneReason::GaveUp);
            }
        }
        assert_eq!(
            rounds, CAP,
            "the cap must still be reached in exactly {CAP} polls despite \
             {real_events} intervening real events"
        );
        assert!(
            real_events > 0,
            "the test must actually have delivered events"
        );
    }

    /// ⭐ POSITIVE CONTROL for the change above: `clear()` must still perform the
    /// self-heal it exists for — dropping the TOMBSTONE — even though it no
    /// longer drops the budget. Without this, "preserve the budget" could be
    /// satisfied by making `clear()` do nothing at all.
    #[test]
    fn clear_still_drops_the_tombstone_while_preserving_the_budget() {
        let tombs = DriveTombstones::default();
        tombs.set_noops(11, 100);
        tombs.mark(11, TombstoneReason::GaveUp);
        assert!(tombs.get(11).is_some());
        // mark() frees the budget; the execution then resumes on a real event.
        tombs.set_noops(11, 100);
        assert!(
            tombs.clear(11),
            "a real event must still clear the tombstone"
        );
        assert!(
            tombs.get(11).is_none(),
            "self-heal must survive this change"
        );
        assert_eq!(
            tombs.noops(11),
            100,
            "but the no-progress budget must NOT be refilled by that event"
        );
    }

    /// ⭐ POSITIVE CONTROL. Without it the test above would pass on a tombstone
    /// that swallowed everything, including executions that are making progress.
    #[test]
    fn an_advancing_execution_is_never_tombstoned() {
        const CAP: u32 = 225;
        let tombs = DriveTombstones::default();
        let mut budget = 0u32;
        for _ in 0..(CAP * 3) {
            let (n, give_up) = reconcile_decision(true, budget, CAP); // advanced
            budget = n;
            assert!(!give_up, "a progressing execution must never hit the cap");
        }
        assert!(
            tombs.is_empty(),
            "a progressing execution must never be tombstoned"
        );
    }

    /// The self-heal the give-up comment promised, made deliberate: a REAL event
    /// clears the tombstone; a poller tick does not.
    #[test]
    fn a_real_event_clears_a_tombstone_and_a_poller_tick_does_not() {
        let tombs = DriveTombstones::default();
        tombs.mark(7, TombstoneReason::GaveUp);
        assert!(tombs.get(7).is_some());
        assert!(!tombs.clear(9), "clearing an unmarked id must report false");
        assert!(
            tombs.get(7).is_some(),
            "an unrelated clear must not resurrect it"
        );
        assert!(tombs.clear(7), "a real event must clear it");
        assert!(tombs.get(7).is_none(), "and it must then be drivable again");
    }

    /// The bound the original eviction existed to provide is preserved.
    #[test]
    fn tombstones_are_bounded_and_evict_oldest_first() {
        let tombs = DriveTombstones::with_capacity(3);
        for id in 1..=5 {
            tombs.mark(id, TombstoneReason::Terminal);
        }
        assert_eq!(tombs.len(), 3, "the set must stay bounded");
        assert!(tombs.get(1).is_none(), "oldest must be evicted first");
        assert!(tombs.get(5).is_some(), "newest must be retained");
    }

    // =======================================================================
    // noetl/ai-meta#315 — the reconcile poller must stop re-driving an
    // execution that cannot advance.
    // =======================================================================

    #[test]
    fn a_stuck_execution_is_eventually_given_up_on() {
        // The 2026-09-01 shape: the WAL chain can never complete, so every poll
        // is a no-op and the re-drive is forever.
        const CAP: u32 = 5;
        let mut noops = 0;
        let mut gave_up_at = None;
        for poll in 1..=50 {
            let (n, give_up) = reconcile_decision(false, noops, CAP);
            noops = n;
            if give_up {
                gave_up_at = Some(poll);
                break;
            }
        }
        assert_eq!(
            gave_up_at,
            Some(CAP as i32),
            "the poller must stop at the cap; unbounded re-driving is what pinned the \
             system pool at lag 78-86 and took a burst from p50 199ms to 1997ms"
        );
    }

    #[test]
    fn positive_control_a_healthy_straggler_is_still_re_driven() {
        // ⚠ The control that makes the cap safe rather than merely quiet. The
        // poller exists to rescue executions that got stuck behind a missed
        // straggler; a cap that also stopped driving THOSE would trade a
        // performance bug for a correctness one, and would look identical on
        // the give-up metric.
        const CAP: u32 = 5;
        let mut noops = 0;
        for _ in 0..100 {
            // Four quiet polls, then real progress — repeatedly.
            for _ in 0..(CAP - 1) {
                let (n, give_up) = reconcile_decision(false, noops, CAP);
                assert!(!give_up, "gave up on an execution that keeps advancing");
                noops = n;
            }
            let (n, give_up) = reconcile_decision(true, noops, CAP);
            assert!(!give_up);
            assert_eq!(n, 0, "progress must reset the budget, not merely pause it");
            noops = n;
        }
    }

    #[test]
    fn the_cap_is_consecutive_not_cumulative() {
        // A long-running execution accrues plenty of quiet polls over its life.
        // If the counter were cumulative it would eventually give up on a
        // perfectly healthy execution — a slow leak that only bites the longest
        // jobs, which are the ones least able to afford it.
        const CAP: u32 = 3;
        let mut noops = 0;
        for _ in 0..1000 {
            let (n, _) = reconcile_decision(false, noops, CAP);
            noops = n;
            let (n, give_up) = reconcile_decision(true, noops, CAP);
            assert!(!give_up);
            noops = n;
        }
        assert_eq!(noops, 0);
    }

    #[test]
    fn negative_control_cap_zero_never_gives_up() {
        // `0` is the documented escape hatch back to the pre-fix behaviour. It
        // also proves the tests above are measuring the cap and not something
        // else about the helper.
        let mut noops = 0;
        for _ in 0..100_000 {
            let (n, give_up) = reconcile_decision(false, noops, 0);
            assert!(!give_up, "cap=0 must restore unbounded re-driving");
            noops = n;
        }
        assert!(noops > 0);
    }

    #[test]
    fn the_counter_cannot_overflow_into_giving_up_early() {
        // saturating_add, so a pathological count parks at u32::MAX rather than
        // wrapping to 0 and silently restarting the budget.
        let (n, give_up) = reconcile_decision(false, u32::MAX, u32::MAX);
        assert_eq!(n, u32::MAX);
        assert!(give_up);
    }

    /// A guard that the poller actually CONSULTS the cap.
    ///
    /// The helper is pure and easy to test, which is exactly why it could end up
    /// thoroughly tested and never called — leaving the loop unbounded while
    /// every test passed.
    #[test]
    fn the_poller_actually_calls_the_decision() {
        let src = include_str!("events.rs");
        let start = src
            .find("pub fn spawn_orchestrator_reconciler(")
            .expect("reconciler not found — this guard is anchored on its name");
        let body = &src[start..];
        let mut depth = 0i32;
        let mut end = body.len();
        for (i, c) in body.char_indices() {
            if c == '{' {
                depth += 1;
            } else if c == '}' {
                depth -= 1;
                if depth == 0 {
                    end = i;
                    break;
                }
            }
        }
        let body = &body[..end];
        assert!(
            body.contains("reconcile_decision("),
            "the reconcile poller does not consult reconcile_decision — the cap is \
             implemented and tested but unreachable, which is indistinguishable from \
             not having it (noetl/ai-meta#315)"
        );
        assert!(
            body.contains("orch_cache.evict(execution_id)"),
            "giving up must actually evict, or the entry stays in an unbounded map and \
             is re-driven again on the next tick"
        );
        assert!(
            body.contains("reconcile_give_up_by_time(") && body.contains("give_up || by_time"),
            "the poller does not consult the TIME cap, so a slow tick stretches the \
             poll cap without bound again (noetl/ai-meta#315: ~299 s ticks made 225 \
             polls ~18.7 h)"
        );
    }

    /// Ticks as prod measured them (~299 s): the poll cap alone would take 225
    /// polls (~18.7 h); the time cap fires once the streak has lasted
    /// `cap × 8 s` = 30 min — at poll 8.
    #[test]
    fn the_time_cap_fires_when_ticks_are_slow() {
        use std::time::Duration;
        const CAP: u32 = 225;
        let tick = Duration::from_secs(299);
        let mut noops = 0;
        let mut fired_at = None;
        for poll in 1..=CAP {
            let (n, by_polls) = reconcile_decision(false, noops, CAP);
            noops = n;
            let quiet = tick * (n - 1); // the streak began at the first no-op
            if by_polls || reconcile_give_up_by_time(CAP, n, quiet, RECONCILE_INTERVAL) {
                fired_at = Some(poll);
                break;
            }
        }
        assert_eq!(
            fired_at,
            Some(8),
            "1800 s of streak is 7 ticks after the first no-op"
        );
    }

    /// At the designed 8 s tick the time cap never fires before the poll cap —
    /// nothing changes for a healthy poller.
    #[test]
    fn at_the_designed_tick_the_time_cap_is_not_earlier() {
        const CAP: u32 = 225;
        for n in 1..CAP {
            let quiet = RECONCILE_INTERVAL * (n - 1);
            assert!(
                !reconcile_give_up_by_time(CAP, n, quiet, RECONCILE_INTERVAL),
                "time cap fired at poll {n}, before the poll cap"
            );
        }
    }

    #[test]
    fn the_time_cap_needs_a_minimum_of_polls_and_respects_cap_zero() {
        use std::time::Duration;
        let forever = Duration::from_secs(10 * 24 * 3600);
        let min = MIN_POLLS_BEFORE_TIMED_GIVE_UP;
        assert!(!reconcile_give_up_by_time(
            225,
            min - 1,
            forever,
            RECONCILE_INTERVAL
        ));
        assert!(reconcile_give_up_by_time(
            225,
            min,
            forever,
            RECONCILE_INTERVAL
        ));
        assert!(!reconcile_give_up_by_time(
            0,
            1000,
            forever,
            RECONCILE_INTERVAL
        ));
    }

    /// The streak's start survives increments and is cleared with the budget.
    #[test]
    fn the_streak_start_is_kept_across_polls_and_cleared_with_the_budget() {
        let t = crate::state::DriveTombstones::default();
        assert_eq!(t.quiet_for(7), None);
        t.set_noops(7, 1);
        std::thread::sleep(std::time::Duration::from_millis(40));
        t.set_noops(7, 2);
        let q = t.quiet_for(7).unwrap();
        assert!(
            q >= std::time::Duration::from_millis(40),
            "the second poll restarted the streak clock: {q:?}"
        );
        t.set_noops(7, 0);
        assert_eq!(t.quiet_for(7), None, "progress must clear the streak");
        t.set_noops(7, 1);
        t.mark(7, crate::state::TombstoneReason::GaveUp);
        assert_eq!(t.quiet_for(7), None, "a give-up must free the streak");
    }
}

#[cfg(test)]
mod leaked_guard_visibility {
    use super::*;
    use std::time::Duration;

    /// ⭐ noetl/server#447. A leaked guard must produce a nonzero stale count; a
    /// healthy one must produce zero.
    #[test]
    fn a_leaked_guard_is_counted_and_a_healthy_one_is_not() {
        // No guards held at all — the quiet case.
        assert_eq!(
            classify_in_flight(&[], IN_FLIGHT_STALE_AFTER),
            (0, 0, 0),
            "an idle server must read 0/0/0, not absent"
        );

        // A drive in flight for a moment: held, but NOT stale. This is the case
        // that must not alert, or the signal is useless on a busy server.
        let healthy = [Duration::from_secs(1), Duration::from_millis(250)];
        let (held, stale, oldest) = classify_in_flight(&healthy, IN_FLIGHT_STALE_AFTER);
        assert_eq!((held, stale), (2, 0), "a transient guard is not a leak");
        assert_eq!(oldest, 1);

        // ⚠ The leak. Held past the threshold with no prospect of clearing —
        // the guard has one clear path (on apply) and no timeout.
        let leaked = [Duration::from_secs(1), Duration::from_secs(900)];
        let (held, stale, oldest) = classify_in_flight(&leaked, IN_FLIGHT_STALE_AFTER);
        assert_eq!(held, 2);
        assert_eq!(stale, 1, "the 900s guard must be counted as leaked");
        assert_eq!(
            oldest, 900,
            "the age must be reported: one stranded execution keeps the COUNT at \
             1 forever while its AGE grows without bound, so age is the more \
             robust alert"
        );
    }

    /// The boundary is inclusive, so a guard sitting exactly on the threshold is
    /// reported rather than hovering invisibly one second below it forever.
    #[test]
    fn the_stale_boundary_is_inclusive() {
        let at = [IN_FLIGHT_STALE_AFTER];
        assert_eq!(classify_in_flight(&at, IN_FLIGHT_STALE_AFTER).1, 1);
        let just_under = [IN_FLIGHT_STALE_AFTER - Duration::from_millis(1)];
        assert_eq!(classify_in_flight(&just_under, IN_FLIGHT_STALE_AFTER).1, 0);
    }

    /// ⚠ The threshold must be comfortably above one reconcile interval, or a
    /// guard held across a single ordinary poll would be reported as leaked and
    /// the signal would be noise.
    #[test]
    fn the_threshold_is_well_clear_of_one_poll() {
        assert!(
            IN_FLIGHT_STALE_AFTER >= Duration::from_secs(32),
            "the stale threshold must be several reconcile intervals; a healthy \
             drive spanning one poll must not alert"
        );
    }

    /// ⭐ noetl/server#447 — the guard must EXPIRE rather than strand forever.
    #[test]
    fn a_stale_guard_no_longer_holds() {
        use crate::state::ExecOrchState;
        use std::time::{Duration, Instant};

        // Not set at all — nothing to hold.
        let c = ExecOrchState::default();
        assert!(!in_flight_guard_holds(&c), "an unset guard holds nothing");

        // Set moments ago — a healthy in-flight drive. This MUST still hold, or
        // the guard stops preventing the double-dispatch it exists for.
        let mut c = ExecOrchState {
            orchestrate_in_flight: true,
            orchestrate_in_flight_since: Some(Instant::now()),
            ..Default::default()
        };
        assert!(
            in_flight_guard_holds(&c),
            "a fresh guard must hold — expiring it would reintroduce duplicate drives"
        );

        // ⚠ The leak: held past the threshold, with nothing that would ever
        // clear it.
        c.orchestrate_in_flight_since = Some(Instant::now() - IN_FLIGHT_STALE_AFTER);
        assert!(
            !in_flight_guard_holds(&c),
            "a guard held past the stale threshold must NOT hold — it has one \
             clear path (on apply) and the drive it represents was never applied"
        );

        // ⚠⚠ Unreachable since #448 stamps every set site, but if it happens it
        // is the unbounded case itself: an age that cannot be known.
        c.orchestrate_in_flight_since = None;
        assert!(
            !in_flight_guard_holds(&c),
            "a guard with no timestamp can never be SHOWN stale, so it must not \
             be allowed to hold indefinitely"
        );

        // Just under the threshold still holds — the boundary is not fuzzy.
        c.orchestrate_in_flight_since =
            Some(Instant::now() - (IN_FLIGHT_STALE_AFTER - Duration::from_secs(5)));
        assert!(
            in_flight_guard_holds(&c),
            "just under the threshold still holds"
        );
    }

    /// Releasing an expired guard must clear BOTH fields, or the next dispatch
    /// inherits a stale timestamp and looks instantly old.
    #[test]
    fn expiring_clears_the_flag_and_the_clock() {
        use crate::state::ExecOrchState;
        use std::time::Instant;

        let mut c = ExecOrchState {
            orchestrate_in_flight: true,
            orchestrate_in_flight_since: Some(Instant::now() - IN_FLIGHT_STALE_AFTER),
            ..Default::default()
        };
        expire_in_flight_guard(&mut c, 1234);
        assert!(!c.orchestrate_in_flight, "the flag must be released");
        assert!(
            c.orchestrate_in_flight_since.is_none(),
            "the clock must be cleared too, or the NEXT drive is born stale"
        );
    }
}

#[cfg(test)]
mod wal_snapshot_double_apply_tests {
    //! noetl/ai-meta#335: the WAL snapshot path must not fold every event twice.
    use super::fold_after_snapshot;
    use crate::engine::state::WorkflowState;
    use noetl_orchestrate_core::event::Event;
    use noetl_orchestrate_core::state::canonical_state_digest;

    fn ev(id: i64, t: &str, cid: Option<&str>, result: Option<serde_json::Value>) -> Event {
        Event {
            event_id: id,
            execution_id: 1,
            catalog_id: 2,
            event_type: t.to_string(),
            node_name: Some("loop_step".to_string()),
            status: String::new(),
            context: None,
            result,
            meta: cid.map(|c| serde_json::json!({ "command_id": c, "loop": true })),
            timestamp: chrono::DateTime::from_timestamp(0, 0).unwrap(),
            parent_execution_id: None,
            attempt: None,
        }
    }

    /// A sequential-loop shape: three iterations issued, one completed.
    fn events() -> Vec<Event> {
        vec![
            ev(
                10,
                "step.enter",
                None,
                Some(serde_json::json!({ "context": { "iterations_expected": 3 } })),
            ),
            ev(11, "command.issued", Some("c1"), None),
            ev(12, "command.issued", Some("c2"), None),
            ev(13, "command.issued", Some("c3"), None),
            ev(14, "command.completed", Some("c1"), None),
        ]
    }

    fn dispatched(ws: &WorkflowState) -> i32 {
        ws.steps["loop_step"].iterations_dispatched
    }

    /// What `load_latest` hands back on the WAL path: the folded state,
    /// serialised to the tier and deserialised — so the `#[serde(skip)]` dedup
    /// set is EMPTY, exactly as in production.
    fn wal_snapshot(evs: &[Event]) -> WorkflowState {
        let folded = WorkflowState::from_events(evs).unwrap();
        serde_json::from_value(serde_json::to_value(&folded).unwrap()).unwrap()
    }

    #[test]
    fn a_version_zero_snapshot_is_not_folded_twice() {
        let evs = events();
        let truth = WorkflowState::from_events(&evs).unwrap();
        assert_eq!(
            dispatched(&truth),
            3,
            "fixture must be a real iterator — vacuous otherwise"
        );

        let rebuilt = fold_after_snapshot(wal_snapshot(&evs), 0, &evs);
        assert_eq!(
            dispatched(&rebuilt),
            3,
            "every event was applied onto a state already folded from it: \
             iterations_dispatched doubled, and the sequential gate stalls"
        );
        assert_eq!(
            canonical_state_digest(&rebuilt),
            canonical_state_digest(&truth),
            "the rebuilt state must be the single fold, field for field"
        );
    }

    /// Positive control: a snapshot with a real watermark still folds FORWARD —
    /// the fix must not throw away a genuine base.
    #[test]
    fn a_watermarked_snapshot_still_folds_forward() {
        let evs = events();
        let (head, tail) = evs.split_at(3); // snapshot through event 12
        let base = wal_snapshot(head);
        assert_eq!(dispatched(&base), 2);
        let rebuilt = fold_after_snapshot(base, 12, tail);
        assert_eq!(dispatched(&rebuilt), 3);
        assert_eq!(
            canonical_state_digest(&rebuilt),
            canonical_state_digest(&WorkflowState::from_events(&evs).unwrap())
        );
    }

    /// No events since a version-0 snapshot: the snapshot stands.
    #[test]
    fn no_events_leaves_the_snapshot_unchanged() {
        let evs = events();
        let snap = wal_snapshot(&evs);
        let want = canonical_state_digest(&snap);
        assert_eq!(
            canonical_state_digest(&fold_after_snapshot(snap, 0, &[])),
            want
        );
    }
}

#[cfg(test)]
mod rebuild_applied_count_tests {
    //! noetl/server#652: a rebuild must not pair its new head with a count
    //! taken outside the rebuild's own database snapshot.
    use super::{
        consistency_count_due, count_mismatch, install_event_scan_rebuild,
        needs_through_head_count, note_snapshot_saved, rebuild_cache, snapshot_base_count,
        snapshot_folded_count, snapshot_gate_outcome, through_head_bound, RebuildResult,
        COUNT_THROUGH_HEAD_SQL, REBUILD_SNAPSHOT_TX_SQL,
    };
    use crate::engine::state::WorkflowState;
    use crate::state::ExecOrchState;
    use std::time::{Duration, Instant};

    const INTERVAL: i64 = 500;
    const THROTTLE: Duration = Duration::from_millis(1000);
    /// A snowflake head. Its id distance from version 0 (or from WATERMARK)
    /// is irrelevant to the snapshot interval, which counts EVENTS.
    const HEAD: i64 = 717_028_015_384_821_801;
    /// A watermarked snapshot version, 10,000 ids behind HEAD: more than the
    /// interval in id units, which must NOT by itself open the gate.
    const WATERMARK: i64 = HEAD - 10_000;
    /// One millisecond in snowflake id units (41-bit ms timestamp << 22).
    const ONE_MS: i64 = 1 << 22;

    fn rebuilt(folded: i64, snapshot_version: i64) -> RebuildResult {
        rebuilt_with_base(folded, snapshot_version, 0)
    }

    fn rebuilt_with_base(folded: i64, snapshot_version: i64, base: i64) -> RebuildResult {
        RebuildResult {
            state: WorkflowState::new(1, 2),
            last_event_id: HEAD,
            snapshot_version,
            snapshot_applied_count: base,
            routing_meta: None,
            folded_count: folded,
        }
    }

    fn gate(cache: &ExecOrchState, total: Option<i64>) -> Option<&'static str> {
        snapshot_gate_outcome(
            false,
            total,
            cache.applied_count,
            cache.snapshot_applied_count,
            INTERVAL,
            cache.state.is_some(),
        )
    }

    /// A settled, warm cache: `applied` events applied, `base` of them already
    /// in the last persisted snapshot at `version`, head at `head`.
    fn settled(applied: i64, base: i64, version: i64, head: i64) -> ExecOrchState {
        ExecOrchState {
            state: Some(WorkflowState::new(1, 2)),
            applied_count: applied,
            last_event_id: head,
            snapshot_version: version,
            snapshot_applied_count: base,
            ..Default::default()
        }
    }

    /// The bug: two events whose snowflake ids are 1,000 ms apart differ by
    /// ~4.2e9, so `last_event_id - snapshot_version >= 500` held and the gate
    /// opened on a handful of events. Only 12 events were applied since the
    /// base: the interval holds the write back.
    #[test]
    fn far_apart_ids_with_few_events_skip_the_interval() {
        let version = HEAD - 1_000 * ONE_MS;
        assert!(HEAD - version >= INTERVAL, "fixture: ids far apart");
        let cache = settled(112, 100, version, HEAD);
        assert_eq!(gate(&cache, Some(112)), Some("skipped_interval"));
        // Even a single event 1 ms after the snapshot.
        let cache = settled(101, 100, HEAD - ONE_MS, HEAD);
        assert_eq!(gate(&cache, Some(101)), Some("skipped_interval"));
    }

    /// The interval boundary is in events, independent of id distance: 499
    /// since the base skips, exactly 500 opens, with ids only 3 apart.
    #[test]
    fn the_interval_counts_events_not_id_distance() {
        let head = WATERMARK + 3;
        let cache = settled(599, 100, WATERMARK, head);
        assert_eq!(gate(&cache, Some(599)), Some("skipped_interval"));
        let cache = settled(600, 100, WATERMARK, head);
        assert_eq!(
            gate(&cache, Some(600)),
            None,
            "500 events since the base open the gate even 3 ids from it"
        );
        // Far-apart ids do not change the boundary either.
        let cache = settled(599, 100, WATERMARK - 1_000_000 * ONE_MS, HEAD);
        assert_eq!(gate(&cache, Some(599)), Some("skipped_interval"));
    }

    /// After a successful save the base resets to the saved count (the save
    /// branch assigns `snapshot_version = version` and `snapshot_applied_count
    /// = applied` together), so one later event far away in id space skips.
    #[test]
    fn a_successful_save_resets_the_interval_base() {
        let mut cache = settled(600, 100, WATERMARK, HEAD);
        assert_eq!(gate(&cache, Some(600)), None);
        // What the `Ok(())` arm of the save does.
        let (version, applied) = (cache.last_event_id, cache.applied_count);
        cache.snapshot_version = version;
        cache.snapshot_applied_count = applied;
        // One more event, a full second later.
        cache.last_event_id += 1_000 * ONE_MS;
        cache.applied_count += 1;
        assert_eq!(gate(&cache, Some(601)), Some("skipped_interval"));
    }

    /// Cold reload from a watermarked snapshot that embodied 528 events; the
    /// rebuild folded 540. 12 events since the base: skip, although HEAD is
    /// 10,000 ids past the watermark.
    #[test]
    fn a_cold_reload_counts_from_the_snapshots_applied_count() {
        let base = snapshot_base_count(WATERMARK, 528, 540);
        assert_eq!(base, 528);
        let mut cache = ExecOrchState::default();
        let mut total = Some(540);
        install_event_scan_rebuild(
            &mut cache,
            &mut total,
            rebuilt_with_base(540, WATERMARK, base),
        );
        assert_eq!(cache.snapshot_version, WATERMARK);
        assert_eq!(cache.snapshot_applied_count, 528);
        // Next settled pass.
        assert_eq!(gate(&cache, Some(540)), Some("skipped_interval"));
        // 488 more events: 500 since the base, opens.
        cache.applied_count = 1_028;
        assert_eq!(gate(&cache, Some(1_028)), None);
    }

    /// No snapshot / version-0 WAL snapshot: the fold is from scratch, the
    /// base is 0 (a version-0 row's stored count is ignored). 499 skip, 500
    /// open, though HEAD is a snowflake far from 0.
    #[test]
    fn a_fold_from_scratch_has_base_zero() {
        assert_eq!(snapshot_base_count(0, 0, 499), 0);
        assert_eq!(snapshot_base_count(0, 528, 540), 0);
        for (folded, want) in [(499, Some("skipped_interval")), (500, None)] {
            let mut cache = ExecOrchState::default();
            let mut total = Some(folded);
            install_event_scan_rebuild(
                &mut cache,
                &mut total,
                rebuilt_with_base(folded, 0, snapshot_base_count(0, 0, folded)),
            );
            assert_eq!(cache.snapshot_applied_count, 0);
            assert_eq!(gate(&cache, Some(folded)), want, "folded {folded}");
        }
    }

    /// The base is clamped to `[0, folded_count]`: a stored count above the
    /// rebuilt count cannot make the delta negative, a negative one reads 0,
    /// and a legacy row (no `meta.applied_count`, read as 0) only writes early.
    #[test]
    fn the_snapshot_base_is_clamped() {
        assert_eq!(snapshot_base_count(WATERMARK, 600, 540), 540);
        assert_eq!(snapshot_base_count(WATERMARK, -5, 540), 0);
        assert_eq!(snapshot_base_count(WATERMARK, 0, 540), 0);
        assert_eq!(snapshot_base_count(WATERMARK, 7, -1), 0);
        let cache = settled(
            540,
            snapshot_base_count(WATERMARK, 600, 540),
            WATERMARK,
            HEAD,
        );
        assert_eq!(gate(&cache, Some(540)), Some("skipped_interval"));
        let legacy = settled(540, snapshot_base_count(WATERMARK, 0, 540), WATERMARK, HEAD);
        assert_eq!(gate(&legacy, Some(540)), None);
    }

    /// Every `cache.snapshot_version` assignment in production code is
    /// immediately followed by the matching `cache.snapshot_applied_count`
    /// assignment, and the save's failure arm sets neither.
    #[test]
    fn every_snapshot_version_write_is_paired_with_its_base() {
        let src = include_str!("events.rs");
        let prod = &src[..src.find("mod rebuild_applied_count_tests").unwrap()];
        let lines: Vec<&str> = prod.lines().map(str::trim).collect();
        let mut pairs = 0;
        for (i, l) in lines.iter().enumerate() {
            if let Some(rhs) = l.strip_prefix("cache.snapshot_version = ") {
                let next = lines.get(i + 1).copied().unwrap_or("");
                let want = match rhs {
                    "version;" => "cache.snapshot_applied_count = applied;".to_string(),
                    _ => {
                        let src_expr = rhs
                            .strip_suffix(".snapshot_version;")
                            .unwrap_or_else(|| panic!("unexpected source: {l}"));
                        format!("cache.snapshot_applied_count = {src_expr}.snapshot_applied_count;")
                    }
                };
                assert_eq!(next, want, "unpaired write at `{l}`");
                pairs += 1;
            }
        }
        assert_eq!(
            pairs, 4,
            "install helper, chain walk, save, worker cold rebuild"
        );
        assert_eq!(
            prod.matches("cache.snapshot_applied_count = ").count(),
            pairs
        );

        let save = fn_body(
            src,
            "let saved = crate::services::orch_snapshot::save(",
            "// 2. Look up catalog_id",
        );
        let err_arm = &save[save.find("Err(e) =>").expect("failure arm")..];
        assert!(!err_arm.contains("snapshot_version"));
        assert!(!err_arm.contains("snapshot_applied_count"));

        let drive = fn_body(
            src,
            "pub(crate) async fn trigger_orchestrator_inner(",
            "\nasync fn apply_orchestration_result(",
        );
        let gate_call = &drive[drive
            .find("snapshot_gate_outcome(")
            .expect("drive calls the gate")..];
        // Only the call itself: cut at its closing `);` before normalising.
        let gate_call = &gate_call[..gate_call.find(");").expect("gate call closes") + 2];
        let gate_call: String = gate_call.chars().filter(|c| !c.is_whitespace()).collect();
        assert_eq!(
            gate_call,
            "snapshot_gate_outcome(state.config.projector_owns_snapshot,total,\
             cache.applied_count,cache.snapshot_applied_count,SNAPSHOT_INTERVAL_EVENTS,\
             cache.state.is_some(),);",
            "the drive gates on events since the snapshot base"
        );

        // The save's success arm keeps a reusable cached rebuild in step.
        let ok_arm = &save[save.find("Ok(()) =>").expect("success arm")
            ..save.find("Err(e) =>").expect("failure arm")];
        assert!(
            ok_arm.contains("note_snapshot_saved(execution_id, version, applied);"),
            "the self-save Ok arm must sync REBUILD_CACHE"
        );

        // advance_snapshot syncs REBUILD_CACHE only after its save succeeded.
        let advance = fn_body(src, "pub(crate) async fn advance_snapshot(", "\n}\n");
        let save_at = advance
            .find("crate::services::orch_snapshot::save(")
            .expect("advance_snapshot saves");
        let saved_at = save_at
            + advance[save_at..]
                .find(".await?;")
                .expect("the save propagates its error");
        let note_at = advance
            .find("note_snapshot_saved(execution_id, r.last_event_id, count);")
            .expect("advance_snapshot syncs REBUILD_CACHE");
        assert!(
            note_at > saved_at,
            "note_snapshot_saved must follow the successful save"
        );
    }

    /// A successful save patches a cached rebuild of exactly the saved fold
    /// (same head and count), so a certified skip re-installs the NEW base; a
    /// cached rebuild from any other fold is dropped. No env var or DB: `rebuild_cache()`
    /// initialises without `NOETL_CHAIN_CERT`.
    #[test]
    fn a_successful_save_syncs_the_rebuild_cache() {
        // Unique per test so a parallel test cannot collide on the entry.
        let id = -652_000_001;
        rebuild_cache()
            .lock()
            .unwrap()
            .insert(id, rebuilt_with_base(600, WATERMARK, 100));

        note_snapshot_saved(id, HEAD, 600);
        let r = rebuild_cache()
            .lock()
            .unwrap()
            .remove(&id)
            .expect("an entry at the saved version is patched, not dropped");
        assert_eq!(r.snapshot_applied_count, 600);
        assert_eq!(r.snapshot_version, HEAD);
        let mut cache = ExecOrchState::default();
        let mut total = Some(600);
        install_event_scan_rebuild(&mut cache, &mut total, r);
        assert_eq!(
            gate(&cache, Some(600)),
            Some("skipped_interval"),
            "a certified reuse after the save must not re-open the gate"
        );

        // An entry from a different fold than the saved one is dropped.
        rebuild_cache()
            .lock()
            .unwrap()
            .insert(id, rebuilt_with_base(600, WATERMARK, 100));
        note_snapshot_saved(id, HEAD - ONE_MS, 599);
        assert!(!rebuild_cache().lock().unwrap().contains_key(&id));

        // Different head, same count: dropped, so the version check is
        // exercised on its own.
        rebuild_cache()
            .lock()
            .unwrap()
            .insert(id, rebuilt_with_base(600, WATERMARK, 100));
        note_snapshot_saved(id, HEAD - ONE_MS, 600);
        assert!(
            !rebuild_cache().lock().unwrap().contains_key(&id),
            "an entry at another version with the saved count is dropped"
        );

        // Same head, different count (a below-head straggler was folded in
        // after the saved fold): dropped, not patched.
        rebuild_cache()
            .lock()
            .unwrap()
            .insert(id, rebuilt_with_base(601, WATERMARK, 100));
        note_snapshot_saved(id, HEAD, 600);
        assert!(
            !rebuild_cache().lock().unwrap().contains_key(&id),
            "an entry at the saved version with another folded_count is dropped"
        );
    }

    #[test]
    fn snapshot_branch_folded_count_truth_table() {
        // Version-0 WAL snapshot with events: refolded from scratch, the
        // window is the count and no extra query runs.
        assert!(!needs_through_head_count(0, 12));
        assert_eq!(snapshot_folded_count(0, 12, None), 12);
        // Everything else takes the in-transaction count at the head.
        assert!(needs_through_head_count(0, 0));
        assert!(needs_through_head_count(WATERMARK, 12));
        assert!(needs_through_head_count(WATERMARK, 0));
        assert_eq!(snapshot_folded_count(0, 0, Some(0)), 0);
        assert_eq!(snapshot_folded_count(WATERMARK, 12, Some(540)), 540);
        assert_eq!(snapshot_folded_count(WATERMARK, 0, Some(528)), 528);
        // The count is never snap.applied_count + window: the margin overlap
        // re-loads events the snapshot holds, so 528 + 12 would overcount.
        assert_ne!(snapshot_folded_count(WATERMARK, 12, Some(530)), 528 + 12);
    }

    #[test]
    fn the_count_bound_never_drops_below_the_watermark() {
        assert_eq!(through_head_bound(WATERMARK, HEAD), HEAD);
        assert_eq!(through_head_bound(WATERMARK, WATERMARK), WATERMARK);
        // A window of only below-watermark stragglers: the base still reflects
        // everything up to the watermark.
        assert_eq!(through_head_bound(WATERMARK, WATERMARK - 5), WATERMARK);
    }

    #[test]
    fn the_rebuild_snapshot_sql_is_one_read_only_repeatable_read_snapshot() {
        assert_eq!(
            REBUILD_SNAPSHOT_TX_SQL,
            "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY"
        );
        let sql = COUNT_THROUGH_HEAD_SQL;
        assert!(sql.contains("FROM noetl.event"));
        assert!(sql.contains("execution_id = $1"));
        assert!(
            sql.contains("event_id <= $2"),
            "inclusive of the head (the tier's 1..=version), bounded by it: {sql}"
        );
    }

    /// THE RACE. COUNT(*) = 510 before the rebuild, the rebuild's later query
    /// folds 512 events, the WAL snapshot version is 0 (base 0), so the
    /// interval alone would let the write through.
    #[test]
    fn a_rebuild_never_opens_the_gate_on_its_pre_rebuild_count() {
        let pre_count = Some(510);

        // Pin the old behaviour: `applied_count = total` with the new head
        // passed the gate and wrote a snapshot at HEAD claiming 510 events.
        assert_eq!(
            snapshot_gate_outcome(false, pre_count, 510, 0, INTERVAL, true),
            None,
            "fixture must reproduce the old write, vacuous otherwise"
        );

        let mut cache = ExecOrchState::default();
        let mut total = pre_count;
        install_event_scan_rebuild(&mut cache, &mut total, rebuilt(512, 0));

        assert_eq!(
            cache.applied_count, 512,
            "the folded count, not the stale 510"
        );
        assert_eq!(cache.last_event_id, HEAD);
        assert_eq!(cache.snapshot_version, 0);
        assert!(cache.state.is_some());
        assert_eq!(total, None, "the pre-rebuild proof is invalidated");
        assert_eq!(gate(&cache, total), Some("skipped_unsettled"));
    }

    /// Round 2: a rebuild, exact or not, never resets the 1 s throttle. A
    /// forced recount after every rebuild loops under steady arrival.
    #[test]
    fn a_rebuild_preserves_the_count_throttle() {
        for version in [0, WATERMARK] {
            let checked = Instant::now();
            let mut cache = ExecOrchState {
                last_count_check: Some(checked),
                ..Default::default()
            };
            let mut total = Some(10);
            install_event_scan_rebuild(&mut cache, &mut total, rebuilt(12, version));
            assert_eq!(
                cache.last_count_check,
                Some(checked),
                "version {version}: the rebuild must not clear last_count_check"
            );
            assert!(
                !consistency_count_due(false, false, cache.last_count_check, checked, THROTTLE),
                "version {version}: no recount inside the throttle after a rebuild"
            );
            assert!(consistency_count_due(
                false,
                false,
                cache.last_count_check,
                checked + THROTTLE,
                THROTTLE
            ));
        }
    }

    /// Both event-scan rebuild sites (cold cache and mismatch) go through the
    /// same transition, whatever state the cache was in.
    #[test]
    fn cold_and_mismatch_rebuilds_both_invalidate_the_proof() {
        // Cold: empty slot, count just taken.
        let mut cold = ExecOrchState {
            last_count_check: Some(Instant::now()),
            ..Default::default()
        };
        let mut total = Some(10);
        install_event_scan_rebuild(&mut cold, &mut total, rebuilt(12, 0));
        assert_eq!((cold.applied_count, total), (12, None));
        assert!(cold.last_count_check.is_some());
        // The mismatch check after a cold rebuild cannot fire on the old count.
        assert!(!count_mismatch(total, cold.applied_count, 3));

        // Mismatch: warm slot with a stale applied count.
        let mut warm = ExecOrchState {
            state: Some(WorkflowState::new(1, 2)),
            applied_count: 9,
            last_event_id: 100,
            last_count_check: Some(Instant::now()),
            ..Default::default()
        };
        let mut total = Some(10);
        assert!(count_mismatch(total, warm.applied_count, 0));
        install_event_scan_rebuild(&mut warm, &mut total, rebuilt(12, 0));
        assert_eq!((warm.applied_count, total), (12, None));
        assert_eq!(warm.last_event_id, HEAD);
        assert!(warm.last_count_check.is_some());
    }

    /// Round 2, P2-2 (self-written snapshots, `projector_owns_snapshot ==
    /// false`). A watermarked rebuild used to seed `applied_count` from the
    /// pre-rebuild `total` (10) while folding more (12): the next throttled
    /// count (12) mismatched, rebuilt, seeded the lagging count again, and the
    /// gate never opened under steady arrival. The exact in-snapshot count
    /// seeds 12, so the next throttled pass settles and opens the gate.
    /// (Counts are offset by 500 over a legacy base of 0, so the 500-event
    /// interval is met and the test isolates the settle behaviour.)
    #[test]
    fn a_watermarked_rebuild_seeds_exactly_and_the_next_pass_opens_the_gate() {
        let checked = Instant::now();
        let mut cache = ExecOrchState {
            state: Some(WorkflowState::new(1, 2)),
            applied_count: 509,
            last_event_id: WATERMARK,
            snapshot_version: WATERMARK,
            last_count_check: Some(checked),
            ..Default::default()
        };
        let mut total = Some(510);
        assert!(count_mismatch(total, cache.applied_count, 0));
        install_event_scan_rebuild(&mut cache, &mut total, rebuilt(512, WATERMARK));
        assert_eq!(
            cache.applied_count, 512,
            "seeded from the fold, not the lagging 510"
        );
        assert_eq!(gate(&cache, total), Some("skipped_unsettled"));

        // Next pass, after the throttle: the fresh count matches the fold.
        let later = checked + THROTTLE;
        assert!(consistency_count_due(
            false,
            false,
            cache.last_count_check,
            later,
            THROTTLE
        ));
        let fresh = Some(512);
        assert!(
            !count_mismatch(fresh, cache.applied_count, 0),
            "a fresh count equal to the fold must not trigger a redundant rebuild"
        );
        assert_eq!(gate(&cache, fresh), None, "the snapshot gate opens");

        // Steady arrival: two events landed after the rebuild and are applied
        // incrementally on that pass, still no mismatch.
        assert!(!count_mismatch(Some(514), cache.applied_count, 2));
        // Only a genuine unaccounted event mismatches.
        assert!(count_mismatch(Some(513), cache.applied_count, 0));
    }

    fn fn_body<'a>(src: &'a str, start: &str, end: &str) -> &'a str {
        let s = src.find(start).expect("function exists");
        let rest = &src[s..];
        &rest[..rest.find(end).expect("end marker exists")]
    }

    /// CI has no Postgres: guard the wiring of the rebuild sites from source,
    /// as `claim_cancel_check_tests` does.
    #[test]
    fn every_rebuild_site_uses_the_fixed_transition() {
        let src = include_str!("events.rs");
        let drive = fn_body(
            src,
            "pub(crate) async fn trigger_orchestrator_inner(",
            "\nasync fn apply_orchestration_result(",
        );
        assert_eq!(
            drive
                .matches("install_event_scan_rebuild(&mut cache, &mut total, r);")
                .count(),
            3,
            "cold-cache, mismatch and flow-fault rebuilds must all install via the helper"
        );
        assert!(!drive.contains("cache.applied_count = total"));

        let install = fn_body(src, "fn install_event_scan_rebuild(", "\n}\n");
        assert!(install.contains("cache.applied_count = r.folded_count;"));
        assert!(
            !install.contains("last_count_check"),
            "a rebuild must never touch the count throttle"
        );

        // Crash recovery and the projector take the rebuild's own count; no
        // second query, bounded or not, runs outside the rebuild snapshot.
        let apply = fn_body(
            src,
            "pub(crate) async fn apply_worker_orchestration(",
            "\nasync fn emit_playbook_failed(",
        );
        assert!(apply.contains("cache.applied_count = r.folded_count;"));
        assert!(!apply.contains("COUNT_THROUGH_HEAD_SQL"));
        assert!(!apply.contains("\"SELECT COUNT(*) FROM noetl.event WHERE execution_id = $1\""));

        let advance = fn_body(src, "pub(crate) async fn advance_snapshot(", "\n}\n");
        assert!(advance.contains("let count = r.folded_count;"));
        assert!(!advance.contains("SELECT COUNT"));
        assert!(!advance.contains("COUNT_THROUGH_HEAD_SQL"));

        // The bounded count runs exactly once in production code: inside the
        // rebuild's transaction (the test module is excluded).
        let prod = &src[..src.find("mod rebuild_applied_count_tests").unwrap()];
        assert_eq!(prod.matches("(COUNT_THROUGH_HEAD_SQL)").count(), 1);
    }

    /// The watermarked rebuild's window query and its count share ONE
    /// `REPEATABLE READ READ ONLY` transaction, in that order, and the
    /// transaction ends before hydration.
    #[test]
    fn the_watermarked_rebuild_reads_events_and_count_in_one_snapshot() {
        let src = include_str!("events.rs");
        let uncached = fn_body(src, "async fn rebuild_state_uncached(", "\n}\n");
        let at = |needle: &str| {
            uncached
                .find(needle)
                .unwrap_or_else(|| panic!("missing `{needle}`"))
        };
        let begin = at("let mut tx = pool.begin().await?;");
        let iso = at("sqlx::query(REBUILD_SNAPSHOT_TX_SQL)");
        let events = at(".fetch_all(&mut *tx)");
        let count = at("sqlx::query_scalar::<_, i64>(COUNT_THROUGH_HEAD_SQL)");
        let count_on_tx = at(".fetch_one(&mut *tx)");
        let commit = at("tx.commit().await?;");
        let hydrate = at("hydrate_result_references(&mut events_since");
        assert!(begin < iso && iso < events && events < count && count < count_on_tx);
        assert!(count_on_tx < commit && commit < hydrate);
        assert!(
            !uncached[begin..commit].contains("(pool)"),
            "no statement inside the rebuild snapshot may run on the pool"
        );
    }

    /// Every rebuild builder reports an exact fold count.
    #[test]
    fn every_rebuild_builder_reports_its_folded_count() {
        let src = include_str!("events.rs");
        // Both the snapshot path and `rebuild_state_from_log` after it.
        let uncached = fn_body(
            src,
            "async fn rebuild_state_uncached(",
            "\n// ── Chain-walk state builder",
        );
        assert!(uncached.contains(
            "let folded_count = snapshot_folded_count(snap.version, core.len(), through_head);"
        ));
        assert!(uncached.contains("folded_count: all_events.len() as i64,"));
        assert_eq!(uncached.matches("folded_count").count(), 5);
        // …and its interval base: the snapshot's clamped count, or 0 from scratch.
        assert!(uncached
            .contains("snapshot_base_count(snap.version, snap.applied_count, folded_count);"));
        assert_eq!(uncached.matches("snapshot_applied_count: 0,").count(), 1);
        assert_eq!(uncached.matches("snapshot_applied_count").count(), 3);

        let walk = fn_body(src, "async fn rebuild_state_chain_walk(", "\n}\n");
        assert!(walk.contains("folded_count: events.len() as i64,"));
        assert_eq!(walk.matches("folded_count:").count(), 1);
        assert!(walk.contains("snapshot_applied_count: 0,"));
    }
}

/// The claim path must refuse a claim for every cancel spelling, not one of
/// them.  CI has no Postgres, so this guards the wiring from source; the
/// end-to-end proof is `tests/claim_refused_after_cancel_postgres.rs`.
#[cfg(test)]
mod claim_cancel_check_tests {
    fn claim_command_body() -> &'static str {
        let src = include_str!("events.rs");
        let start = src
            .find("pub async fn claim_command(")
            .expect("claim_command exists");
        let rest = &src[start..];
        let end = rest[1..]
            .find("\npub async fn ")
            .map(|i| i + 1)
            .unwrap_or(rest.len());
        &rest[..end]
    }

    #[test]
    fn claim_checks_the_shared_cancelled_event_list() {
        let body = claim_command_body();
        assert!(
            body.contains("CANCELLED_EVENT_TYPES"),
            "claim_command must bind CANCELLED_EVENT_TYPES for its cancel check"
        );
        assert!(
            !body.contains("event_type = 'execution.cancelled'"),
            "claim_command must not check a single cancel spelling: the cancel \
             API writes `playbook_cancelled`"
        );
    }
}

#[cfg(test)]
mod event_seq_tests {
    use super::*;

    fn ev(t: &str, step: &str, id: Option<&str>, payload: serde_json::Value) -> EventRequest {
        serde_json::from_value(serde_json::json!({
            "execution_id": "42", "step": step, "event_type": t,
            "payload": payload, "event_id": id,
        }))
        .unwrap()
    }

    #[test]
    fn accepts_only_one_tools_done_then_completed() {
        let ok = vec![
            ev("call.done", "s", Some("1"), serde_json::json!({})),
            ev("command.completed", "s", Some("2"), serde_json::json!({})),
        ];
        assert_eq!(validate_event_seq(&ok), Ok(42));
        // order, arity, step, meta-step, ids and parked completions are refused
        let rev = vec![ok[1].clone(), ok[0].clone()];
        assert!(validate_event_seq(&rev).is_err());
        assert!(validate_event_seq(&ok[..1]).is_err());
        let three = vec![ok[0].clone(), ok[0].clone(), ok[1].clone()];
        assert!(validate_event_seq(&three).is_err());
        let other_step = vec![
            ok[0].clone(),
            ev("command.completed", "t", Some("2"), serde_json::json!({})),
        ];
        assert!(validate_event_seq(&other_step).is_err());
        let meta = noetl_orchestrate_core::state::WorkflowState::ORCHESTRATE_META_STEP;
        let m = vec![
            ev("call.done", meta, Some("1"), serde_json::json!({})),
            ev("command.completed", meta, Some("2"), serde_json::json!({})),
        ];
        assert!(validate_event_seq(&m).is_err());
        let no_id = vec![
            ev("call.done", "s", None, serde_json::json!({})),
            ok[1].clone(),
        ];
        assert!(validate_event_seq(&no_id).is_err());
        let parked = vec![
            ok[0].clone(),
            ev(
                "command.completed",
                "s",
                Some("2"),
                serde_json::json!({"pending_callback": true}),
            ),
        ];
        assert!(validate_event_seq(&parked).is_err());
        let failed = vec![
            ok[0].clone(),
            ev("command.failed", "s", Some("2"), serde_json::json!({})),
        ];
        assert!(validate_event_seq(&failed).is_err());
    }

    /// noetl/server#669: both ingests drive on a failure as well as on a
    /// completion, and never on the orchestrate meta-step.
    #[test]
    fn a_failure_fires_the_drive_on_both_ingests() {
        let none = serde_json::Value::Null;
        let fires = |step: &str, event_type: &str| fires_drive(step, event_type, None, &none);
        assert!(fires("s", "command.completed"));
        assert!(fires("s", "command.failed"));
        for other in ["command.claimed", "command.started", "call.done"] {
            assert!(!fires("s", other), "{other}");
        }
        let meta_step = noetl_orchestrate_core::state::WorkflowState::ORCHESTRATE_META_STEP;
        assert!(!fires(meta_step, "command.completed"));
        assert!(!fires(meta_step, "command.failed"));

        // A callback's `call.done` drives, by its marker or by its payload.
        let marker = serde_json::json!({ "resumed_by": "container_callback" });
        let job = serde_json::json!({ "job_name": "j", "terminal_state": "failed" });
        assert!(fires_drive("s", "call.done", Some(&marker), &none));
        assert!(fires_drive("s", "call.done", None, &job));
        assert!(!fires_drive(meta_step, "call.done", Some(&marker), &job));
        assert!(!fires_drive("s", "command.started", Some(&marker), &job));
        let ordinary = serde_json::json!({ "command_id": "1:s:2", "result": {} });
        assert!(!fires_drive("s", "call.done", Some(&ordinary), &ordinary));

        // The handlers need a database, so their use of it is read from source.
        let src = include_str!("events.rs");
        for (handler, call) in [
            (
                "pub async fn handle_batch_events(",
                "fires_drive(&item.step, &item.event_type, None, &item.payload)",
            ),
            (
                "async fn after_event_persisted(",
                "fires_drive( &request.step, &request.event_type, request.meta.as_ref(), \
                 &request.payload, )",
            ),
        ] {
            let body = &src[src.find(handler).unwrap()..];
            let body = &body[..body.find("\n}\n").unwrap()];
            // Whitespace-insensitive: the call may span lines.
            let body = body.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(body.contains(call), "{handler} must use `{call}`");
        }
    }

    #[test]
    fn seq_reuses_the_per_event_row_and_post_write_code() {
        let src = include_str!("events.rs");
        let inner = &src[src.find("async fn handle_event_inner(").unwrap()..];
        let inner = &inner[..inner.find("\n}\n").unwrap()];
        assert!(inner.contains("event_row_from_normalized(&row)"));
        assert!(inner.contains("after_event_persisted("));
        let seq = &src[src.find("pub async fn handle_event_seq(").unwrap()..];
        let seq = &seq[..seq.find("\n}\n").unwrap()];
        for needle in [
            "normalize_event_to_row(",
            "event_row_from_normalized",
            "after_event_persisted(",
            "claim_local_drive_if_marked(",
        ] {
            assert!(seq.contains(needle), "seq must reuse {needle}");
        }
    }
}

#[cfg(test)]
mod engine_event_meta_tests {
    //! The engine's control-flow stamps must reach the event log unchanged, in
    //! both write modes, and nobody else may write them.
    use super::{
        check_overdue, decode_orchestrate_error, decode_orchestration_result, ends_a_loop,
        engine_event_row, evaluate_again, find_output_b64, fold_after_snapshot, has_effects,
        is_stale_drive, is_worth_waiting, judge_drive_error, judge_overdue,
        orchestrate_dispatch_id, resolve_found, stamped_range, DriveError, ErrorVerdict,
        LogPosition, Revalidated, FLOW_FAULT_GRACE,
    };
    use crate::services::drive_fence::{
        apply_once, Claim, MemoryLedgers, Origin, Outcome, Written,
    };
    use crate::state::ExecOrchState;
    use noetl_orchestrate_core::event::Event;
    use noetl_orchestrate_core::orchestrator::{OrchestrationResult, WorkflowOrchestrator};
    use noetl_orchestrate_core::state::WorkflowState;
    use noetl_orchestrate_core::EngineMeta;
    use serde_json::{json, Value};

    const PLAYBOOK: &str = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: t, path: t }
workflow:
  - step: start
    tool: { kind: noop }
    next:
      spec: { mode: inclusive }
      arcs: [ { step: a }, { step: b } ]
  - step: a
    when: "{{ false }}"
    tool: { kind: noop }
    next: [ { step: j } ]
  - step: b
    tool: { kind: noop }
    next: [ { step: j } ]
  - step: j
    tool: { kind: noop }
"#;

    fn event(id: i64, event_type: &str, node: Option<&str>, result: Value, meta: Value) -> Event {
        Event {
            event_id: id,
            execution_id: 7,
            catalog_id: 3,
            event_type: event_type.to_string(),
            node_name: node.map(str::to_string),
            status: String::new(),
            context: None,
            result: Some(result),
            meta: Some(meta),
            timestamp: chrono::DateTime::from_timestamp(0, 0).unwrap(),
            parent_execution_id: None,
            attempt: None,
        }
    }

    /// The log up to the completion of `start`.
    fn started() -> Vec<Event> {
        let cid = json!({"command_id": "c1"});
        vec![
            event(1, "playbook_started", None, json!({}), json!({})),
            event(2, "command.issued", Some("start"), json!({}), cid.clone()),
            event(3, "command.completed", Some("start"), json!({}), cid),
        ]
    }

    fn drive(events: &[Event]) -> OrchestrationResult {
        let playbook = serde_yaml::from_str(PLAYBOOK).unwrap();
        WorkflowOrchestrator::new()
            .evaluate(events, &playbook, Some("command.completed"))
            .unwrap()
    }

    /// A worker's answer: the plug-in's JSON, base64-wrapped.
    fn through_the_worker(result: &OrchestrationResult) -> OrchestrationResult {
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD
            .encode(serde_json::to_string(result).unwrap());
        decode_orchestration_result(Some(&b64)).expect("decodes")
    }

    #[test]
    fn stamps_survive_the_worker_wire_and_both_write_modes() {
        let mut inserted = started();
        let mut published = started();
        let sent = drive(&inserted);
        let result = through_the_worker(&sent);
        assert!(stamped_range(&result).is_some(), "the drive stamps events");

        for (i, emit) in result.events_to_emit.iter().enumerate() {
            let id = 10 + i as i64;
            let row = engine_event_row(id, 7, 3, 9, emit);
            let want = EngineMeta::stored(sent.events_to_emit[i].meta.as_ref());
            assert_eq!(want["emitted_by"], "orchestrator");

            // Direct insert binds `result` and `meta`.
            assert_eq!(row.meta.as_ref(), Some(&want));
            let node = emit.node_name.as_deref();
            let result = row.result.clone().unwrap();
            inserted.push(event(id, &emit.event_type, node, result, want.clone()));

            // Publish -> envelope -> the JSON `project_events` inserts from.
            let envelope: crate::services::internal::EventEnvelope =
                serde_json::from_value(row.to_stream_json()).unwrap();
            let json = serde_json::to_value(&envelope).unwrap();
            assert_eq!(json["meta"], want);
            published.push(event(
                id,
                &emit.event_type,
                node,
                json["result"].clone(),
                json["meta"].clone(),
            ));
        }

        for log in [inserted, published] {
            let state = WorkflowState::from_events(&log).unwrap();
            assert_eq!(state.flow_fault(), None);
            let facts = &state.flow.as_ref().expect("recorded control flow").facts;
            assert_eq!(facts.len() as u64, stamped_range(&result).unwrap().1);
        }
    }

    #[test]
    fn engine_meta_always_bears_the_engines_mark() {
        let wire = json!({
            "state": "in_progress", "commands": [], "should_complete": false,
            "events_to_emit": [
                {"event_type": "step.exit", "node_name": "a", "status": ""},
                {"event_type": "step.exit", "node_name": "a", "status": "COMPLETED",
                 "meta": {"emitted_by": "forged"}},
            ]
        });
        let result: OrchestrationResult = serde_json::from_value(wire).unwrap();
        for emit in &result.events_to_emit {
            let row = engine_event_row(10, 7, 3, 9, emit);
            assert_eq!(row.meta, Some(json!({"emitted_by": "orchestrator"})));
        }
    }

    #[test]
    fn a_result_from_an_outdated_log_is_stale() {
        let result = drive(&started());
        let (first, last) = stamped_range(&result).unwrap();
        assert!((1..=last).contains(&first));
        assert!(!is_stale_drive(first - 1, &result));
        assert!(is_stale_drive(first, &result));
        assert!(is_stale_drive(last, &result));

        // A result without decisions only issues commands. This check cannot
        // tell; the fence can (`drive_fence`).
        let mut unstamped = result;
        unstamped.events_to_emit.clear();
        assert!(!is_stale_drive(last, &unstamped));
    }

    /// A sequential loop: each continuation is one command and no event.
    const SEQUENTIAL: &str = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: t, path: t }
workflow:
  - step: start
    loop: { in: "{{ [1, 2] }}", iterator: n, spec: { mode: sequential } }
    tool: { kind: noop }
"#;

    /// The result of item 0, and the slot of the server that has folded the
    /// log up to there.
    fn continuation() -> (OrchestrationResult, ExecOrchState, Vec<Event>) {
        let playbook = serde_yaml::from_str(SEQUENTIAL).unwrap();
        let first = json!({"command_id": "c1", "iteration_index": 0, "iteration_total": 2});
        let enter = json!({"context": {"iterations_expected": 2, "iterator_var": "n"}});
        let log = vec![
            event(1, "playbook_started", None, json!({}), json!({})),
            event(2, "step.enter", Some("start"), enter, json!({})),
            event(3, "command.issued", Some("start"), json!({}), first.clone()),
            event(4, "command.completed", Some("start"), json!({}), first),
        ];
        let result = WorkflowOrchestrator::new()
            .evaluate(&log, &playbook, Some("command.completed"))
            .unwrap();
        assert_eq!(result.commands.len(), 1, "{result:?}");
        assert!(result.events_to_emit.is_empty() && !result.should_complete);
        let cache = ExecOrchState {
            state: WorkflowState::from_events(&log),
            ..Default::default()
        };
        (result, cache, log)
    }

    /// What `apply_worker_orchestration` does with a reply, without writing
    /// anything. Returns the commands it would issue.
    async fn answer(
        cache: &mut ExecOrchState,
        ledgers: &MemoryLedgers,
        id: i64,
        result: &OrchestrationResult,
    ) -> usize {
        cache.drive_over(id);
        if is_stale_drive(cache.applied.facts, result) || !has_effects(result) {
            return 0;
        }
        static ATTEMPTS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(1);
        let range = stamped_range(result);
        let claim = Claim {
            id: ATTEMPTS.fetch_add(1, std::sync::atomic::Ordering::SeqCst),
            origin: Origin::Command(id),
            input: result.input,
            first_seq: range.map(|(first, _)| first),
        };
        let written = Written {
            last_seq: range.map(|(_, last)| last),
            commands: result.commands.len() as i32,
            ended: result.should_complete,
        };
        let write = async {
            tokio::task::yield_now().await;
            Ok(((), written))
        };
        match apply_once(ledgers, 7, claim, write).await.unwrap() {
            Outcome::Done((), on_record) => {
                cache.applied = on_record;
                result.commands.len()
            }
            Outcome::Behind(on_record) => {
                cache.applied = cache.applied.merge(on_record);
                0
            }
            Outcome::Void | Outcome::Ended => 0,
        }
    }

    fn send(cache: &mut ExecOrchState, ledgers: &MemoryLedgers, id: i64) {
        ledgers.dispatch(id);
        cache.await_drive(id);
    }

    /// The guard of drive 100 expired and drive 200 replaced it. Both computed
    /// the same continuation; it is issued once, whoever reports first and
    /// however often, and the first answer is as good as any.
    #[tokio::test]
    async fn overlapping_replies_with_only_commands_are_applied_once() {
        for order in [
            [100, 200, 200],
            [200, 100, 200],
            [200, 200, 100],
            [100, 100, 200],
        ] {
            let (result, mut cache, _) = continuation();
            assert!(!is_stale_drive(u64::MAX, &result), "nothing to compare");
            let ledgers = MemoryLedgers::default();
            send(&mut cache, &ledgers, 100);
            send(&mut cache, &ledgers, 200);
            let mut issued = vec![];
            for id in order {
                issued.push(answer(&mut cache, &ledgers, id, &result).await);
            }
            assert_eq!(issued, [1, 0, 0], "{order:?}");
        }
    }

    /// Two replicas, each with its own slot, and nothing in common but the
    /// database. They get the two replies at the same moment.
    #[tokio::test]
    async fn two_replicas_issue_a_continuation_once() {
        for (ours, theirs) in [(100, 200), (200, 100), (100, 100), (200, 200)] {
            for knows_its_input in [true, false] {
                let (mut result, mut a, mut log) = continuation();
                let (_, mut b, _) = continuation();
                if !knows_its_input {
                    result.input = None; // the plug-in of an older release
                }
                let ledgers = MemoryLedgers::default();
                send(&mut a, &ledgers, 100);
                send(&mut b, &ledgers, 200);
                let issued = tokio::join!(
                    answer(&mut a, &ledgers, ours, &result),
                    answer(&mut b, &ledgers, theirs, &result),
                );
                assert_eq!(issued.0 + issued.1, 1, "{ours} {theirs}");

                // One replica goes on and applies a replacement; the old reply
                // is delivered to the other one, and to one that just started.
                let second =
                    json!({"command_id": "c2", "iteration_index": 1, "iteration_total": 2});
                log.push(event(
                    5,
                    "command.issued",
                    Some("start"),
                    json!({}),
                    second.clone(),
                ));
                log.push(event(
                    6,
                    "command.completed",
                    Some("start"),
                    json!({}),
                    second,
                ));
                let playbook = serde_yaml::from_str(SEQUENTIAL).unwrap();
                let next = WorkflowOrchestrator::new()
                    .evaluate(&log, &playbook, Some("command.completed"))
                    .unwrap();
                assert!(has_effects(&next));
                send(&mut a, &ledgers, 300);
                answer(&mut a, &ledgers, 300, &next).await;
                let mut cold = ExecOrchState::default();
                for id in [100, 200] {
                    assert_eq!(answer(&mut b, &ledgers, id, &result).await, 0);
                    assert_eq!(answer(&mut cold, &ledgers, id, &result).await, 0);
                }
            }
        }
    }

    /// Every drive takes longer than the guard. The one that is late is still
    /// the one that counts.
    #[tokio::test]
    async fn a_drive_slower_than_its_guard_is_applied() {
        let (result, mut cache, _) = continuation();
        let ledgers = MemoryLedgers::default();
        send(&mut cache, &ledgers, 100);
        ledgers.pass(41);
        super::expire_in_flight_guard(&mut cache, 7);
        send(&mut cache, &ledgers, 200);
        ledgers.pass(20);
        assert_eq!(answer(&mut cache, &ledgers, 100, &result).await, 1);
        // The guard is that of drive 200, which is void now.
        assert!(cache.orchestrate_in_flight);
        assert!(cache.stop_waiting());
        assert_eq!(answer(&mut cache, &ledgers, 200, &result).await, 0);

        // Without a replacement, too.
        let (result, mut cache, _) = continuation();
        let ledgers = MemoryLedgers::default();
        send(&mut cache, &ledgers, 100);
        super::expire_in_flight_guard(&mut cache, 7);
        assert_eq!(answer(&mut cache, &ledgers, 100, &result).await, 1);
        assert_eq!(answer(&mut cache, &ledgers, 100, &result).await, 0);
    }

    /// An old answer says nothing about the drive that is out.
    #[test]
    fn a_late_reply_leaves_the_guard_of_the_next_drive() {
        let mut cache = ExecOrchState::default();
        cache.await_drive(100);
        cache.await_drive(200);
        assert!(!cache.drive_over(100));
        assert!(cache.orchestrate_in_flight);
        assert!(cache.drive_over(200));
        assert!(!cache.orchestrate_in_flight && !cache.stop_waiting());
    }

    /// The worker builds the state itself and may find a row missing. That is
    /// no reason to end the execution, for as long as it can still arrive.
    #[test]
    fn a_drive_that_lacks_a_row_is_repeated_before_it_is_an_error() {
        let mut log = started();
        log.remove(1); // the issue
        let playbook = serde_yaml::from_str(PLAYBOOK).unwrap();
        let lacking = WorkflowOrchestrator::new()
            .evaluate(&log, &playbook, Some("command.completed"))
            .unwrap_err()
            .to_string();
        let mut cache = ExecOrchState::default();
        assert!(is_worth_waiting(&mut cache, &lacking), "{lacking}");
        assert!(is_worth_waiting(&mut cache, &lacking));
        cache.flow_fault_since = std::time::Instant::now().checked_sub(FLOW_FAULT_GRACE);
        assert!(!is_worth_waiting(&mut cache, &lacking), "not for ever");

        let mut cache = ExecOrchState::default();
        assert!(!is_worth_waiting(
            &mut cache,
            "Validation error: no step 'x'"
        ));
        assert!(cache.flow_fault_since.is_none());
    }

    /// `start` leads to a step whose template is broken: no log settles that.
    const BROKEN: &str = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: t, path: t }
workflow:
  - step: start
    tool: { kind: noop }
    next: [ { step: bad } ]
  - step: bad
    tool: { kind: python, code: "{{ ctx.* }}" }
"#;

    /// The error envelope of a drive that was evaluated from `log`.
    fn envelope(log: &[Event]) -> Value {
        json!({
            "error": "evaluate: no such luck",
            "input": WorkflowState::from_events(log).unwrap().progress(),
            "max_event_id": log.iter().map(|e| e.event_id).max(),
            "event_count": log.len(),
        })
    }

    /// The envelope as it reaches the server from a worker.
    fn reported(envelope: &Value) -> DriveError {
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(envelope.to_string());
        let data = json!({"status": "COMPLETED", "context": {"data": {"output_b64": b64}}});
        let dispatched = json!({"command_id": "7:__orchestrate__:1", "result": data});
        // A worker that drives by itself sends the same to `/advance`.
        let local: crate::handlers::advance::AdvanceRequest = serde_json::from_value(
            json!({"phase": "apply", "trigger_event_id": "3", "payload": data}),
        )
        .unwrap();
        let error = decode_orchestrate_error(find_output_b64(&dispatched)).expect("an error");
        let same = decode_orchestrate_error(find_output_b64(&local.payload));
        assert_eq!(same.as_ref(), Some(&error));
        error
    }

    #[derive(Debug, PartialEq)]
    enum Fate {
        Failed(String),
        Waits,
        Outdated,
        Refused(Outcome<()>),
    }

    fn position(log: &[Event]) -> LogPosition {
        LogPosition {
            max_event_id: log.iter().map(|e| e.event_id).max().unwrap(),
            event_count: log.len() as i64,
        }
    }

    /// What `evaluate_current_state` finds while `log` is the event table.
    fn evaluated_now(playbook: &str, log: &[Event]) -> Revalidated {
        let playbook = serde_yaml::from_str(playbook).unwrap();
        let mut ws = WorkflowState::from_events(log).unwrap();
        evaluate_again(&WorkflowOrchestrator::new(), &mut ws, &playbook)
    }

    /// A moment that is a whole grace period ago.
    fn long_ago() -> std::time::Instant {
        let now = std::time::Instant::now();
        now.checked_sub(FLOW_FAULT_GRACE).unwrap()
    }

    /// What `apply_worker_orchestration` does with an error, while `log` is
    /// what the event table holds.
    async fn answer_error(
        cache: &mut ExecOrchState,
        ledgers: &MemoryLedgers,
        origin: Origin,
        is_awaited: bool,
        reply: &DriveError,
        (playbook, log): (&str, &[Event]),
    ) -> Fate {
        let position = position(log);
        let (error, input) = match reply.input_if_current(position) {
            Some(input) => (reply.error.clone(), input),
            None => {
                let current = evaluated_now(playbook, log);
                match judge_drive_error(cache, is_awaited, reply, position, current) {
                    ErrorVerdict::Final { error, input } => (error, input),
                    ErrorVerdict::Waits(_) => return Fate::Waits,
                    ErrorVerdict::Outdated => return Fate::Outdated,
                }
            }
        };
        let claim = Claim {
            id: -1,
            origin,
            input: Some(input),
            first_seq: None,
        };
        let ended = Written {
            ended: true,
            ..Default::default()
        };
        let write = async { Ok(((), ended)) };
        match apply_once(ledgers, 7, claim, write).await.unwrap() {
            Outcome::Done(..) => Fate::Failed(error),
            refused => Fate::Refused(refused),
        }
    }

    /// The drive read the log before the last event arrived. That event says
    /// nothing about what the engine wrote, so the fence cannot tell.
    #[tokio::test]
    async fn an_error_from_before_a_late_event_does_not_fail_the_execution() {
        let log = started();
        // The newest row is missing, or one below the head.
        for lacks in [2, 1] {
            let mut seen = log.clone();
            seen.remove(lacks);
            let reply = reported(&envelope(&seen));
            assert!(reply.input.is_some());
            let ledgers = MemoryLedgers::default();
            let local = Origin::Begun(ledgers.now());
            ledgers.dispatch(100);
            for origin in [Origin::Command(100), local] {
                let mut cache = ExecOrchState::default();
                let current = (PLAYBOOK, &log[..]);
                let fate = answer_error(&mut cache, &ledgers, origin, true, &reply, current).await;
                assert_eq!(fate, Fate::Outdated, "{origin:?}");
            }
            // The execution goes on: the next drive is applied.
            let mut cache = ExecOrchState::default();
            send(&mut cache, &ledgers, 200);
            assert_eq!(answer(&mut cache, &ledgers, 200, &drive(&log)).await, 1);
        }
    }

    /// Another replica has gone on, and the table does not show it yet. The
    /// error is up to date with the table, but not with the ledger.
    #[tokio::test]
    async fn an_error_from_a_lagging_table_does_not_fail_the_execution() {
        let (result, mut cache, log) = continuation();
        let ledgers = MemoryLedgers::default();
        send(&mut cache, &ledgers, 100);
        assert_eq!(answer(&mut cache, &ledgers, 100, &result).await, 1);
        let on_record = cache.applied;

        let full = envelope(&log);
        let bare = json!({"error": full["error"]});
        ledgers.dispatch(200);
        // The next item cannot be built: looking again finds an error as well.
        let broken = SEQUENTIAL.replace("kind: noop", r#"kind: python, code: "{{ ctx.* }}""#);
        for (wire, playbook) in [(&full, SEQUENTIAL), (&bare, broken.as_str())] {
            let mut other = ExecOrchState::default();
            let fate = answer_error(
                &mut other,
                &ledgers,
                Origin::Command(200),
                true,
                &reported(wire),
                (playbook, &log),
            )
            .await;
            assert_eq!(fate, Fate::Refused(Outcome::Behind(on_record)), "{wire}");
        }
    }

    /// The plug-in of an older release, or input it could not read. Part of the
    /// answer is as good as none.
    #[tokio::test]
    async fn an_error_with_unknown_input_is_checked_against_the_current_log() {
        let log = started();
        let full = envelope(&log);
        let mut unknown = vec![json!({"error": full["error"]})];
        for part in ["input", "max_event_id", "event_count"] {
            let mut wire = full.clone();
            wire.as_object_mut().unwrap().remove(part);
            unknown.push(wire.clone());
            wire[part] = json!("unreadable");
            unknown.push(wire);
        }
        for wire in &unknown {
            let reply = reported(wire);
            let origin = Origin::Command(100);
            let ledgers = MemoryLedgers::default();
            ledgers.dispatch(100);
            let mut cache = ExecOrchState::default();

            // It does not hold.
            let fine = (PLAYBOOK, &log[..]);
            let fate = answer_error(&mut cache, &ledgers, origin, true, &reply, fine).await;
            assert_eq!(fate, Fate::Outdated, "{wire}");

            // The table lacks a row: no confirmation either.
            let gap = [log[0].clone(), log[2].clone()];
            let gap = (PLAYBOOK, &gap[..]);
            let fate = answer_error(&mut cache, &ledgers, origin, true, &reply, gap).await;
            assert_eq!(fate, Fate::Waits, "{wire}");

            // It does, and the execution ends with the error of today.
            let broken = (BROKEN, &log[..]);
            let fate = answer_error(&mut cache, &ledgers, origin, true, &reply, broken).await;
            let Fate::Failed(error) = fate else {
                panic!("{wire}: {fate:?}");
            };
            assert!(!error.contains("no such luck"), "{error}");
        }

        // An error that has seen everything needs no second look.
        let ledgers = MemoryLedgers::default();
        ledgers.dispatch(100);
        let fate = answer_error(
            &mut ExecOrchState::default(),
            &ledgers,
            Origin::Command(100),
            true,
            &reported(&full),
            (PLAYBOOK, &log),
        )
        .await;
        assert_eq!(fate, Fate::Failed("evaluate: no such luck".to_string()));
    }

    /// The plug-in keeps failing where this server does not. That ends, but only
    /// after a grace period of its own, on one and the same log, and not because
    /// of an old reply.
    #[test]
    fn a_lasting_disagreement_about_an_error_ends_the_execution() {
        let input = crate::engine::state::Progress::default();
        let log = position(&started());
        // The plug-in of an older release does not say what it has seen.
        let unknown = DriveError {
            error: "e".to_string(),
            input: None,
            max_event_id: None,
            event_count: None,
        };
        let behind = DriveError {
            event_count: Some(log.event_count - 1),
            ..unknown.clone()
        };
        let mut cache = ExecOrchState::default();
        let judge = |cache: &mut ExecOrchState, is_awaited, reply, log| {
            judge_drive_error(cache, is_awaited, reply, log, (input, Ok(None)))
        };
        for (is_awaited, reply) in [(false, &unknown), (true, &behind)] {
            let verdict = judge(&mut cache, is_awaited, reply, log);
            assert_eq!(verdict, ErrorVerdict::Outdated);
            assert!(cache.disagreement.is_none(), "an old reply counts not");
        }

        // The other clock is not this one's.
        cache.flow_fault_since = Some(long_ago());
        let verdict = judge(&mut cache, true, &unknown, log);
        assert_eq!(verdict, ErrorVerdict::Outdated);
        assert!(cache.flow_fault_since.is_none(), "nothing is missing");
        assert!(cache.disagreement.is_some());

        // The log went on: a new disagreement, if any.
        cache.disagreement = Some((log, long_ago()));
        let longer = LogPosition {
            event_count: log.event_count + 1,
            ..log
        };
        let verdict = judge(&mut cache, true, &unknown, longer);
        assert_eq!(verdict, ErrorVerdict::Outdated);

        cache.disagreement = Some((log, long_ago()));
        for (is_awaited, reply) in [(false, &unknown), (true, &behind)] {
            let verdict = judge(&mut cache, is_awaited, reply, log);
            assert_eq!(verdict, ErrorVerdict::Outdated);
        }
        let error = "e".to_string();
        assert_eq!(
            judge(&mut cache, true, &unknown, log),
            ErrorVerdict::Final { error, input }
        );

        // A drive that got through settles it.
        assert_eq!(check_overdue(&mut cache, &drive(&started())), Ok(()));
        assert!(cache.disagreement.is_none());
    }

    /// The execution lacked a row for a whole grace period. The row landed, and
    /// then the error of a drive from before that arrives.
    #[tokio::test]
    async fn an_earlier_gap_does_not_make_an_outdated_error_final() {
        let log = started();
        let mut gap = log.clone();
        gap.remove(1); // the issue
        let (_, lacking) = evaluated_now(PLAYBOOK, &gap);
        let mut behind = envelope(&gap);
        behind["error"] = json!(lacking.unwrap_err());
        let bare = json!({"error": behind["error"]});
        for wire in [behind, bare] {
            let ledgers = MemoryLedgers::default();
            let mut cache = ExecOrchState::default();
            send(&mut cache, &ledgers, 100);
            cache.flow_fault_since = Some(long_ago());
            let reply = reported(&wire);
            assert!(!is_worth_waiting(&mut cache, &reply.error), "{wire}");
            let is_awaited = cache.drive_over(100);
            assert!(is_awaited);
            let origin = Origin::Command(100);
            let current = (PLAYBOOK, &log[..]);
            let fate =
                answer_error(&mut cache, &ledgers, origin, is_awaited, &reply, current).await;
            assert_eq!(fate, Fate::Outdated, "{wire}");
            assert!(cache.flow_fault_since.is_none(), "{wire}");

            send(&mut cache, &ledgers, 200);
            assert_eq!(answer(&mut cache, &ledgers, 200, &drive(&log)).await, 1);
        }
    }

    const CURSOR: &str = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: t, path: t }
workflow:
  - step: start
    loop:
      iterator: n
      cursor: { kind: postgres, auth: x, claim: "select 1" }
      spec: { mode: cursor }
    tool: { kind: noop }
"#;

    /// A worker saw that the claim had completed, but not yet what it found. Its
    /// reply comes after the grace period, and after the claim's `call.done`.
    #[test]
    fn a_late_reply_that_waits_for_a_claim_does_not_fail_the_execution() {
        let claim = json!({"command_id": "c1", "cursor": {"phase": "claim", "frame": 0}});
        let enter = json!({"context": {"__cursor_loop": true}});
        let unreported = vec![
            event(1, "playbook_started", None, json!({}), json!({})),
            event(2, "step.enter", Some("start"), enter, json!({})),
            event(3, "command.issued", Some("start"), json!({}), claim.clone()),
            event(
                5,
                "command.completed",
                Some("start"),
                json!({}),
                claim.clone(),
            ),
        ];
        let playbook = serde_yaml::from_str(CURSOR).unwrap();
        let waiting = WorkflowOrchestrator::new()
            .evaluate(&unreported, &playbook, Some("command.completed"))
            .unwrap();
        let waiting = through_the_worker(&waiting);
        let overdue = || {
            let mut cache = ExecOrchState::default();
            assert_eq!(check_overdue(&mut cache, &waiting), Ok(()));
            cache.flow_fault_since = Some(long_ago());
            // Nothing else tells that it is outdated.
            assert!(!is_stale_drive(cache.applied.facts, &waiting));
            let missing = check_overdue(&mut cache, &waiting).unwrap_err();
            (cache, missing)
        };

        for rows in [json!([]), json!([{"id": 1}])] {
            let found = json!({"context": {"data": {"rows": rows}}});
            let mut log = unreported.clone();
            let report = event(4, "call.done", Some("start"), found, claim.clone());
            log.insert(3, report);
            let (mut cache, missing) = overdue();
            let now = evaluated_now(CURSOR, &log);
            let verdict = judge_overdue(&mut cache, &missing, now);
            assert_eq!(verdict, ErrorVerdict::Outdated, "{rows}");
            assert!(cache.flow_fault_since.is_none());
            // And the next drive goes on.
            let next = WorkflowOrchestrator::new()
                .evaluate(&log, &playbook, Some("command.completed"))
                .unwrap();
            assert!(has_effects(&next), "{rows}");
            assert_eq!(check_overdue(&mut cache, &next), Ok(()));
        }

        // The report is there, but the rows are stored and cannot be read yet.
        let stored = json!({"reference": {"ref": "noetl://rows"}});
        let mut log = unreported.clone();
        log.insert(3, event(4, "call.done", Some("start"), stored, claim));
        let (mut cache, missing) = overdue();
        let verdict = judge_overdue(&mut cache, &missing, evaluated_now(CURSOR, &log));
        assert!(matches!(verdict, ErrorVerdict::Waits(_)), "{verdict:?}");
        assert!(cache.flow_fault_since.unwrap().elapsed() < FLOW_FAULT_GRACE);

        // It never came: that ends the execution.
        let (mut cache, missing) = overdue();
        let now = evaluated_now(CURSOR, &unreported);
        let input = now.0;
        let verdict = judge_overdue(&mut cache, &missing, now);
        let error = missing;
        assert_eq!(verdict, ErrorVerdict::Final { error, input });
    }

    /// What a stored claim turns out to hold.
    #[test]
    fn a_claim_that_was_read_is_resolved() {
        use noetl_orchestrate_core::state::CursorFrame;
        let unread = CursorFrame {
            claim_ref: Some("noetl://rows".into()),
            ..Default::default()
        };
        assert!(unread.is_unresolved());
        for (data, rows) in [(json!({"rows": [{"id": 1}]}), 1), (json!({"rows": []}), 0)] {
            let mut frame = unread.clone();
            resolve_found(&mut frame, "noetl://rows", &data);
            assert!(!frame.is_unresolved(), "{data}");
            assert_eq!(frame.claim_rows.len(), rows);
            assert_eq!(frame.claim_empty, rows == 0);
            assert_eq!(frame.claim_ref.is_some(), rows == 0, "named by the exit");
        }
        // Not a list of rows: that does not say that there were none.
        for data in [json!({"status": "ok"}), json!({"rows": null}), json!(null)] {
            let mut frame = unread.clone();
            resolve_found(&mut frame, "noetl://rows", &data);
            assert!(frame.is_unresolved() && !frame.claim_empty, "{data}");
        }
    }

    /// A drive that waits for a row is no error, but not for ever.
    #[test]
    fn a_drive_that_waits_for_a_row_is_overdue_after_the_grace_period() {
        let mut result = drive(&started());
        let mut cache = ExecOrchState::default();
        result.waits_for = Some("rows".into());
        let result = through_the_worker(&result);
        assert_eq!(check_overdue(&mut cache, &result), Ok(()));
        assert!(cache.flow_fault_since.is_some());
        cache.flow_fault_since = std::time::Instant::now().checked_sub(FLOW_FAULT_GRACE);
        assert_eq!(check_overdue(&mut cache, &result), Err("rows".to_string()));
        assert!(!is_worth_waiting(&mut cache, "rows"), "so it ends");

        let got_through = drive(&started());
        assert_eq!(check_overdue(&mut cache, &got_through), Ok(()));
        assert!(cache.flow_fault_since.is_none());
    }

    #[test]
    fn the_dispatch_id_is_read_from_the_command_id() {
        let id = |cid| orchestrate_dispatch_id(7, cid);
        assert_eq!(id("7:__orchestrate__:42"), Some(42));
        for other in [
            "8:__orchestrate__:42",
            "7:start:42",
            "7:__orchestrate__:",
            "x",
            "",
        ] {
            assert_eq!(id(other), None, "{other}");
        }
    }

    /// The table lags behind the stream: no drive until the command this
    /// server issued shows up, or it would be issued again.
    #[tokio::test]
    async fn a_state_without_our_own_rows_is_not_driven() {
        let (result, mut cache, mut log) = continuation();
        let ledgers = MemoryLedgers::default();
        send(&mut cache, &ledgers, 100);
        assert!(!cache.is_behind());
        assert_eq!(answer(&mut cache, &ledgers, 100, &result).await, 1);
        assert!(cache.is_behind());

        // An unrelated row does not help, the issue does.
        log.push(event(
            5,
            "command.heartbeat",
            Some("start"),
            json!({}),
            json!({}),
        ));
        cache.state = WorkflowState::from_events(&log);
        assert!(cache.is_behind());
        log.push(event(
            6,
            "command.issued",
            Some("start"),
            json!({}),
            json!({"command_id": "c2", "iteration_index": 1, "iteration_total": 2}),
        ));
        cache.state = WorkflowState::from_events(&log);
        assert!(!cache.is_behind());
    }

    /// The two counts in `Progress` match what a drive writes, exactly: one
    /// too many would stop the execution for good.
    #[tokio::test]
    async fn progress_counts_what_a_drive_writes() {
        let ledgers = MemoryLedgers::default();
        let playbook = serde_yaml::from_str(PLAYBOOK).unwrap();
        let mut log = started();
        let mut cache = ExecOrchState::default();
        for round in 1..4 {
            cache.state = WorkflowState::from_events(&log);
            let input = cache.state.as_ref().unwrap().progress();
            assert!(!cache.is_behind(), "round {round}");
            assert!(round == 1 || input == cache.applied, "round {round}");
            let result = WorkflowOrchestrator::new()
                .evaluate(&log, &playbook, Some("command.completed"))
                .unwrap();
            assert_eq!(result.input, Some(input));
            send(&mut cache, &ledgers, round);
            let issued = answer(&mut cache, &ledgers, round, &result).await;
            assert_eq!(issued, result.commands.len());
            if result.should_complete {
                return;
            }
            assert!(cache.is_behind(), "round {round}");
            let mut id = log.len() as i64;
            for emit in &result.events_to_emit {
                id += 1;
                let row = engine_event_row(id, 7, 3, 9, emit);
                let node = emit.node_name.as_deref();
                let (result, meta) = (row.result.unwrap(), row.meta.unwrap());
                log.push(event(id, &emit.event_type, node, result, meta));
            }
            for kind in ["command.issued", "command.completed"] {
                for command in &result.commands {
                    id += 1;
                    let step = command.step_name.as_str();
                    let mut meta = json!(command.metadata);
                    if !meta.is_object() {
                        meta = json!({});
                    }
                    meta["command_id"] = json!(format!("{step}-{round}"));
                    log.push(event(id, kind, Some(step), json!({}), meta));
                }
            }
        }
        panic!("the playbook did not end");
    }

    /// CI has no database: read from source that nothing is written but
    /// through the fence, and that every dispatch raises the guard.
    #[test]
    fn every_result_passes_the_fence() {
        let src = include_str!("events.rs");
        // Up to the tests that follow the last of the functions below.
        let last = src.find("\nasync fn emit_playbook_failed(").unwrap();
        let end = last + src[last..].find("\n#[cfg(test)]").unwrap();
        let production = code(&format!("{}\n<end>", &src[..end]), "", "\n<end>");
        let calls = |name: &str| production.matches(&format!("{name}(")).count();
        // The definition and the one use, in `write_result`.
        assert_eq!(calls("apply_orchestration_result"), 2);
        // The same, and the refusal when the catalog is unknown.
        assert_eq!(calls("emit_playbook_failed"), 3);
        // The definition; each call is handed to `apply_once`.
        assert_eq!(calls("write_result"), 3);
        assert_eq!(calls("write_failure"), 3);
        assert_eq!(calls("drive_fence::apply_once"), 4);

        let apply = code(src, "async fn apply_worker_orchestration(", "\n}\n");
        assert!(apply.contains("DriveReply::Command(id) => drive_fence::Origin::Command(id)"));
        assert!(apply.contains("drive_fence::Origin::Begun(begun)"));
        assert!(apply.contains("input: result.input"));
        // An error is compared with the log, and evaluated again, before it is
        // written.
        let steps = [
            "check_overdue(&mut cache, r)",
            "log_position(pool, execution_id).await?",
            "e.input_if_current(log)",
            "evaluate_current_state(state, execution_id, catalog_id).await?",
            "judge_drive_error(&mut cache, is_awaited, e, log, current)",
            "judge_overdue(&mut cache, &err_msg, current)",
            "write_failure(",
        ]
        .map(|step| apply.find(step).expect(step));
        assert!(steps.is_sorted(), "{steps:?}");
        let ingest = code(src, "\nasync fn after_event_persisted(", "\n}\n");
        assert!(ingest.contains("DriveReply::Command(dispatched)"));

        let trigger = code(src, "async fn trigger_orchestrator_inner(", "\n}\n");
        let behind = trigger.rfind("cache.is_behind()").unwrap();
        assert!(behind < trigger.find("dispatch_orchestrate_command(").unwrap());
        assert!(behind < trigger.find("evaluate_state(").unwrap());
        // A drive of the server's state can say what that was built from.
        assert!(trigger.contains(r#""expected_head": cache.last_event_id"#));
        assert!(trigger.contains(r#""event_count": cache.applied_count"#));
        let dispatches = production.matches("let dispatch_id = crate::handlers::execute::");
        let awaited = production.matches("cache.await_drive(dispatch_id)");
        assert_eq!((dispatches.count(), awaited.count()), (2, 2));
    }

    #[test]
    fn only_a_loop_the_engine_ended_calls_for_another_drive() {
        let mut result = drive(&started());
        assert!(!ends_a_loop(&result));
        result.events_to_emit[0].event_type = "step.exit".to_string();
        assert!(ends_a_loop(&result));
        result.should_complete = true;
        assert!(!ends_a_loop(&result));
    }

    /// The rebuild falls back to the whole log on exactly this condition.
    #[test]
    fn a_snapshot_that_misses_a_decision_is_reported() {
        let mut log = started();
        for (i, emit) in drive(&log).events_to_emit.iter().enumerate() {
            let id = 10 + i as i64;
            let row = engine_event_row(id, 7, 3, 9, emit);
            let (result, meta) = (row.result.unwrap(), row.meta.unwrap());
            log.push(event(
                id,
                &emit.event_type,
                emit.node_name.as_deref(),
                result,
                meta,
            ));
        }
        let snapshot = || WorkflowState::from_events(&log[..3]).unwrap();
        let whole = fold_after_snapshot(snapshot(), 3, &log[3..]);
        assert_eq!(whole.flow_fault(), None);
        assert!(log.len() > 4, "more than one decision");
        let gap = fold_after_snapshot(snapshot(), 3, &log[4..]);
        assert!(gap.flow_fault().is_some());
    }

    /// The code between two markers, comment lines dropped.
    fn code(src: &str, start: &str, end: &str) -> String {
        let body = &src[src.find(start).expect("start marker")..];
        body[..body.find(end).expect("end marker")]
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// CI has no database: read the wiring from source.
    #[test]
    fn every_writer_uses_the_shared_row() {
        let src = include_str!("events.rs");
        let apply = code(src, "\nasync fn apply_orchestration_result(", "\n}\n");
        assert_eq!(apply.matches("engine_event_row(").count(), 1);
        let row = apply.find("engine_event_row(").unwrap();
        assert!(row < apply.find("fused.push(ev)").unwrap());
        assert!(row < apply.find("event_write::emit_event(").unwrap());

        let write = include_str!("event_write.rs");
        let emit = code(write, "\npub async fn emit_events(", "\n}\n");
        assert_eq!(emit.matches("to_stream_json()").count(), 2);
        let insert = code(write, "\nasync fn insert_rows(", "\n}\n");
        assert!(insert.contains(".push_bind(&r.meta)"));
    }

    #[test]
    fn clients_cannot_write_control_flow() {
        let src = include_str!("events.rs");
        let normalize = code(src, "async fn normalize_event_to_row(", "\n}\n");
        assert!(normalize.contains("EngineMeta::strip_reserved(map);"));

        let mut meta = json!({
            "flow": {"v": 1}, "flow_visit": 3, "emitted_by": "orchestrator", "command_id": "c1"
        });
        EngineMeta::strip_reserved(meta.as_object_mut().unwrap());
        assert_eq!(meta, json!({"command_id": "c1"}));
    }
}
