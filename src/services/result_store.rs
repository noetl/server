//! Result-store service (Result Store MVP,
//! [`noetl/ai-meta#70`](https://github.com/noetl/ai-meta/issues/70)).
//!
//! Wraps `db::queries::result_store` with the business logic that
//! the PUT handler needs: snowflake id generation, byte count +
//! SHA-256 computation, URI construction, and the resolve path.
//!
//! Pattern mirrors `services::secret_audit` (mock-sink tests,
//! struct-level Clone).

use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::Arc;

use crate::db::queries::result_store::{self as queries, ResultStoreRow};
use crate::db::DbPool;
use crate::error::{AppError, AppResult};
use crate::snowflake::SnowflakeGenerator;

// ---------------------------------------------------------------------------
// Wire types
// ---------------------------------------------------------------------------

/// PUT /api/result/{execution_id} request body.
///
/// Wire shape matches the worker's `put_result` call site:
/// `repos/worker/src/client/control_plane.rs:557–594`.
/// Fields beyond `{name, data, scope, source_step}` (e.g. `store`,
/// `ttl`, `correlation`, `compress`) are accepted but silently
/// ignored in the MVP — they will be honoured as tier/GC support is
/// added.
#[derive(Debug, Deserialize)]
pub struct PutResultBody {
    /// Logical name for the result (usually the step name).
    pub name: String,
    /// Arbitrary JSON value to store.
    pub data: serde_json::Value,
    /// Lifecycle scope.  The worker always sends `"execution"`;
    /// any short string is accepted.
    #[serde(default = "default_scope")]
    pub scope: String,
    /// Step that produced this result (optional).
    pub source_step: Option<String>,
    // Accepted but not yet implemented:
    #[serde(default)]
    pub store: Option<String>,
    #[serde(default)]
    pub ttl: Option<String>,
    #[serde(default)]
    pub correlation: Option<serde_json::Value>,
    #[serde(default)]
    pub compress: bool,
}

fn default_scope() -> String {
    "execution".to_string()
}

/// PUT response — mirrors the Python `ResultPutResponse` and the
/// worker's `ResultPutResponse` struct in
/// `repos/worker/src/client/control_plane.rs:34–50`.
#[derive(Debug, Serialize)]
pub struct ResultPutResponse {
    /// `noetl://execution/<eid>/result/<name>/<id>` URI.
    pub r#ref: String,
    /// Storage tier used (`"db"` for the MVP single-tier path).
    pub store: String,
    /// Lifecycle scope echoed from the request.
    pub scope: String,
    /// Serialised size in bytes.
    pub bytes: u64,
    /// SHA-256 hex digest of the serialised JSON.
    pub sha256: Option<String>,
    /// Expiry — always `null` in the MVP.
    pub expires_at: Option<String>,
}

/// Parsed components of a `noetl://execution/<eid>/result/<name>/<id>` URI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoetlRef {
    pub execution_id: i64,
    pub name: String,
    pub result_id: i64,
}

// ---------------------------------------------------------------------------
// URI parser
// ---------------------------------------------------------------------------

/// Parse a `noetl://execution/<eid>/result/<name>/<id>` URI into
/// typed parts.
///
/// Returns an error on any structural mismatch so the handler can
/// respond 400 rather than propagating a panic.
///
/// ```
/// # use noetl_server::services::result_store::parse_noetl_ref;
/// let r = parse_noetl_ref("noetl://execution/123/result/my_step/456").unwrap();
/// assert_eq!(r.execution_id, 123);
/// assert_eq!(r.name, "my_step");
/// assert_eq!(r.result_id, 456);
/// ```
pub fn parse_noetl_ref(s: &str) -> Result<NoetlRef, String> {
    // Expected: noetl://execution/<eid>/result/<name>/<id>
    let path = s
        .strip_prefix("noetl://")
        .ok_or_else(|| format!("URI must start with 'noetl://', got: {s:?}"))?;

    let parts: Vec<&str> = path.split('/').collect();
    // parts: ["execution", "<eid>", "result", "<name>", "<id>"]
    if parts.len() < 5 {
        return Err(format!(
            "URI must have 5 path segments after 'noetl://', got {}: {s:?}",
            parts.len()
        ));
    }
    if parts[0] != "execution" {
        return Err(format!(
            "First path segment must be 'execution', got {:?} in {s:?}",
            parts[0]
        ));
    }
    if parts[2] != "result" {
        return Err(format!(
            "Third path segment must be 'result', got {:?} in {s:?}",
            parts[2]
        ));
    }

    let execution_id = parts[1]
        .parse::<i64>()
        .map_err(|_| format!("execution_id segment {:?} is not an i64 in {s:?}", parts[1]))?;

    // name may contain slashes in future — for now the worker emits
    // simple step names; join everything between index 3 and the last
    // segment to be forward-compatible.
    if parts.len() < 5 {
        return Err(format!("URI missing result_id segment: {s:?}"));
    }
    let result_id_str = parts[parts.len() - 1];
    let result_id = result_id_str.parse::<i64>().map_err(|_| {
        format!(
            "result_id segment {:?} is not an i64 in {s:?}",
            result_id_str
        )
    })?;

    // Name is everything between index 3 and the last segment.
    let name = parts[3..parts.len() - 1].join("/");
    if name.is_empty() {
        return Err(format!("name segment is empty in URI {s:?}"));
    }

    Ok(NoetlRef {
        execution_id,
        name,
        result_id,
    })
}

// ---------------------------------------------------------------------------
// Canonical-or-legacy result reference (noetl/ai-meta#104 Phase A)
// ---------------------------------------------------------------------------

/// A `noetl://` result reference in either shape the platform now produces.
///
/// The worker stamps the **canonical** logical Resource Locator
/// (`reference.uri`) additively on over-budget references (noetl/ai-meta#104
/// R02b), while the server still mints + resolves the **legacy** execution ref
/// (`reference.ref`).  Phase A teaches the server to *accept* both via the
/// shared [`noetl_locator`] implementation so later phases can migrate
/// consumption without a flag-day rename.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResultRef {
    /// Legacy `noetl://execution/<eid>/result/<name>/<id>` — what the server
    /// mints today and what the resolve path keys off (`result_id` is the
    /// `noetl.result_store` row id).
    Legacy(NoetlRef),
    /// Canonical `noetl://<tenant>/<project>/results/<eid>/<step>/<frame>/<row>/<attempt>`
    /// — the stable, location-independent logical name from
    /// [`noetl_locator::ResourceLocator`].
    Canonical(noetl_locator::ResourceLocator),
}

impl ResultRef {
    /// The shape label recorded on `noetl_result_uri_accept_total{outcome}`.
    pub fn shape(&self) -> &'static str {
        match self {
            ResultRef::Legacy(_) => "legacy",
            ResultRef::Canonical(_) => "canonical",
        }
    }
}

/// Parse a `noetl://` result reference, **accepting both** the legacy
/// execution-scoped shape and the canonical logical Resource Locator
/// (noetl/ai-meta#104 Phase A).
///
/// Routes on the first path segment: `execution/...` is the legacy shape
/// (detected via [`noetl_locator::is_legacy_execution_ref`]) and keeps
/// the server's own richer legacy parse (which extracts the numeric
/// `result_id` the resolve path needs — the locator's legacy parse is a
/// structural check only).  Anything else is parsed as the canonical
/// `<tenant>/<project>/<kind>/<logical_path>` locator.
///
/// Returns a human-readable error string on a structural mismatch so the
/// caller can log + count without panicking — Phase A never fails an event on
/// a bad reference.
pub fn parse_result_ref(uri: &str) -> Result<ResultRef, String> {
    use noetl_locator::{is_legacy_execution_ref, ResourceLocator};

    if is_legacy_execution_ref(uri) {
        return parse_noetl_ref(uri).map(ResultRef::Legacy);
    }
    ResourceLocator::parse(uri)
        .map(ResultRef::Canonical)
        .map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// Service
// ---------------------------------------------------------------------------

/// Result-store service — wraps the query layer with id generation
/// and hashing.
#[derive(Clone)]
pub struct ResultStoreService {
    pool: DbPool,
    snowflake: Arc<SnowflakeGenerator>,
}

/// The object backend, built once. `ObjectBackend::from_env` logs its selection
/// on construction, so building it per call would both spam that line and
/// rebuild an HTTP client on a path that runs per result read.
fn object_backend() -> &'static crate::services::object_backend::ObjectBackend {
    static B: std::sync::OnceLock<crate::services::object_backend::ObjectBackend> =
        std::sync::OnceLock::new();
    B.get_or_init(crate::services::object_backend::ObjectBackend::from_env)
}

impl ResultStoreService {
    pub fn new(pool: DbPool, snowflake: Arc<SnowflakeGenerator>) -> Self {
        Self { pool, snowflake }
    }

    /// Mint the `noetl.result_store` row + its `ResultPutResponse` from a
    /// request body, **without** touching the DB.
    ///
    /// Shared by [`put`](Self::put) (which then INSERTs the row) and
    /// [`mint_ref_only`](Self::mint_ref_only) (which drops it).  Steps 1–3 of the
    /// store contract: serialise → measure + SHA-256 → mint snowflake → build URI.
    fn prepare(
        &self,
        execution_id: i64,
        body: &PutResultBody,
    ) -> AppResult<(ResultStoreRow, ResultPutResponse)> {
        // Serialise to measure bytes + compute hash.
        let serialised = serde_json::to_vec(&body.data)
            .map_err(|e| AppError::Internal(format!("result_store.put: serialise: {e}")))?;
        let bytes = serialised.len() as i64;
        let sha256_hex = hex::encode(Sha256::digest(&serialised));

        // Mint a fresh snowflake id.
        let result_id = self
            .snowflake
            .generate()
            .map_err(|e| AppError::Internal(format!("result_store.put: snowflake: {e}")))?;

        // Build the noetl:// URI.
        let noetl_ref = format!(
            "noetl://execution/{}/result/{}/{}",
            execution_id, body.name, result_id
        );

        let row = ResultStoreRow {
            result_id,
            execution_id,
            name: body.name.clone(),
            scope: body.scope.clone(),
            source_step: body.source_step.clone(),
            data: body.data.clone(),
            bytes,
            sha256: sha256_hex.clone(),
            media_type: "application/json".to_string(),
            created_at: Utc::now(),
            expires_at: None,
        };

        let response = ResultPutResponse {
            r#ref: noetl_ref,
            store: "db".to_string(),
            scope: body.scope.clone(),
            bytes: bytes as u64,
            sha256: Some(sha256_hex),
            expires_at: None,
        };

        Ok((row, response))
    }

    /// Store one result and return the minted `ResultPutResponse`.
    ///
    /// Steps:
    /// 1. Serialise `data` → JSON bytes; measure + SHA-256.
    /// 2. Mint a snowflake `result_id`.
    /// 3. Build the `noetl://` URI.
    /// 4. INSERT into `noetl.result_store`.
    /// 5. Return the response.
    pub async fn put(
        &self,
        execution_id: i64,
        body: &PutResultBody,
    ) -> AppResult<ResultPutResponse> {
        let (row, response) = self.prepare(execution_id, body)?;
        queries::insert(&self.pool, &row).await?;
        Ok(response)
    }

    /// Mint the `ResultPutResponse` **without** writing the `noetl.result_store`
    /// row — the dual-write-retired path (noetl/ai-meta#104 OQ5,
    /// `NOETL_RESULT_STORE_DUAL_WRITE=false`).
    ///
    /// Returns a byte-identical response to [`put`](Self::put) (same minted ref,
    /// same `bytes`/`sha256`/`scope`/`store`), so the worker's `reference` block is
    /// unchanged — but no row is persisted.  The #104 result tier is the
    /// authoritative byte source under the minting flip, so resolution still
    /// serves from the tier; this only stops the dead-weight store write.  Existing
    /// rows are untouched (frozen), so flipping the flag back re-arms the
    /// dual-write one step away.
    pub fn mint_ref_only(
        &self,
        execution_id: i64,
        body: &PutResultBody,
    ) -> AppResult<ResultPutResponse> {
        let (_row, response) = self.prepare(execution_id, body)?;
        Ok(response)
    }

    /// Resolve a parsed `NoetlRef` back to the stored `data` JSON.
    ///
    /// Returns the raw `data` JSONB value the caller stored.  The
    /// tools layer (`result_fetch`) expects the response body IS the
    /// data, not a wrapper.
    ///
    /// Reads `noetl.result_store` first and, on a miss, the #104 object tier
    /// (noetl/ai-meta#343 FIX 3). The fallback lives HERE, in the service,
    /// rather than in one handler, because the store has six read sites — the
    /// resolve endpoint, four in `handlers::events` (including
    /// `hydrate_result_references`, which is what turns an over-budget child
    /// result into the parent's rendered input) and the execution status view.
    /// Measured in kind on 2026-09-16: fixing only the HTTP handler left the
    /// parent bind returning 0 items, because the path that actually feeds it
    /// is `services::execution`, which calls this method directly and never
    /// goes through the endpoint.
    ///
    /// Returns `None` only when neither tier has it (caller maps to 404).
    pub async fn resolve(&self, noetl_ref: &NoetlRef) -> AppResult<Option<serde_json::Value>> {
        let row = queries::get_by_ref(
            &self.pool,
            noetl_ref.execution_id,
            &noetl_ref.name,
            noetl_ref.result_id,
        )
        .await?;
        if let Some(r) = row {
            return Ok(Some(r.data));
        }
        match self.resolve_legacy_from_tier(noetl_ref).await {
            Ok(Some((data, candidates))) => {
                if candidates > 1 {
                    tracing::warn!(
                        execution_id = noetl_ref.execution_id,
                        name = %noetl_ref.name,
                        "result_store.resolve: legacy ref matched more than one tier object \
                         for this step; served the newest",
                    );
                }
                tracing::info!(
                    execution_id = noetl_ref.execution_id,
                    name = %noetl_ref.name,
                    "result_store.resolve: legacy store miss served from the #104 tier",
                );
                crate::metrics::record_result_store_tier_fallback("served");
                Ok(Some(data))
            }
            Ok(None) => {
                crate::metrics::record_result_store_tier_fallback("miss");
                Ok(None)
            }
            // The fallback is additive. Its own failure must degrade to
            // not-found — the answer the caller got before it existed — never
            // turn a 404 into a 500 or fail an event read.
            Err(e) => {
                tracing::warn!(
                    execution_id = noetl_ref.execution_id,
                    name = %noetl_ref.name,
                    error = %e,
                    "result_store.resolve: tier fallback failed; answering not-found",
                );
                crate::metrics::record_result_store_tier_fallback("error");
                Ok(None)
            }
        }
    }

    /// Read `noetl.result_store` ONLY — no tier fallback.
    ///
    /// For callers that need to know whether the legacy ROW exists, rather than
    /// whether the result is retrievable. Nothing on the read path wants this
    /// today; it exists so a future caller can ask that question without
    /// re-opening the fallback.
    pub async fn resolve_store_only(
        &self,
        noetl_ref: &NoetlRef,
    ) -> AppResult<Option<serde_json::Value>> {
        let row = queries::get_by_ref(
            &self.pool,
            noetl_ref.execution_id,
            &noetl_ref.name,
            noetl_ref.result_id,
        )
        .await?;
        Ok(row.map(|r| r.data))
    }

    /// The set of §7 object-key prefixes a legacy ref's result could live under.
    ///
    /// The physical key is
    /// `noetl/env=…/region=…/cell=…/shard=…/tenant=…/project=…/date=…/execution=<eid>/results/<step>/<frame>/<row>/<attempt>.<ext>`.
    /// A legacy ref carries only `<eid>` and `<step>` — but everything to the
    /// left of `execution=` is derivable here: env/region/cell and the shard
    /// space come from the same `NOETL_RESULT_CELL*` env the materializer
    /// writes with, the shard itself is `shard_key(tenant, project, eid)` (it
    /// does NOT depend on step/frame/row/attempt), and the date partition comes
    /// from the execution-id snowflake rather than the wall clock.
    ///
    /// Neighbouring dates are included because the date is the one segment
    /// derived rather than configured. Getting it wrong by a day would make the
    /// fallback silently never fire, which is the failure mode this whole issue
    /// is about; two extra list calls on a miss is a cheap insurance premium.
    fn tier_step_prefixes(execution_id: i64, step: &str) -> Vec<String> {
        let reg = crate::services::cell_registry::CellRegistry::from_env(object_backend());
        tier_step_prefixes_in(&reg, execution_id, step)
    }
}

/// The prefix derivation itself, taking the registry explicitly.
///
/// Split out from the env-reading wrapper so it is testable against REAL
/// object keys without touching process env — see the tests below, which pin it
/// against five keys read from the prod GCS bucket and four from kind.
fn tier_step_prefixes_in(
    reg: &crate::services::cell_registry::CellRegistry,
    execution_id: i64,
    step: &str,
) -> Vec<String> {
    {
        use chrono::{Duration, TimeZone, Utc};

        let cell = reg
            .cells
            .iter()
            .find(|c| c.cell == reg.default_cell)
            .or_else(|| reg.cells.first());
        let Some(cell) = cell else {
            return Vec::new();
        };
        // Tenant/project are the locator defaults: a legacy ref predates the
        // canonical naming and carries neither.
        let shard = noetl_locator::shard_key(
            "default",
            "default",
            Some(&execution_id.to_string()),
            reg.shard_count,
        );
        let mint_ms = ((execution_id as u64) >> 22) + crate::snowflake::NOETL_EPOCH_MS;
        let base = Utc
            .timestamp_millis_opt(mint_ms as i64)
            .single()
            .unwrap_or_else(Utc::now);

        [0i64, -1, 1]
            .iter()
            .map(|d| (base + Duration::days(*d)).format("%Y-%m-%d").to_string())
            .map(|date| {
                format!(
                    "noetl/env={}/region={}/cell={}/shard=s{:04}/tenant=default/project=default/\
                     date={}/execution={}/results/{}/",
                    cell.env, cell.region, cell.cell, shard, date, execution_id, step
                )
            })
            .collect()
    }
}

impl ResultStoreService {
    /// Resolve a **legacy** result reference from the #104 object tier when the
    /// `noetl.result_store` row does not exist (noetl/ai-meta#343 FIX 3).
    ///
    /// The legacy store is only written while `NOETL_RESULT_STORE_DUAL_WRITE` is
    /// on. Once it is retired, every reference minted as a legacy ref — by an
    /// older execution, or by a worker pool that did not get
    /// `NOETL_RESULT_MINT_AUTHORITATIVE` — resolves to nothing, even though the
    /// bytes are in the tier under a canonical key. That is not a cache miss:
    /// the consumer silently receives a bare reference instead of its data.
    /// Measured on prod 2026-09-15 as a 0.19 s 404 while 214,805 bytes sat in
    /// the tier; downstream, `hotel-cards` returned 0 hotels.
    ///
    /// ⚠ This goes through [`ObjectBackend`], NOT a query against
    /// `noetl.object_store`. The first version of this method used raw SQL and
    /// would have found **nothing on prod**: `NOETL_OBJECT_STORE_BACKEND=gcs`
    /// there (bucket `shastaratech-noetl-prod-results`, and the server's own
    /// `noetl_object_store_ops_total{backend="gcs"}` shows 606 puts / 142 gets),
    /// so that table holds none of the results this is meant to find. It passed
    /// in kind only because kind runs the Postgres backend — the exact
    /// "validated one environment short of the real one" mistake that produced
    /// the three prior failed fixes for this bug.
    ///
    /// Scoped to the JSON tier: it holds the scrubbed `result.context`,
    /// byte-identical to what the legacy row held, so the resolve contract is
    /// unchanged. Tabular results tier as Arrow Feather and are decoded by the
    /// worker's `resolve_by_urn`, which owns an arrow dependency the control
    /// plane deliberately does not carry.
    ///
    /// Returns `(data, candidates)` so the caller can warn when a step tiered
    /// more than one object (multi-frame or retried) and the newest was chosen.
    /// "Newest" is the last written JSON object in the first date partition that
    /// yields one; later partitions are not consulted.
    /// Returns `None` when the tier has nothing either — a real 404.
    pub async fn resolve_legacy_from_tier(
        &self,
        noetl_ref: &NoetlRef,
    ) -> AppResult<Option<(serde_json::Value, usize)>> {
        let backend = object_backend();
        for prefix in Self::tier_step_prefixes(noetl_ref.execution_id, &noetl_ref.name) {
            // Newest by write time, not by coordinates: a retry of frame 0 can
            // land after frame 2.
            let Some((key, candidates)) = backend.newest_json_key(&self.pool, &prefix).await?
            else {
                continue;
            };
            let Some(obj) = backend.get(&self.pool, &key).await? else {
                continue;
            };
            let value: serde_json::Value = serde_json::from_slice(&obj.bytes).map_err(|e| {
                AppError::Internal(format!(
                    "result_store.resolve_legacy_from_tier: decode JSON tier: {e}"
                ))
            })?;
            return Ok(Some((value, candidates)));
        }

        // Postgres-backend fallback: match on the placement-independent key
        // SUFFIX. This needs no cell/date derivation at all, so it still finds
        // the object when the derived prefix above is wrong — worth keeping as
        // the belt to the prefix walk's braces, and it is what the anchoring
        // tests cover. Meaningless for GCS (no suffix search), hence
        // backend-gated rather than unconditional.
        if matches!(
            backend,
            crate::services::object_backend::ObjectBackend::Postgres
        ) {
            let found = crate::db::queries::object_store::get_result_tier_json_by_step(
                &self.pool,
                noetl_ref.execution_id,
                &noetl_ref.name,
            )
            .await?;
            if let Some((obj, candidates)) = found {
                let value: serde_json::Value = serde_json::from_slice(&obj.bytes).map_err(|e| {
                    AppError::Internal(format!(
                        "result_store.resolve_legacy_from_tier: decode JSON tier: {e}"
                    ))
                })?;
                return Ok(Some((value, candidates)));
            }
        }
        Ok(None)
    }

    /// Resolve a **canonical** result reference
    /// (`noetl://<tenant>/<project>/results/<eid>/<step>/<frame>/<row>/<attempt>`)
    /// from the #104 object tier (noetl/ai-meta#104 Phase C read path).
    ///
    /// Under the dual-write-retired regime (`NOETL_RESULT_STORE_DUAL_WRITE=false`,
    /// `NOETL_RESULT_MINT_AUTHORITATIVE=true`) the legacy `noetl.result_store`
    /// row is not written — the object tier is the authoritative byte source. The
    /// worker exposes the canonical logical URI as a step's `_ref`, so the
    /// explicit `artifact get` / `result_fetch` lazy-load surface arrives here
    /// with a `Canonical` reference. Resolve it from the JSON tier (the byte
    /// source is the scrubbed `result.context`, byte-identical to what the legacy
    /// `result_store` row held). Tabular (Feather) tiers are resolved via the
    /// worker's `resolve_by_urn` bulk-binding path.
    ///
    /// Returns `None` when no matching tier object exists (caller → 404).
    pub async fn resolve_canonical(
        &self,
        loc: &noetl_locator::ResourceLocator,
    ) -> AppResult<Option<serde_json::Value>> {
        let coords = match noetl_locator::ResultCoordinates::from_locator(loc) {
            Ok(c) => c,
            // A non-`results` locator (e.g. a datasets/ URI) is not a resolvable
            // result reference — treat as not-found rather than an error.
            Err(_) => return Ok(None),
        };

        // noetl/server#438 — read through `ObjectBackend`, not SQL.
        //
        // This used to be a `LIKE`-suffix query against `noetl.object_store`,
        // which meant it was **blind on production**: prod runs
        // `NOETL_OBJECT_STORE_BACKEND=gcs` (bucket
        // `shastaratech-noetl-prod-results`, and the server's own
        // `noetl_object_store_ops_total{backend="gcs"}` shows the traffic), so
        // the table it searched holds none of the results it was asked for.
        // Every canonical reference resolved to `None` → HTTP 404, silently,
        // because a miss and a genuinely-absent result are the same answer at
        // the call site.
        //
        // It passed its tests because kind runs the Postgres backend — the same
        // "validated one environment short of the real one" trap that produced
        // the failed fixes in noetl/ai-meta#343 and was caught there before
        // merge (noetl/server#437). This is that fix applied to the path it was
        // deliberately not widened to at the time.
        //
        // A canonical ref is the EASY case: it carries
        // `(execution_id, step, frame, row, attempt)`, so the §7 key is exact —
        // one `get`, no listing and no prefix walk. The placement half of the
        // key comes from the same derivation the legacy fallback uses, pinned
        // against nine real object keys (five prod, four kind).
        let backend = object_backend();
        let tail = format!("{}/{}/{}.json", coords.frame, coords.row, coords.attempt);
        for prefix in Self::tier_step_prefixes(coords.execution_id, &coords.step) {
            let key = format!("{prefix}{tail}");
            if let Some(obj) = backend.get(&self.pool, &key).await? {
                return Ok(Some(Self::decode_tier_json(&obj.bytes)?));
            }
        }

        // Postgres-backend fallback: the placement-independent key SUFFIX.
        // Needs no cell or date derivation, so it still resolves when the
        // derived prefix is wrong — the same belt-and-braces the legacy path
        // carries. Meaningless for GCS (no suffix search), hence backend-gated.
        if matches!(
            backend,
            crate::services::object_backend::ObjectBackend::Postgres
        ) {
            let logical_tail = format!(
                "{}/{}/{}/{}",
                coords.step, coords.frame, coords.row, coords.attempt
            );
            if let Some(o) = crate::db::queries::object_store::get_result_tier_json(
                &self.pool,
                coords.execution_id,
                &logical_tail,
            )
            .await?
            {
                return Ok(Some(Self::decode_tier_json(&o.bytes)?));
            }
        }
        Ok(None)
    }

    fn decode_tier_json(bytes: &[u8]) -> AppResult<serde_json::Value> {
        serde_json::from_slice(bytes)
            .map_err(|e| AppError::Internal(format!("result_store: decode JSON tier: {e}")))
    }
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // --- §7 key derivation for the legacy tier fallback (noetl/ai-meta#343) ---

    fn registry(
        env: &str,
        region: &str,
        cell: &str,
        shard_count: u32,
    ) -> crate::services::cell_registry::CellRegistry {
        crate::services::cell_registry::CellRegistry {
            shard_count,
            default_cell: cell.to_string(),
            cells: vec![crate::services::cell_registry::CellEntry {
                cell: cell.to_string(),
                env: env.to_string(),
                region: region.to_string(),
                provider: "gcs".to_string(),
                bucket: String::new(),
                endpoint: String::new(),
            }],
        }
    }

    /// ⚠ PINNED AGAINST REAL OBJECT KEYS, read from the production GCS bucket
    /// `shastaratech-noetl-prod-results` on 2026-09-16.
    ///
    /// A legacy ref carries only `(execution_id, step)`; everything to the left
    /// of `execution=` has to be *derived*, and the whole fallback silently
    /// never fires if that derivation is off by one segment. Derivation is
    /// exactly the kind of thing that looks right and is wrong, so these are the
    /// real keys rather than keys this test made up.
    ///
    /// The two derived segments are the ones to watch:
    ///   * `shard` is `shard_key(tenant, project, execution_id) % shard_count` —
    ///     note it does NOT depend on step/frame/row/attempt, which is what
    ///     makes a step-level prefix possible at all;
    ///   * `date` comes from the execution-id snowflake, not the wall clock, so
    ///     a result read back weeks later still resolves.
    #[test]
    fn the_step_prefix_matches_real_production_object_keys() {
        let reg = registry("prod", "usc1", "usc1-a", 256);
        for (eid, step, want) in [
            (358337687603650560i64, "hotelbeds_dispatch",
             "noetl/env=prod/region=usc1/cell=usc1-a/shard=s0004/tenant=default/project=default/date=2026-09-15/execution=358337687603650560/results/hotelbeds_dispatch/"),
            (358387240549752832, "hotelbeds_dispatch",
             "noetl/env=prod/region=usc1/cell=usc1-a/shard=s0004/tenant=default/project=default/date=2026-09-15/execution=358387240549752832/results/hotelbeds_dispatch/"),
            (351442299651104768, "firestore_dispatch",
             "noetl/env=prod/region=usc1/cell=usc1-a/shard=s0004/tenant=default/project=default/date=2026-08-27/execution=351442299651104768/results/firestore_dispatch/"),
            (358157628485935104, "duffel_dispatch",
             "noetl/env=prod/region=usc1/cell=usc1-a/shard=s0007/tenant=default/project=default/date=2026-09-15/execution=358157628485935104/results/duffel_dispatch/"),
            (351442533462581248, "firestore_dispatch",
             "noetl/env=prod/region=usc1/cell=usc1-a/shard=s0007/tenant=default/project=default/date=2026-08-27/execution=351442533462581248/results/firestore_dispatch/"),
        ] {
            let got = tier_step_prefixes_in(&reg, eid, step);
            assert_eq!(
                got.first().map(String::as_str),
                Some(want),
                "derived prefix does not match the real production key for \
                 execution {eid} step {step}.\nA wrong prefix makes the tier \
                 fallback list an empty prefix and report not-found — the exact \
                 silent failure it exists to remove."
            );
        }
    }

    /// The same derivation against keys read from the kind cluster's Postgres
    /// object store, which runs a different cell seed (`dev`/`local`/`local-0`).
    /// Both environments have to work off one formula.
    #[test]
    fn the_step_prefix_matches_real_kind_object_keys() {
        let reg = registry("dev", "local", "local-0", 256);
        for (eid, step, want) in [
            (358488951972958208i64, "emit",
             "noetl/env=dev/region=local/cell=local-0/shard=s0184/tenant=default/project=default/date=2026-09-16/execution=358488951972958208/results/emit/"),
            (358494482770956288, "emit",
             "noetl/env=dev/region=local/cell=local-0/shard=s0066/tenant=default/project=default/date=2026-09-16/execution=358494482770956288/results/emit/"),
            (358494179833155584, "fetch",
             "noetl/env=dev/region=local/cell=local-0/shard=s0207/tenant=default/project=default/date=2026-09-16/execution=358494179833155584/results/fetch/"),
            (358494181552820224, "emit",
             "noetl/env=dev/region=local/cell=local-0/shard=s0090/tenant=default/project=default/date=2026-09-16/execution=358494181552820224/results/emit/"),
        ] {
            assert_eq!(
                tier_step_prefixes_in(&reg, eid, step).first().map(String::as_str),
                Some(want),
                "derived prefix does not match the real kind key for execution {eid} step {step}"
            );
        }
    }

    /// noetl/server#438 — a canonical ref resolves to an EXACT key, and it is
    /// the same derivation the legacy fallback uses plus the frame/row/attempt
    /// tail. Pinned against a real production object key so the two paths
    /// cannot drift apart: if this ever stops matching, canonical resolution
    /// goes silently blind again, which is exactly how #438 happened.
    #[test]
    fn the_canonical_key_is_the_step_prefix_plus_the_frame_row_attempt_tail() {
        let reg = registry("prod", "usc1", "usc1-a", 256);
        // Read from gs://shastaratech-noetl-prod-results on 2026-09-16.
        let want = "noetl/env=prod/region=usc1/cell=usc1-a/shard=s0004/tenant=default/project=default/date=2026-09-15/execution=358337687603650560/results/hotelbeds_dispatch/0/0/1.json";
        let prefix = tier_step_prefixes_in(&reg, 358337687603650560, "hotelbeds_dispatch")
            .into_iter()
            .next()
            .expect("a prefix is derived");
        assert_eq!(
            format!("{prefix}{}/{}/{}.json", 0, 0, 1),
            want,
            "the canonical key must reconstruct a real production object key"
        );
    }

    /// Neighbouring dates are probed because the date is the one segment that is
    /// derived rather than configured. An off-by-one there would make the
    /// fallback never fire, which is indistinguishable from the bug.
    #[test]
    fn the_prefix_walk_covers_the_neighbouring_date_partitions() {
        let reg = registry("prod", "usc1", "usc1-a", 256);
        let got = tier_step_prefixes_in(&reg, 358337687603650560, "hotelbeds_dispatch");
        assert_eq!(
            got.len(),
            3,
            "expected the snowflake date plus one either side"
        );
        assert!(
            got[0].contains("date=2026-09-15"),
            "the snowflake date must be tried FIRST"
        );
        assert!(got[1].contains("date=2026-09-14"));
        assert!(got[2].contains("date=2026-09-16"));
    }

    /// A shard space of a different size must move the shard segment — proof the
    /// value is derived from the registry rather than baked in.
    #[test]
    fn the_shard_segment_follows_the_registrys_shard_count() {
        let eid = 358337687603650560;
        let a = tier_step_prefixes_in(&registry("prod", "usc1", "usc1-a", 256), eid, "s");
        let b = tier_step_prefixes_in(&registry("prod", "usc1", "usc1-a", 512), eid, "s");
        assert!(a[0].contains("shard=s0004"), "got {}", a[0]);
        assert!(b[0].contains("shard=s0260"), "got {}", b[0]);

        // And the cell seed moves env/region/cell — kind and prod share one
        // formula and differ only in this configured part.
        let k = tier_step_prefixes_in(&registry("dev", "local", "local-0", 256), eid, "s");
        assert!(
            k[0].starts_with("noetl/env=dev/region=local/cell=local-0/shard=s0004/"),
            "got {}",
            k[0]
        );
    }

    // --- mint_ref_only (dual-write retirement, #104 OQ5) ---

    /// `mint_ref_only` is the `NOETL_RESULT_STORE_DUAL_WRITE=false` path: it must
    /// mint a byte-identical `ResultPutResponse` **without** touching the DB. We
    /// prove that by handing it a lazy pool pointed at an unreachable address —
    /// if it ever connected, the call would error; it doesn't.
    #[tokio::test]
    async fn mint_ref_only_builds_ref_without_db_write() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://invalid:invalid@127.0.0.1:1/none")
            .expect("lazy pool construction must not connect");
        let snowflake = Arc::new(SnowflakeGenerator::new(1).expect("machine id 1 is valid"));
        let svc = ResultStoreService::new(pool, snowflake);

        let body = PutResultBody {
            name: "my_step".to_string(),
            data: serde_json::json!({ "columns": ["id"], "rows": [[1], [2], [3]] }),
            scope: "execution".to_string(),
            source_step: Some("my_step".to_string()),
            store: None,
            ttl: None,
            correlation: None,
            compress: false,
        };

        let resp = svc
            .mint_ref_only(42, &body)
            .expect("mint_ref_only must succeed without the DB");

        // Byte-identical response shape to `put` (sans the row): minted ref on the
        // canonical coordinates, store label, real byte count + sha256.
        assert!(
            resp.r#ref
                .starts_with("noetl://execution/42/result/my_step/"),
            "ref tail: {}",
            resp.r#ref
        );
        assert_eq!(resp.store, "db");
        assert_eq!(resp.scope, "execution");
        assert!(resp.bytes > 0, "byte count must be measured");
        assert!(resp.sha256.is_some(), "sha256 must be computed");
        // The ref parses back cleanly (the worker's reference block stays valid).
        let parsed = parse_noetl_ref(&resp.r#ref).expect("minted ref must parse");
        assert_eq!(parsed.execution_id, 42);
        assert_eq!(parsed.name, "my_step");
    }

    // --- parse_noetl_ref ---

    #[test]
    fn parses_standard_worker_emit() {
        let r = parse_noetl_ref("noetl://execution/7654321/result/my_step/1234567890")
            .expect("valid URI must parse");
        assert_eq!(r.execution_id, 7654321);
        assert_eq!(r.name, "my_step");
        assert_eq!(r.result_id, 1234567890);
    }

    #[test]
    fn parses_step_name_with_slash() {
        // Forward-compat: name segment may have slashes (future).
        let r = parse_noetl_ref("noetl://execution/1/result/a/b/999")
            .expect("slash in name must parse");
        assert_eq!(r.execution_id, 1);
        assert_eq!(r.name, "a/b");
        assert_eq!(r.result_id, 999);
    }

    #[test]
    fn rejects_wrong_scheme() {
        assert!(parse_noetl_ref("http://execution/1/result/step/2").is_err());
    }

    #[test]
    fn rejects_too_few_segments() {
        assert!(parse_noetl_ref("noetl://execution/1/result").is_err());
    }

    #[test]
    fn rejects_non_numeric_execution_id() {
        assert!(parse_noetl_ref("noetl://execution/abc/result/step/1").is_err());
    }

    #[test]
    fn rejects_non_numeric_result_id() {
        assert!(parse_noetl_ref("noetl://execution/1/result/step/xyz").is_err());
    }

    #[test]
    fn rejects_wrong_first_segment() {
        assert!(parse_noetl_ref("noetl://workflow/1/result/step/2").is_err());
    }

    #[test]
    fn rejects_wrong_third_segment() {
        assert!(parse_noetl_ref("noetl://execution/1/artifact/step/2").is_err());
    }

    // --- parse_result_ref: accepts BOTH shapes (noetl/ai-meta#104 Phase A) ---

    #[test]
    fn result_ref_accepts_legacy_shape() {
        let r = parse_result_ref("noetl://execution/123/result/my_step/456")
            .expect("legacy ref must parse");
        assert_eq!(r.shape(), "legacy");
        match r {
            ResultRef::Legacy(l) => {
                assert_eq!(l.execution_id, 123);
                assert_eq!(l.name, "my_step");
                assert_eq!(l.result_id, 456);
            }
            other => panic!("expected Legacy, got {other:?}"),
        }
    }

    #[test]
    fn result_ref_accepts_canonical_logical_uri() {
        // The exact shape the worker stamps as `reference.uri` (frame 2, row 4
        // cursor body result) — see repos/worker/src/executor/command.rs.
        let uri = "noetl://default/default/results/325/load_next_facility/2/4/1";
        let r = parse_result_ref(uri).expect("canonical URI must parse");
        assert_eq!(r.shape(), "canonical");
        match r {
            ResultRef::Canonical(loc) => {
                assert_eq!(loc.tenant, "default");
                assert_eq!(loc.project, "default");
                assert_eq!(loc.kind, "results");
                assert_eq!(loc.logical_path, "325/load_next_facility/2/4/1");
            }
            other => panic!("expected Canonical, got {other:?}"),
        }
    }

    #[test]
    fn result_ref_canonical_with_tenant_project() {
        let r = parse_result_ref("noetl://t_acme/p_gen/results/1/start/0/0/1")
            .expect("tenant/project canonical URI must parse");
        assert_eq!(r.shape(), "canonical");
    }

    #[test]
    fn result_ref_rejects_malformed() {
        // Wrong scheme, too-few segments, and empty segments are all errors —
        // the caller logs + counts `malformed` and leaves the event untouched.
        assert!(parse_result_ref("https://t/p/results/1/s/0/0/1").is_err());
        assert!(parse_result_ref("noetl://t/p/results").is_err());
        assert!(parse_result_ref("noetl://t//results/x").is_err());
        // A legacy-looking ref with a non-numeric id still routes to the legacy
        // parser and fails there (not silently accepted as canonical).
        assert!(parse_result_ref("noetl://execution/abc/result/step/1").is_err());
    }

    // --- URI construction round-trip (no DB) ---

    #[test]
    fn uri_format_round_trips_through_parser() {
        let eid: i64 = 9876543210;
        let name = "output_select";
        let result_id: i64 = 1122334455;
        let uri = format!("noetl://execution/{eid}/result/{name}/{result_id}");
        let parsed = parse_noetl_ref(&uri).unwrap();
        assert_eq!(parsed.execution_id, eid);
        assert_eq!(parsed.name, name);
        assert_eq!(parsed.result_id, result_id);
    }

    // --- sha256 + bytes helpers (no DB) ---

    #[test]
    fn serialise_and_hash_are_deterministic() {
        let data = serde_json::json!({"rows": [1, 2, 3], "columns": ["a"]});
        let bytes = serde_json::to_vec(&data).unwrap();
        let hash = hex::encode(Sha256::digest(&bytes));
        // Second call produces same output.
        let bytes2 = serde_json::to_vec(&data).unwrap();
        let hash2 = hex::encode(Sha256::digest(&bytes2));
        assert_eq!(hash, hash2);
        assert!(!hash.is_empty());
        assert_eq!(hash.len(), 64); // hex of 32-byte SHA-256
    }
}
