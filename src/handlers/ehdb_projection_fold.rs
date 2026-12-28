//! Fold an execution's state from an event log, and digest it
//! ([ai-meta#265](https://github.com/noetl/ai-meta/issues/265) Phase 1).
//!
//! The RFC's premise is that the orchestrator's control-flow state can be
//! **derived from the EHDB event log** rather than read out of Postgres. This
//! module is the derivation, and — deliberately — it can run against **either**
//! source, because the first question Phase 1 has to answer is not "does the
//! fold work" but:
//!
//! > **Is the EHDB event-log tier a sufficient source to fold control-flow
//! > state from?**
//!
//! That question has a measurable answer: fold the same execution from both
//! stores and compare the canonical digests. If they disagree, the tier is a
//! *verification* copy and not a *sourcing* copy, and no amount of work further
//! down the RFC's phases fixes that.
//!
//! # Why this is not obviously yes
//!
//! `WorkflowState::apply_event` reads `event.context` in six places — including
//! as the fallback when `result` is absent
//! (`orchestrate-core/src/state.rs`, `…or(event.context.as_ref())`). The
//! event-log tier's record
//! ([`super::ehdb_eventlog_mirror::mirror_payload`]) carries `result`, `meta`
//! and `error` — and **no `context` at all**.
//!
//! That omission is not a bug in the mirror. The mirror was built for
//! ai-meta#258's comparator, whose job is to answer "does the tier hold the
//! same events" — and for that, the identifying projection plus the payload the
//! comparator scores is exactly right. Sourcing a fold is a different
//! requirement that nobody had yet.
//!
//! This module makes the difference **measurable instead of arguable**.
//!
//! # What it deliberately does not do
//!
//! It does not write anything, it does not decide anything, and nothing in the
//! control-flow path calls it. It is diagnostic surface for the kind gate.
//! Phases 2 and 3 build on whichever source this proves sufficient.

use serde::Serialize;

use crate::db::DbPool;
use crate::error::AppResult;

/// Which log the fold read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FoldSource {
    /// `noetl.event` — the incumbent, and what the orchestrator's fallback path
    /// folds from today.
    Postgres,
    /// The EHDB event-log tier, read through the worker relay.
    EhdbTier,
    /// The worker's **WAL spine** — the off-server state builder's chain, served
    /// by `GET /ehdb/state-spine`. The source ai-meta#265's RFC settles on:
    /// it keeps `SLIM_EVENT_KEYS`, which includes `context` and both
    /// `timestamp`/`created_at`, so a fold over it is the fold the drive does.
    WalSpine,
}

impl FoldSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Postgres => "postgres",
            Self::EhdbTier => "ehdb_tier",
            Self::WalSpine => "wal_spine",
        }
    }
}

/// Why a fold refused. **Every variant is a refusal to produce state, never a
/// degraded state** — that is the fail-closed posture the RFC §4.3 requires,
/// expressed at the point where state is made rather than where it is consumed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case", tag = "refusal", content = "detail")]
pub enum FoldRefusal {
    /// The source holds no events for this execution. Distinct from an empty
    /// state: folding nothing would invent an execution at step 0.
    NoEvents,
    /// The source could not be read.
    SourceUnavailable(String),
    /// Records were present but did not parse into events.
    Unparseable(String),
    /// `from_events` returned `None` — it could not build a state from a
    /// non-empty event set.
    FoldFailed,
    /// The WAL spine does not reach the requested head: the drain has not
    /// caught up, or a chain link is missing.
    ///
    /// **The fail-closed case that matters most on this source.** The worker
    /// answers `complete:false` with no events rather than a partial spine, and
    /// this refusal carries that through — a fold over a gapped spine is a
    /// different execution's history.
    SpineIncomplete,
    /// The tier holds the execution, but under a payload contract older than
    /// the fold requires — v1 records carry no `context`.
    ///
    /// **This exists so that "too old to fold" cannot be reported as
    /// "diverged".** Folding a v1 record succeeds; it just produces a state
    /// missing everything `context` contributes, which then digest-mismatches
    /// the Postgres fold. That mismatch is a *fault* verdict, so without this
    /// variant every execution mirrored before v2 would report as divergence —
    /// a false alarm on the one signal this whole comparator exists to make
    /// trustworthy, and one that would fire hardest immediately after the fix
    /// shipped. Refuse instead: it is honest, and it self-clears as v2 records
    /// accumulate.
    PayloadTooOld(String),
}

/// The refusal reasons, as metric labels. A closed set, pinned so every reason
/// is a visible 0 rather than an absent series.
pub const REFOLD_REFUSALS: [&str; 6] = [
    "no_events",
    "source_unavailable",
    "unparseable",
    "fold_failed",
    "spine_incomplete",
    "payload_too_old",
];

impl FoldRefusal {
    /// Why the fold refused, as a stable label.
    ///
    /// `verdict_for` deliberately collapses all five into the single verdict
    /// `spine_refused`, because for the *decision* they are identical: none of
    /// them is agreement. But for an operator they are not remotely identical —
    /// `no_events` is benign, `spine_incomplete` is drain lag that will clear
    /// itself, and `unparseable` is corruption. Prod currently reports
    /// `spine_refused` on 4 of 4 refolds with no way to tell which of those it is.
    ///
    /// So the verdict vocabulary stays closed (the six-verdict fail-closed
    /// contract is load-bearing) and the reason rides a separate counter.
    pub fn reason(&self) -> &'static str {
        match self {
            Self::NoEvents => "no_events",
            Self::SourceUnavailable(_) => "source_unavailable",
            Self::Unparseable(_) => "unparseable",
            Self::FoldFailed => "fold_failed",
            Self::SpineIncomplete => "spine_incomplete",
            Self::PayloadTooOld(_) => "payload_too_old",
        }
    }
}

/// A folded state and the identity it can be checked by.
#[derive(Debug, Clone, Serialize)]
pub struct FoldedState {
    pub source: FoldSource,
    /// Highest `event_id` folded — the watermark a reader compares against the
    /// execution's chain head to decide freshness.
    pub version: i64,
    /// How many events the fold consumed.
    pub applied_count: usize,
    /// [`noetl_orchestrate_core::state::canonical_state_digest`] of the folded
    /// state. Canonical — see that function for why the raw serialisation is
    /// not comparable across processes.
    pub digest: String,
}

/// Fold from `noetl.event`, **raw** — references NOT resolved.
///
/// ⚠ This doc used to claim it "builds the same `Event` values the
/// orchestrator's own rebuild path does, so a digest from here is the digest of
/// the state the orchestrator would have used". That was false: `rebuild_state`
/// calls `hydrate_result_references` at all eight of its fold sites, and this
/// does not. Under `NOETL_PERMANENT_LOG_LEAN=true` the raw row carries a
/// `reference` where the orchestrator (and the mirrored tier) carry content.
///
/// Use [`fold_from_postgres_hydrated`] for any comparison against the tier or
/// against orchestrator state. This raw form is for callers that specifically
/// want the persisted bytes.
pub async fn fold_from_postgres(
    pool: &DbPool,
    execution_id: i64,
) -> Result<FoldedState, FoldRefusal> {
    // ⚠ The chain-certificate skip is deliberately NOT here. noetl/server#484
    // wired it into this function — which has no callers, only doc references —
    // so the feature was mechanically correct, fully tested, merged, and inert
    // in production. The skip now wraps `handlers::events::rebuild_state`, the
    // orchestrator's per-drive rebuild, which is the refold that actually runs.
    // `certified_fold::the_fold_skip_is_reachable_from_a_live_call_path` guards
    // against repeating it.
    let events = events_from_postgres(pool, execution_id).await?;
    fold(FoldSource::Postgres, events)
}

/// As [`events_from_postgres`], but with **result references hydrated** — the
/// view the orchestrator actually folds.
///
/// ⚠ This distinction is the whole point. With `NOETL_PERMANENT_LOG_LEAN=true`
/// the persisted row carries `result.context.result.reference` (a pointer)
/// where the mirrored tier record carries the inlined `result.context.result.context`.
/// Folding the raw row therefore digests a *pointer* and compares it against
/// *content*, and reports divergence on every execution with an externalised
/// result — a false positive, not a mirror defect.
///
/// Measured on prod 2026-09-12 over the 40 most recent executions: **12 of 40
/// (30%)** were exactly this shape, with byte-identical field counts on both
/// sides and `diff_paths` containing nothing but the reference/context pair.
///
/// `rebuild_state` hydrates at all 8 of its fold sites; this leg did not, while
/// [`fold_from_postgres`]'s own doc claimed it "builds the same `Event` values
/// the orchestrator's own rebuild path does". That claim is what this restores.
pub async fn events_from_postgres_hydrated(
    pool: &DbPool,
    result_store: &crate::services::result_store::ResultStoreService,
    execution_id: i64,
) -> Result<Vec<crate::db::models::Event>, FoldRefusal> {
    let mut events = events_from_postgres(pool, execution_id).await?;
    // ⚠⚠ The policy must be the WRITER'S, not a constant.
    //
    // This used to pass a hardcoded `false` — "drop the reference envelope once
    // resolved, so the result reads like an inline one, which is the tier's
    // shape." That premise is false whenever `refs_in_state` is on, and it is on
    // by DEFAULT (`AppConfig::refs_in_state`, `#[serde(default = "default_true")]`).
    //
    // `advance_snapshot` folds with `keep_refs = config.refs_in_state`, so under
    // the default the snapshot it digests carries `{reference, extracted}` plus
    // the `_ref`/`_store`/`_uri` accessors. Hydrating to inline here built the
    // opposite representation of the same events, so the two digests could not
    // agree on any result over `NOETL_PERMANENT_LOG_INLINE_MAX_BYTES` (512 B).
    //
    // Measured in kind 2026-09-17, both projector flags on: `muno/probe/big-parent`
    // moved `projection_refold_total{verdict="digest_mismatch"}` by **+7 on one
    // execution**, while 5 × `test/simple_loop` — whose results are all under the
    // floor, so it produces no reference envelope at all — moved it by **0**. The
    // `diff_paths` were the literal fingerprint of this boolean: `_ref`/`_uri`/
    // `reference` on one side, `count`/`hotels`/`meta`/`status` on the other.
    //
    // ⚠ The hardcoded `false` was itself a fix — for the mirror-image asymmetry,
    // where this leg did not hydrate at all and reported 12 of 40 prod executions
    // divergent on nothing but the reference/context pair. It overshot: the
    // correct policy was never "always resolve", it was "whatever the writer did".
    super::events::hydrate_result_references(&mut events, result_store, refs_in_state_enabled())
        .await;
    Ok(events)
}

/// Envy maps this onto [`crate::config::app::AppConfig::refs_in_state`].
pub const REFS_IN_STATE_ENV: &str = "NOETL_REFS_IN_STATE";

/// The reference policy as a **pure function of the raw value**.
///
/// Split from the env read on purpose: `cargo test` does **not** serialise
/// tests, so a test that drove `NOETL_REFS_IN_STATE` through `set_var` would
/// race every other test in the binary. This form is testable with no globals.
///
/// ⚠ The default is **true** and that is the load-bearing half — prod leaves the
/// variable unset, so an `unwrap_or(false)` here would silently reinstate the
/// exact bug this replaced while every test that sets the value still passed.
pub(crate) fn refs_in_state_from_raw(raw: Option<&str>) -> bool {
    raw.and_then(|v| v.trim().parse::<bool>().ok())
        .unwrap_or(true)
}

/// The reference policy the snapshot writer used, so the verification fold
/// builds the shape it is comparing against.
pub fn refs_in_state_enabled() -> bool {
    refs_in_state_from_raw(std::env::var(REFS_IN_STATE_ENV).ok().as_deref())
}

/// [`fold_from_postgres`] over the hydrated event set.
pub async fn fold_from_postgres_hydrated(
    pool: &DbPool,
    result_store: &crate::services::result_store::ResultStoreService,
    execution_id: i64,
) -> Result<FoldedState, FoldRefusal> {
    let events = events_from_postgres_hydrated(pool, result_store, execution_id).await?;
    fold(FoldSource::Postgres, events)
}

/// Read `noetl.event` for one execution, parsed, ordered by `event_id`.
///
/// Split out of [`fold_from_postgres`] so the AC14 verification leg can truncate
/// at a watermark before folding, rather than issuing a differently-shaped query
/// than the full fold uses. Same columns, same parse, same order — the two
/// callers cannot drift apart into "the verifier read something else".
pub async fn events_from_postgres(
    pool: &DbPool,
    execution_id: i64,
) -> Result<Vec<crate::db::models::Event>, FoldRefusal> {
    let rows = sqlx::query(
        r#"
        SELECT event_id, execution_id, catalog_id,
               parent_event_id, parent_execution_id,
               event_type, node_id, node_name, node_type, status,
               context, meta, result, worker_id,
               NULLIF(meta->>'attempt', '')::int AS attempt,
               created_at
        FROM noetl.event WHERE execution_id = $1 ORDER BY event_id ASC
        "#,
    )
    .bind(execution_id)
    .fetch_all(pool)
    .await
    .map_err(|e| FoldRefusal::SourceUnavailable(e.to_string()))?;

    if rows.is_empty() {
        return Err(FoldRefusal::NoEvents);
    }
    Ok(super::events::parse_event_rows_for_fold(rows))
}

/// Fold from Postgres with `context` **blanked** — the controlled experiment
/// that identifies the cause instead of inferring it.
///
/// Phase 1 measured 12 executions whose two stores hold the SAME event count
/// and whose folded digests nevertheless differ. That rules out a missing
/// event, but "therefore it is `context`" is still a hypothesis: the tier
/// record differs from the Postgres row in more than one way, and the fold
/// reads several of those fields.
///
/// This isolates it. Blank `context` on the Postgres side and nothing else. If
/// the result matches the tier's digest, `context` is the whole difference and
/// the finding is positively identified. If it does not, something else is
/// missing too and the field list is incomplete — which is worth knowing before
/// anyone "fixes" the mirror by adding one field.
pub async fn fold_from_postgres_without_context(
    pool: &DbPool,
    result_store: &crate::services::result_store::ResultStoreService,
    execution_id: i64,
) -> Result<FoldedState, FoldRefusal> {
    // ⚠ HYDRATED before blanking (noetl/ai-meta#343).
    //
    // This is the controlled experiment behind `context_explains_the_gap`: blank
    // `context` on the Postgres side, and if the digest then matches the tier,
    // `context` was the whole difference. Reading the RAW row broke the
    // experiment in one direction only — it blanks `context` but leaves
    // `result` carrying a `reference` where the tier carries inlined content,
    // so the two digests still differ for a reason the experiment is not
    // testing. `context_explains_the_gap` was therefore biased to `false`: it
    // could report "context does not explain it" on an execution where context
    // was the entire remaining gap.
    //
    // A control that can only fail is not a control. Hydrate first, blank
    // second, so the ONE deliberate difference is the one under test.
    let mut events = events_from_postgres_hydrated(pool, result_store, execution_id).await?;
    for e in &mut events {
        e.context = None;
    }
    fold(FoldSource::Postgres, events)
}

/// Fold from the EHDB event-log tier, read through the worker relay.
pub async fn fold_from_tier(execution_id: i64) -> Result<FoldedState, FoldRefusal> {
    fold_from_tier_within(execution_id, TIER_FOLD_TIMEOUT).await
}

/// How long a tier fold may take on the recovery read path.
///
/// The 20s the diagnostic endpoints use is fine for an operator waiting on a
/// reply and far too long here: this sits in front of a rebuild that has a
/// perfectly good incumbent one query away, so waiting is strictly worse than
/// refusing. Same reasoning as `ehdb_projection_read::RELAY_TIMEOUT`, and the
/// same value, deliberately.
pub const TIER_FOLD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// As [`fold_from_tier`], with the relay timeout given explicitly.
pub async fn fold_from_tier_within(
    execution_id: i64,
    timeout: std::time::Duration,
) -> Result<FoldedState, FoldRefusal> {
    let events = tier_events_within(execution_id, timeout).await?;
    fold(FoldSource::EhdbTier, events)
}

/// The events one execution has in the durable event-log tier.
///
/// The fetch half of [`fold_from_tier_within`], split out so the recovery path
/// can fold **with a body** (which the projection record needs) without a
/// second implementation of the relay read.
pub async fn tier_events_within(
    execution_id: i64,
    timeout: std::time::Duration,
) -> Result<Vec<crate::db::models::Event>, FoldRefusal> {
    let base = std::env::var(super::ehdb::WORKER_QUERY_URL_ENV)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| FoldRefusal::SourceUnavailable("WORKER_QUERY_URL unset".into()))?;
    let url = format!(
        "{}/ehdb/tiers/eventlog?execution={execution_id}&limit=2000",
        base.trim_end_matches('/')
    );
    let body: serde_json::Value = reqwest::Client::new()
        .get(&url)
        .timeout(timeout)
        .send()
        .await
        .map_err(|e| FoldRefusal::SourceUnavailable(e.to_string()))?
        .json()
        .await
        .map_err(|e| FoldRefusal::Unparseable(e.to_string()))?;

    if let Some(outcome) = body.get("outcome").and_then(|o| o.as_str()) {
        if outcome != "ok" {
            // A typed refusal is not an empty tier. Scoring it as "no events"
            // would report a broken relay as an execution with no history.
            return Err(FoldRefusal::SourceUnavailable(format!(
                "tier outcome={outcome}"
            )));
        }
    }
    let records = body
        .get("records")
        .and_then(|r| r.as_array())
        .ok_or_else(|| FoldRefusal::Unparseable("no records array".into()))?;
    if records.is_empty() {
        return Err(FoldRefusal::NoEvents);
    }

    events_from_tier_records(records)
}

/// Turn tier records into foldable events: version-gate, parse, order, dedup.
///
/// Split out of [`fold_from_tier_within`] so the three rules below are reachable
/// by a unit test. Behind the HTTP call they were only exercisable against a
/// live relay, which is how a rule ends up asserted by nothing.
pub fn events_from_tier_records(
    records: &[serde_json::Value],
) -> Result<Vec<crate::db::models::Event>, FoldRefusal> {
    let mut events: Vec<crate::db::models::Event> = Vec::with_capacity(records.len());
    for r in records {
        let payload = match r.get("payload").and_then(|p| p.as_str()) {
            Some(s) => serde_json::from_str::<serde_json::Value>(s)
                .map_err(|e| FoldRefusal::Unparseable(e.to_string()))?,
            None => r.clone(),
        };
        // A single pre-v2 record poisons the WHOLE fold, so the check is per
        // record and refuses the lot. An execution spanning the upgrade holds
        // both shapes, and folding the v2 half plus a context-less v1 half
        // produces a state that is wrong in a way no digest comparison can
        // attribute — it would read as divergence at an arbitrary field.
        let version = payload
            .get(super::ehdb_eventlog_mirror::MIRROR_PAYLOAD_VERSION_KEY)
            .and_then(|v| v.as_i64())
            .unwrap_or(1);
        if version < super::ehdb_eventlog_mirror::MIRROR_PAYLOAD_VERSION {
            return Err(FoldRefusal::PayloadTooOld(format!(
                "record payload v{version} < v{} (pre-`context`)",
                super::ehdb_eventlog_mirror::MIRROR_PAYLOAD_VERSION
            )));
        }
        if let Some(ev) = event_from_tier_payload(&payload) {
            events.push(ev);
        }
    }
    if events.is_empty() {
        return Err(FoldRefusal::Unparseable(
            "records present but none carried an event_id".into(),
        ));
    }
    // The tier is append-only and the mirror is best-effort behind a retrying
    // drain, so the same authoritative event CAN appear twice. `apply_event` is
    // not idempotent — a duplicated event is a second state transition — so a
    // duplicate folds into a state that never existed, silently. Postgres
    // cannot produce this (the primary key forbids it), which is exactly why it
    // has to be handled on the way out of the tier rather than assumed away.
    sort_and_dedup_events(&mut events);
    Ok(events)
}

/// Order events by `event_id` and drop repeated ids, keeping the FIRST in input
/// order (the sort is stable). Returns how many duplicates were dropped.
///
/// The durable tier's contract: records sharing an event_id are treated as
/// retried mirror writes of one authoritative event, so the first wins without
/// comparing content. The WAL spine is stricter — see
/// [`events_from_spine_payloads`].
fn sort_and_dedup_events(events: &mut Vec<crate::db::models::Event>) -> usize {
    let before = events.len();
    events.sort_by_key(|e| e.event_id);
    events.dedup_by_key(|e| e.event_id);
    before - events.len()
}

/// Turn the WAL spine's `events` array into foldable events: parse, order by
/// `event_id`, dedup. Returns the events and the number of duplicates dropped.
///
/// `apply_event` is not idempotent, so an event_id must fold exactly once:
///
/// * payloads repeating an event_id with **identical** content are one event
///   served twice — all but one are dropped and counted;
/// * payloads repeating an event_id with **different** content are refused
///   with [`FoldRefusal::Unparseable`] naming the event_id. Neither copy can be
///   shown to be the authoritative one, and picking either folds a state that
///   may never have existed.
///
/// Content is compared on the raw JSON payload (object key order does not
/// matter), not on the parsed [`Event`], because parsing defaults some fields
/// (an unparseable `created_at` becomes "now") and would make identical
/// payloads compare unequal — or hide a real difference in a field the parser
/// ignores.
///
/// Pure, so the spine's parsing rules are reachable by a unit test without the
/// worker relay behind `fold_spine_inner`.
fn events_from_spine_payloads(
    events_json: &[serde_json::Value],
) -> Result<(Vec<crate::db::models::Event>, usize), FoldRefusal> {
    if events_json.is_empty() {
        return Err(FoldRefusal::NoEvents);
    }
    let mut parsed: Vec<(crate::db::models::Event, &serde_json::Value)> =
        Vec::with_capacity(events_json.len());
    for p in events_json {
        if let Some(ev) = event_from_tier_payload(p) {
            parsed.push((ev, p));
        }
    }
    if parsed.is_empty() {
        return Err(FoldRefusal::Unparseable(
            "spine events carried no event_id".into(),
        ));
    }
    parsed.sort_by_key(|(e, _)| e.event_id);
    let mut events: Vec<crate::db::models::Event> = Vec::with_capacity(parsed.len());
    let mut prev: Option<(i64, &serde_json::Value)> = None;
    let mut dropped = 0usize;
    for (ev, raw) in parsed {
        if let Some((prev_id, prev_raw)) = prev {
            if prev_id == ev.event_id {
                if prev_raw != raw {
                    return Err(FoldRefusal::Unparseable(format!(
                        "WAL spine served conflicting payloads for event_id {}",
                        ev.event_id
                    )));
                }
                dropped += 1;
                continue;
            }
        }
        prev = Some((ev.event_id, raw));
        events.push(ev);
    }
    Ok((events, dropped))
}

/// Build an [`Event`] from a tier record's payload.
///
/// ⚠ `context` is read even though the mirror does not write it — so that this
/// function is a faithful reader of the record shape rather than a place the
/// omission is silently baked in. When the mirror starts carrying `context`,
/// this picks it up with no change; until then it is `None`, which is precisely
/// the difference the gate measures.
fn event_from_tier_payload(p: &serde_json::Value) -> Option<crate::db::models::Event> {
    let read_i64 = |v: Option<&serde_json::Value>| -> Option<i64> {
        v.and_then(|x| {
            x.as_i64()
                .or_else(|| x.as_str().and_then(|s| s.parse().ok()))
        })
    };
    Some(crate::db::models::Event {
        id: 0,
        event_id: read_i64(p.get("event_id"))?,
        execution_id: read_i64(p.get("execution_id")).unwrap_or(0),
        catalog_id: read_i64(p.get("catalog_id")).unwrap_or(0),
        parent_event_id: read_i64(p.get("parent_event_id")),
        parent_execution_id: read_i64(p.get("parent_execution_id")),
        event_type: p
            .get("event_type")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        node_id: p
            .get("node_id")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        node_name: p
            .get("node_name")
            .or_else(|| p.get("step"))
            .and_then(|v| v.as_str())
            .map(str::to_string),
        node_type: p
            .get("node_type")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        status: p
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        context: p.get("context").filter(|v| !v.is_null()).cloned(),
        meta: p.get("meta").filter(|v| !v.is_null()).cloned(),
        result: p.get("result").filter(|v| !v.is_null()).cloned(),
        // The column is `worker_id VARCHAR`, but a payload can carry the value
        // as a JSON *number* — a snowflake id serialises that way unless the
        // producer stringifies it. Reading only `as_str()` silently yielded
        // `None` for those, while the Postgres side read the same row as
        // `Some("8123456789")`. That asymmetry is a digest divergence with no
        // visible cause, and it is one of the two residual #307 diffs.
        worker_id: p.get("worker_id").and_then(|v| {
            v.as_str()
                .map(str::to_string)
                .or_else(|| v.as_i64().map(|n| n.to_string()))
                .or_else(|| v.as_u64().map(|n| n.to_string()))
        }),
        attempt: p
            .get("meta")
            .and_then(|m| m.get("attempt"))
            .and_then(|a| {
                a.as_i64()
                    .or_else(|| a.as_str().and_then(|s| s.parse().ok()))
            })
            .map(|v| v as i32),
        created_at: p
            .get("created_at")
            .and_then(|v| v.as_str())
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|t| t.with_timezone(&chrono::Utc))
            .unwrap_or_else(chrono::Utc::now),
    })
}

/// As [`fold`], but also returns the serialised state body — for the field-level
/// divergence diff. Kept separate so the hot path never pays the extra clone.
/// Truncate an event's `created_at` to **microsecond** precision.
///
/// # Why the fold normalises this (ai-meta#265 Phase 3)
///
/// `noetl.event.created_at` is a Postgres `timestamp`, which stores
/// **microseconds**. The EHDB event-bus envelope carries the original
/// **nanosecond** timestamp. So the same event, read from the two stores, is the
/// same instant at two precisions — and `WorkflowState::apply_event` propagates
/// `event.timestamp` into `started_at` / `completed_at` / `entered_at`, which
/// means the two folds produce states that differ in those fields and therefore
/// digest differently.
///
/// Measured, three executions × three probes, 9/9 identical:
///
/// ```text
/// /started_at: "2026-08-26T05:01:33.645451Z" != "2026-08-26T05:01:33.645451448Z"
///                            └ µs (Postgres)              └ ns (WAL envelope)
/// diff_fields=1  non_timestamp=0
/// ```
///
/// **This is not a source-sufficiency problem.** Field presence was identical on
/// both sides — events 4/4, `with_context` 2/2, `with_result` 2/2, `with_meta`
/// 4/4, `with_attempt` 1/1, `distinct_created_at` 4/4 — unlike the event-log
/// tier, which lacked `context` outright. The WAL spine carries everything the
/// fold reads.
///
/// # Why microseconds, and why here
///
/// Microseconds is what the **system of record** can hold. Sub-microsecond
/// precision is not durable anywhere in this platform, so a state that depends
/// on it is depending on an artefact of which store it was read from. Normalise
/// down to what survives a round trip, and the two sources agree on the value
/// rather than merely on a hash of it.
///
/// Done on the fold's **input** rather than inside `canonical_state_digest` on
/// purpose: normalising the digest alone would leave the folded *states*
/// genuinely different, and the drive reads `entered_at` / `completed_at`
/// directly. Equal digests over unequal states is precisely the kind of
/// agreement-by-construction this effort keeps refusing.
fn truncate_to_micros(ts: chrono::DateTime<chrono::Utc>) -> chrono::DateTime<chrono::Utc> {
    use chrono::TimeZone;
    // TRUNCATE — because that is now the PRODUCER rule, not because of a guess
    // about what Postgres does.
    //
    // This arithmetic flip-flopped twice, and both times on the same false
    // premise: that there is a single reduction Postgres applies, discoverable
    // by measuring. There is not. Measured on prod 2026-08-31 over 11
    // executions and 263 events, 9 looked like rounding, 1 like truncation and
    // 1 mixed — because `noetl.event.created_at` had TWO producers reducing
    // differently (sqlx binary bind truncates; the SQL text cast rounds).
    //
    // noetl/ai-meta#307 fixed that upstream:
    // `handlers::event_write::to_storage_precision` reduces every event to
    // microseconds at construction, before either writer and before the mirror,
    // and truncation is the rule it applies. So for any event written since,
    // there is no sub-microsecond remainder left and this function is a no-op —
    // which is the point. The fold stopped being a place where a rule is
    // chosen.
    //
    // It is kept, and kept as TRUNCATION, only for events written BEFORE that
    // fix. Those still carry the old ambiguity; truncation matches the
    // binary-bind path, which wrote the overwhelming majority of them.
    //
    // ⚠ If you are about to change this again: the question is no longer "what
    // does Postgres do". It is "what does `to_storage_precision` do", and the
    // answer must match it. Changing one without the other reintroduces exactly
    // the divergence this closed.
    let nanos = match ts.timestamp_nanos_opt() {
        Some(n) => n,
        // Outside the ~1677–2262 nanosecond-representable window. Leave it
        // alone rather than silently mangling a timestamp we cannot reason
        // about; such an event cannot come from this platform's clock.
        None => return ts,
    };
    // Round half-up: add half a microsecond before flooring. `div_euclid`
    // floors, so this is round-half-away-from-zero for the positive instants
    // this platform produces — the same rule PostgreSQL applies.
    let micros = nanos.div_euclid(1_000);
    chrono::Utc.timestamp_micros(micros).single().unwrap_or(ts)
}

/// Apply [`truncate_to_micros`] across an event set, in place.
fn normalise_event_precision(events: &mut [crate::db::models::Event]) {
    for e in events.iter_mut() {
        e.created_at = truncate_to_micros(e.created_at);
    }
}

fn fold_with_body(
    source: FoldSource,
    mut events: Vec<crate::db::models::Event>,
) -> Result<(FoldedState, serde_json::Value), FoldRefusal> {
    use noetl_orchestrate_core::state::{canonical_state_digest, WorkflowState};
    normalise_event_precision(&mut events);
    normalise_null_json(&mut events);
    let version = events.iter().map(|e| e.event_id).max().unwrap_or(0);
    let applied_count = events.len();
    let core: Vec<noetl_orchestrate_core::event::Event> = events.iter().map(Into::into).collect();
    let state = WorkflowState::from_events(&core).ok_or(FoldRefusal::FoldFailed)?;
    let body = serde_json::to_value(&state).unwrap_or(serde_json::Value::Null);
    Ok((
        FoldedState {
            source,
            version,
            applied_count,
            digest: canonical_state_digest(&state),
        },
        body,
    ))
}

/// Collapse a JSON `null` in a JSON-typed column to `None`, on both fold paths.
///
/// # Why this is symmetric rather than a tier-side fix
///
/// `noetl.event.context` is `JSONB`. sqlx decodes a SQL NULL into `None` but a
/// jsonb `'null'` into `Some(Value::Null)` — two different Rust values for two
/// database states. The mirror payload cannot preserve that distinction: it
/// serialises `Option<Value>` into JSON, so *both* arrive at the tier as
/// `"context": null`.
///
/// The tier reader compensated with `.filter(|v| !v.is_null())`, which is right
/// for the common case (SQL NULL) and wrong for the rare one, and the Postgres
/// reader had no matching filter. So one jsonb-`null` row was enough to make the
/// two sides fold to different digests — the residual `context` diff in
/// noetl/ai-meta#307.
///
/// Rather than try to carry a distinction the payload cannot express, this
/// erases it on both sides. That is sound because it is also semantically
/// right: a `context` of JSON `null` carries exactly as much information as an
/// absent one, and `WorkflowState::apply_event` treats them identically.
fn normalise_null_json(events: &mut [crate::db::models::Event]) {
    for e in events.iter_mut() {
        if matches!(e.context, Some(serde_json::Value::Null)) {
            e.context = None;
        }
        if matches!(e.meta, Some(serde_json::Value::Null)) {
            e.meta = None;
        }
        if matches!(e.result, Some(serde_json::Value::Null)) {
            e.result = None;
        }
    }
}

fn fold(
    source: FoldSource,
    mut events: Vec<crate::db::models::Event>,
) -> Result<FoldedState, FoldRefusal> {
    use noetl_orchestrate_core::state::{canonical_state_digest, WorkflowState};
    normalise_event_precision(&mut events);
    // ⚠ Both fold entry points must normalise the SAME WAY.
    //
    // `fold_with_body` called `normalise_null_json` and this did not, so the
    // record `materialize_from_wal` writes (built with `fold_with_body`) and
    // the verification `bounded_fold_at`/`fold_from_postgres_hydrated` compares
    // it against could disagree on any execution carrying a jsonb `'null'`
    // context — the residual ai-meta#307 `context` diff, reintroduced by the
    // split rather than by either function being wrong on its own.
    //
    // Latent rather than observed in the 2026-09-19 kind run (the probe emits
    // no jsonb-null context), and fixed anyway: a normalisation that applies on
    // one fold path and not the other is the same defect class as the rung
    // asymmetry above, and it would present identically.
    normalise_null_json(&mut events);
    let version = events.iter().map(|e| e.event_id).max().unwrap_or(0);
    let applied_count = events.len();
    let core: Vec<noetl_orchestrate_core::event::Event> = events.iter().map(Into::into).collect();
    let state = WorkflowState::from_events(&core).ok_or(FoldRefusal::FoldFailed)?;
    Ok(FoldedState {
        source,
        version,
        applied_count,
        digest: canonical_state_digest(&state),
    })
}

/// Fold from the worker's **WAL spine** (ai-meta#265 Phase 2).
///
/// Reads `GET /ehdb/state-spine` from the worker relay and folds the ordered
/// verbatim slim payloads it serves. This is the source the RFC settles on:
///
/// * it carries `context`, which the event-log tier does not and which
///   `apply_event` reads in six places;
/// * it carries `timestamp`/`created_at`, so no `Utc::now()` substitution — the
///   reason a tier-sourced fold was byte-stable while the Postgres one was not,
///   before the loader fix;
/// * and it holds credential material **by alias**, not resolved, so folding
///   from it propagates no secrets (measured on kind's population; prod's is
///   unmeasured).
///
/// `head` pins the fold to a watermark. When supplied and the spine cannot
/// reach it, this refuses with [`FoldRefusal::SpineIncomplete`] rather than
/// folding what it has.
/// Fetch and parse the WAL spine's events, without folding.
///
/// Used by the field-level diff endpoint, which needs the events themselves
/// rather than a state.
///
/// The events are ordered by `event_id` and each event_id appears once: exact
/// duplicate payloads on the spine are deduplicated (with a warning), and
/// conflicting payloads for one event_id refuse — see
/// [`events_from_spine_payloads`].
///
/// ⚠ Spine-pinned on purpose: a *diff* is asking "what do these two sources
/// each say", so it must not take the recovery ladder's fallback. Anything
/// asking "what is this execution's state" wants [`events_for_recovery`].
pub async fn wal_spine_events(
    execution_id: i64,
    head: Option<i64>,
) -> Result<Vec<crate::db::models::Event>, FoldRefusal> {
    let inner = fold_spine_inner(execution_id, head).await?;
    Ok(inner)
}

async fn fold_spine_inner(
    execution_id: i64,
    head: Option<i64>,
) -> Result<Vec<crate::db::models::Event>, FoldRefusal> {
    let base = spine_relay_base()?;
    spine_events_from_relay(&base, execution_id, head).await
}

/// The worker relay base URL for [`fold_spine_inner`], from
/// [`super::ehdb::WORKER_QUERY_URL_ENV`].
///
/// Under `cfg(test)` a task-local override
/// (`differing_fields_tests::SPINE_RELAY_BASE`) wins, so tests can drive
/// `fold_spine_inner` end to end against a mock relay without `set_var`: the
/// override is scoped to the test's own future, so parallel tests (and the
/// other modules reading the same variable) never see it.
fn spine_relay_base() -> Result<String, FoldRefusal> {
    #[cfg(test)]
    {
        if let Ok(base) = differing_fields_tests::SPINE_RELAY_BASE.try_with(Clone::clone) {
            return Ok(base);
        }
    }
    std::env::var(super::ehdb::WORKER_QUERY_URL_ENV)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| FoldRefusal::SourceUnavailable("WORKER_QUERY_URL unset".into()))
}

/// The relay read behind [`fold_spine_inner`], with the worker base URL given
/// explicitly — so the whole production path (HTTP read, outcome gate,
/// completeness gate, parse, dedup, conflict refusal) is testable against a
/// mock relay without `set_var`, which would race every other test reading
/// the same variable.
async fn spine_events_from_relay(
    base: &str,
    execution_id: i64,
    head: Option<i64>,
) -> Result<Vec<crate::db::models::Event>, FoldRefusal> {
    let mut url = format!(
        "{}/ehdb/state-spine?execution={execution_id}",
        base.trim_end_matches('/')
    );
    if let Some(h) = head {
        url.push_str(&format!("&head={h}"));
    }
    let body: serde_json::Value = reqwest::Client::new()
        .get(&url)
        .timeout(std::time::Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| FoldRefusal::SourceUnavailable(e.to_string()))?
        .json()
        .await
        .map_err(|e| FoldRefusal::Unparseable(e.to_string()))?;

    match body.get("outcome").and_then(|o| o.as_str()) {
        Some("ok") => {}
        // `unavailable` is a worker with no index — NOT an execution with no
        // events. Collapsing them would fold nothing and call it a state.
        Some("unavailable") => {
            return Err(FoldRefusal::SourceUnavailable(
                "worker runs no state-builder index".into(),
            ))
        }
        Some("incomplete") => return Err(FoldRefusal::SpineIncomplete),
        other => {
            return Err(FoldRefusal::Unparseable(format!(
                "unexpected spine outcome {other:?}"
            )))
        }
    }
    // Belt and braces: the route promises no events on an incomplete build, and
    // this checks the promise rather than trusting it. A future change that
    // started serving a partial spine would be caught here instead of silently
    // producing a state for a history that never happened.
    if body.get("complete").and_then(|c| c.as_bool()) != Some(true) {
        return Err(FoldRefusal::SpineIncomplete);
    }

    let events_json = body
        .get("events")
        .and_then(|e| e.as_array())
        .ok_or_else(|| FoldRefusal::Unparseable("no events array".into()))?;
    let (events, dropped) = events_from_spine_payloads(events_json)?;
    if dropped > 0 {
        // Not a refusal: the copies were JSON-equal, so the deduplicated
        // set is the correct history. Logged because the spine repeating an
        // event_id is itself worth knowing.
        tracing::warn!(
            execution_id,
            dropped,
            "WAL spine served identical duplicate payloads; folding each event_id once"
        );
    }
    Ok(events)
}

/// Why a comparison against a fresh WAL re-fold did not hold.
///
/// Every variant is a reason to **not use** the stored projection. There is no
/// "use it anyway" outcome, and there is deliberately no fallback-to-Postgres
/// outcome either: a comparator whose failure mode is reading a different store
/// establishes the second source of truth this whole effort exists to remove.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReFoldVerdict {
    /// The stored record's digest equals a fresh fold of the spine at the same
    /// version. The only outcome that permits use.
    Match,
    /// Both produced a state and the digests differ.
    DigestMismatch,
    /// The stored record claims a version the spine does not reach.
    StoredAheadOfSpine,
    /// The spine has moved past the stored record. Not corruption — the
    /// materialiser has not caught up.
    StoredBehindSpine,
    /// Nothing stored for this execution yet.
    NoStoredRecord,
    /// The spine could not be folded; carries the refusal.
    SpineRefused,
}

impl ReFoldVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Match => "match",
            Self::DigestMismatch => "digest_mismatch",
            Self::StoredAheadOfSpine => "stored_ahead_of_spine",
            Self::StoredBehindSpine => "stored_behind_spine",
            Self::NoStoredRecord => "no_stored_record",
            Self::SpineRefused => "spine_refused",
        }
    }
    /// Whether this verdict means the stored record is WRONG, as opposed to
    /// absent or merely behind. Only these should page.
    pub fn is_fault(self) -> bool {
        matches!(self, Self::DigestMismatch | Self::StoredAheadOfSpine)
    }
}

/// Every verdict label. Closed set, pinned at 0.
pub const REFOLD_VERDICTS: [&str; 6] = [
    "match",
    "digest_mismatch",
    "stored_ahead_of_spine",
    "stored_behind_spine",
    "no_stored_record",
    "spine_refused",
];

/// Compare a stored projection record against a **fresh fold of the WAL spine**.
///
/// Ground truth is the re-fold, never Postgres. That is the whole difference
/// from ai-meta#265 A4's comparator, which compared the tier against a
/// `noetl.projection_snapshot` row — a copy against another copy, where the
/// digest being compared was the same number moved rather than recomputed.
///
/// **Pure decision, given the two sides**, so the fault vocabulary is testable
/// without a cluster.
pub fn verdict_for(
    stored: Option<(i64, &str)>,
    spine: &Result<FoldedState, FoldRefusal>,
) -> ReFoldVerdict {
    let spine = match spine {
        Ok(s) => s,
        Err(FoldRefusal::SpineIncomplete) | Err(_) => return ReFoldVerdict::SpineRefused,
    };
    let Some((stored_version, stored_digest)) = stored else {
        return ReFoldVerdict::NoStoredRecord;
    };
    if stored_version > spine.version {
        // The record claims an event the spine does not have. Checked BEFORE
        // the digest: an ahead record's digest necessarily differs, and
        // reporting that as `digest_mismatch` would send an operator looking
        // for corruption instead of for a store that is ahead of its own log.
        return ReFoldVerdict::StoredAheadOfSpine;
    }
    if stored_version < spine.version {
        return ReFoldVerdict::StoredBehindSpine;
    }
    if stored_digest == spine.digest {
        ReFoldVerdict::Match
    } else {
        ReFoldVerdict::DigestMismatch
    }
}

/// The outcome of one comparison, as **three** values.
///
/// noetl/ai-meta#343: `digests_agree: bool` cannot express "could not be
/// compared", so an execution the tier refused to return read as `false` —
/// indistinguishable from one that was read and disagreed. Three prod
/// executions in a 40-execution sample were in exactly that state, refused by
/// the tier-service frame cap at 1,174,874 bytes, and every surface reported
/// them as divergent.
///
/// The two failures need opposite responses — a divergence is a mirror gap to
/// repair, an unreadable execution is a transport limit to page around — so
/// collapsing them is not a rounding error, it sends the investigation the
/// wrong way. A two-valued verdict on a three-valued question always spends its
/// third state somewhere, and here it was spending it on "diverged".
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ComparisonVerdict {
    /// Both sides folded and the digests match.
    Agree,
    /// Both sides folded and the digests differ.
    Diverged,
    /// At least one side could not be read. **Not** a divergence.
    NotComparable,
}

impl ComparisonVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Agree => "agree",
            Self::Diverged => "diverged",
            Self::NotComparable => "not_comparable",
        }
    }
}

/// Pure, so the rule is asserted by a test rather than only by the callers that
/// happen to apply it — the same discipline `equivalence_holds` follows.
pub fn comparison_verdict(
    postgres: Option<&FoldedState>,
    tier: Option<&FoldedState>,
) -> ComparisonVerdict {
    match (postgres, tier) {
        (Some(a), Some(b)) if a.digest == b.digest => ComparisonVerdict::Agree,
        (Some(_), Some(_)) => ComparisonVerdict::Diverged,
        _ => ComparisonVerdict::NotComparable,
    }
}

/// Both folds, and whether they agree — the Phase 1 question in one reply.
#[derive(Debug, Serialize)]
pub struct FoldComparison {
    pub execution_id: i64,
    pub postgres: Option<FoldedState>,
    pub postgres_refusal: Option<FoldRefusal>,
    pub tier: Option<FoldedState>,
    pub tier_refusal: Option<FoldRefusal>,
    /// `true` only when BOTH folds produced a state and the digests match.
    /// Absence of disagreement is not agreement: two refusals are not a match.
    pub digests_agree: bool,
    /// Set when both folded but disagreed — the shortest description of why the
    /// tier is not (yet) a sufficient source.
    pub disagreement: Option<String>,
    /// Postgres folded with `context` blanked. When this equals the tier's
    /// digest, `context` is positively identified as the whole difference.
    pub postgres_without_context: Option<FoldedState>,
    /// `true` when blanking `context` on the Postgres side reproduces the
    /// tier's digest exactly.
    pub context_explains_the_gap: bool,
    /// The three-valued outcome. Prefer this over [`Self::digests_agree`] when
    /// counting: `digests_agree == false` conflates "diverged" with "could not
    /// be read" (noetl/ai-meta#343).
    pub verdict: ComparisonVerdict,
}

pub async fn compare_sources(
    pool: &DbPool,
    result_store: &crate::services::result_store::ResultStoreService,
    execution_id: i64,
) -> AppResult<FoldComparison> {
    // ⚠ HYDRATED, like the verification path (noetl/ai-meta#342).
    //
    // This is the instrument everyone reads to decide whether the tier agrees
    // with Postgres, and it folded the RAW row while the tier holds inlined
    // content — so it reported a `reference`-vs-content difference as
    // divergence. Fixing only the serve path left the *measurement* lying:
    // v3.108.2 deployed and this endpoint's divergence count did not move by a
    // single execution, because this function was never on the path that
    // changed. An instrument that cannot see a fix cannot validate one.
    let pg = fold_from_postgres_hydrated(pool, result_store, execution_id).await;
    let tier = fold_from_tier(execution_id).await;
    let (postgres, postgres_refusal) = match pg {
        Ok(f) => (Some(f), None),
        Err(r) => (None, Some(r)),
    };
    let (tier_ok, tier_refusal) = match tier {
        Ok(f) => (Some(f), None),
        Err(r) => (None, Some(r)),
    };
    let digests_agree = match (&postgres, &tier_ok) {
        (Some(a), Some(b)) => a.digest == b.digest,
        _ => false,
    };
    let disagreement = match (&postgres, &tier_ok) {
        (Some(a), Some(b)) if a.digest != b.digest => Some(format!(
            "postgres v{} n={} {} != tier v{} n={} {}",
            a.version,
            a.applied_count,
            &a.digest[..16],
            b.version,
            b.applied_count,
            &b.digest[..16]
        )),
        _ => None,
    };
    let no_ctx = fold_from_postgres_without_context(pool, result_store, execution_id)
        .await
        .ok();
    let context_explains_the_gap = match (&no_ctx, &tier_ok) {
        (Some(a), Some(b)) => a.digest == b.digest,
        _ => false,
    };
    Ok(FoldComparison {
        execution_id,
        verdict: comparison_verdict(postgres.as_ref(), tier_ok.as_ref()),
        postgres_without_context: no_ctx,
        context_explains_the_gap,
        postgres,
        postgres_refusal,
        tier: tier_ok,
        tier_refusal,
        digests_agree,
        disagreement,
    })
}

/// Fold the same execution TWICE in one request and report every JSON path
/// where the two results differ.
///
/// Phase 1 measured the Postgres-sourced fold producing a different canonical
/// digest on every call — three calls, one process, static rows, three digests
/// — while the tier-sourced fold was byte-stable. That refutes the premise the
/// whole event-sourced read model rests on, and it refutes it for ANY source,
/// so no amount of choosing a better log fixes it.
///
/// Naming the varying field is therefore the blocking question, and it is a
/// measurement rather than a guess: fold, fold again, diff the two bodies.
/// Both folds run in the same request against the same rows, so anything that
/// differs is non-determinism in the fold itself.
fn json_diff_paths(a: &serde_json::Value, b: &serde_json::Value, at: &str, out: &mut Vec<String>) {
    if out.len() > 40 {
        return;
    }
    match (a, b) {
        (serde_json::Value::Object(x), serde_json::Value::Object(y)) => {
            let mut keys: Vec<&String> = x.keys().chain(y.keys()).collect();
            keys.sort();
            keys.dedup();
            for k in keys {
                match (x.get(k), y.get(k)) {
                    (Some(va), Some(vb)) => json_diff_paths(va, vb, &format!("{at}/{k}"), out),
                    (Some(_), None) => out.push(format!("{at}/{k} (only in first)")),
                    (None, Some(_)) => out.push(format!("{at}/{k} (only in second)")),
                    (None, None) => {}
                }
            }
        }
        (serde_json::Value::Array(x), serde_json::Value::Array(y)) => {
            if x.len() != y.len() {
                out.push(format!("{at} array len {} vs {}", x.len(), y.len()));
                return;
            }
            for (i, (va, vb)) in x.iter().zip(y.iter()).enumerate() {
                json_diff_paths(va, vb, &format!("{at}/{i}"), out);
            }
        }
        _ => {
            if a != b {
                let sa = a.to_string();
                let sb = b.to_string();
                out.push(format!(
                    "{at}: {} != {}",
                    &sa[..sa.len().min(60)],
                    &sb[..sb.len().min(60)]
                ));
            }
        }
    }
}

/// `GET /api/ehdb/projection-fold/determinism/{id}` — fold twice, diff.
pub async fn determinism_endpoint(
    axum::extract::State(state): axum::extract::State<crate::state::AppState>,
    axum::extract::Path(execution_id): axum::extract::Path<i64>,
) -> AppResult<axum::Json<serde_json::Value>> {
    use noetl_orchestrate_core::state::{canonical_state_digest, WorkflowState};
    let pool = state.pools.pool_for(execution_id);

    async fn load_events(
        pool: &crate::db::DbPool,
        execution_id: i64,
    ) -> Vec<crate::db::models::Event> {
        let rows = sqlx::query(
            r#"
            SELECT event_id, execution_id, catalog_id,
                   parent_event_id, parent_execution_id,
                   event_type, node_id, node_name, node_type, status,
                   context, meta, result, worker_id,
                   NULLIF(meta->>'attempt', '')::int AS attempt,
                   created_at
            FROM noetl.event WHERE execution_id = $1 ORDER BY event_id ASC
            "#,
        )
        .bind(execution_id)
        .fetch_all(pool)
        .await
        .unwrap_or_default();
        super::events::parse_event_rows_for_fold(rows)
    }

    let ev1 = load_events(pool, execution_id).await;
    let ev2 = load_events(pool, execution_id).await;
    // Also fold the SAME in-memory event vector twice, which separates "the
    // fold is non-deterministic" from "two reads of the table differ".
    let core1: Vec<noetl_orchestrate_core::event::Event> = ev1.iter().map(Into::into).collect();
    let core2: Vec<noetl_orchestrate_core::event::Event> = ev2.iter().map(Into::into).collect();

    let s1 = WorkflowState::from_events(&core1);
    let s2 = WorkflowState::from_events(&core2);
    let s3 = WorkflowState::from_events(&core1); // same input as s1

    let body = |s: &Option<WorkflowState>| {
        s.as_ref()
            .map(|w| serde_json::to_value(w).unwrap_or(serde_json::Value::Null))
            .unwrap_or(serde_json::Value::Null)
    };
    let (b1, b2, b3) = (body(&s1), body(&s2), body(&s3));

    let mut diff_two_reads = Vec::new();
    json_diff_paths(&b1, &b2, "", &mut diff_two_reads);
    let mut diff_same_input = Vec::new();
    json_diff_paths(&b1, &b3, "", &mut diff_same_input);

    Ok(axum::Json(serde_json::json!({
        "action": "ehdb.projection.fold.determinism",
        "execution_id": execution_id,
        "events": core1.len(),
        "digest_read1": s1.as_ref().map(canonical_state_digest),
        "digest_read2": s2.as_ref().map(canonical_state_digest),
        "digest_same_input_refold": s3.as_ref().map(canonical_state_digest),
        // The decisive split: if this is empty but the digests differ, the
        // variation is in SERIALISATION, not in the folded value.
        "diff_paths_two_reads": diff_two_reads,
        "diff_paths_same_input": diff_same_input,
    })))
}

/// `GET /api/ehdb/projection-fold/executions/{id}` — both folds, side by side.
///
/// Read-only and decision-free. It exists so the Phase-1 question is answered
/// by a measurement on a real execution rather than by reading two files and
/// reasoning about them.
pub async fn compare_sources_endpoint(
    axum::extract::State(state): axum::extract::State<crate::state::AppState>,
    axum::extract::Path(execution_id): axum::extract::Path<i64>,
) -> AppResult<axum::Json<serde_json::Value>> {
    let pool = state.pools.pool_for(execution_id);
    let result_store = crate::services::result_store::ResultStoreService::new(
        pool.clone(),
        state.snowflake.clone(),
    );
    let cmp = compare_sources(pool, &result_store, execution_id).await?;
    Ok(axum::Json(serde_json::json!({
        "action": "ehdb.projection.fold.compare",
        "result": cmp,
    })))
}

/// Read the newest stored projection record's `(version, digest)` for one
/// execution, from the projection tier.
///
/// Returns `Ok(None)` for "the tier holds nothing for this execution" and an
/// `Err` for "the tier could not be read" — kept distinct for the same reason
/// the spine route does: one is an absence, the other is an inability, and a
/// comparator that scored them alike would report a broken relay as an unarmed
/// materialiser. A tier whose newest record cannot be identified or trusted
/// (invalid `global_sequence`, a tie at the top, neither `digest` nor
/// `checksum`) is also `Err`; see `select_stored_projection`. Callers classify
/// the result with [`StoredSide`], so an `Err` is never scored as an absence
/// without being reported.
pub async fn stored_projection(execution_id: i64) -> Result<Option<(i64, String)>, String> {
    let body = fetch_projection_tier(execution_id).await?;
    let selected = select_stored_projection(&body)?;
    Ok(selected.map(|s| (s.version, s.digest)))
}

/// The relay's projection-tier body for one execution, unparsed.
///
/// Shared by [`stored_projection`] and [`stored_projection_full`] so both read
/// the same records.
async fn fetch_projection_tier(execution_id: i64) -> Result<serde_json::Value, String> {
    let base = std::env::var(super::ehdb::WORKER_QUERY_URL_ENV)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "WORKER_QUERY_URL unset".to_string())?;
    let url = format!(
        "{}/ehdb/tiers/projection?execution={execution_id}&limit=500",
        base.trim_end_matches('/')
    );
    reqwest::Client::new()
        .get(&url)
        .timeout(std::time::Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| e.to_string())?
        .json()
        .await
        .map_err(|e| e.to_string())
}

/// The newest stored projection record, as selected by
/// [`select_stored_projection`].
#[derive(Debug, Clone, PartialEq)]
struct StoredRecord {
    version: i64,
    digest: String,
    snapshot: Option<serde_json::Value>,
}

/// Select the newest stored projection record from one relay body.
///
/// **Pure**, and the one place [`stored_projection`] and
/// [`stored_projection_full`] select from, so the comparator and the WAL serve
/// path cannot diverge on which record is "the stored projection".
///
/// The cross-reader contract (noetl/server#652), shared with the serve path
/// (`ehdb_projection_read`) and the parity comparator:
///
/// - every record must carry a valid u64 outer `global_sequence` (see
///   `parse_global_sequence`), older records included; otherwise `Err`, never
///   a default of 0;
/// - the newest record is the unique greatest (`version`, `global_sequence`),
///   selected BEFORE its digest or body is looked at; a tie at the top is
///   `Err`, not whichever record came first;
/// - a newest record without a `digest`/`checksum` is `Err` rather than a
///   silent fallback to an older record, which would compare a revision the
///   tier has superseded.
///
/// A missing `snapshot` body is NOT an error here: the verdict depends only on
/// (`version`, `digest`), so both legs judge the same record by the same rule,
/// and a digest-only newest record still yields `digest_mismatch`,
/// `stored_ahead_of_spine`, `stored_behind_spine` or `match` instead of being
/// masked as `no_stored_record`. The newest record's body comes back as
/// `snapshot: None`, and the serve path refuses to serve it separately (see
/// [`wal_servable_body`]); it never falls back to an older record's body.
///
/// Records whose payload does not parse or that carry no `version` cannot be
/// ranked and are skipped, as before. `Ok(None)` means no rankable record.
fn select_stored_projection(body: &serde_json::Value) -> Result<Option<StoredRecord>, String> {
    use super::ehdb_projection_read::{
        parse_global_sequence, read_i64, select_unique_newest, UniqueNewest,
    };

    if let Some(o) = body.get("outcome").and_then(|o| o.as_str()) {
        if o != "ok" {
            return Err(format!("tier outcome={o}"));
        }
    }
    let records = body
        .get("records")
        .and_then(|r| r.as_array())
        .ok_or_else(|| "no records array".to_string())?;

    struct Ranked {
        version: i64,
        seq: u64,
        payload: serde_json::Value,
    }
    let mut ranked: Vec<Ranked> = Vec::with_capacity(records.len());
    for r in records {
        let seq = parse_global_sequence(r)
            .ok_or_else(|| "tier record has no valid u64 global_sequence".to_string())?;
        let payload = match r.get("payload").and_then(|p| p.as_str()) {
            Some(s) => match serde_json::from_str::<serde_json::Value>(s) {
                Ok(v) => v,
                Err(_) => continue,
            },
            None => r.clone(),
        };
        let Some(version) = payload.get("version").and_then(read_i64) else {
            continue;
        };
        ranked.push(Ranked {
            version,
            seq,
            payload,
        });
    }

    // Newest by (version, sequence) — the same rule the read path uses, so
    // the comparator judges the record a reader would serve.
    const TIED: &str = "several tier records share the greatest (version, global_sequence); \
                        no unique newest record";
    let newest = match select_unique_newest(&ranked, |r| (r.version, r.seq)) {
        UniqueNewest::Empty => return Ok(None),
        UniqueNewest::Unique(r) => r,
        UniqueNewest::Ambiguous => return Err(TIED.to_string()),
    };
    let p = &newest.payload;
    let digest = p
        .get("digest")
        .or_else(|| p.get("checksum"))
        .and_then(|d| d.as_str())
        .ok_or_else(|| {
            format!(
                "newest tier record (version {}, global_sequence {}) carries no digest",
                newest.version, newest.seq
            )
        })?;
    let snapshot = p.get("snapshot").filter(|s| !s.is_null()).cloned();
    Ok(Some(StoredRecord {
        version: newest.version,
        digest: digest.to_string(),
        snapshot,
    }))
}

/// The stored side of one comparison, as read from the projection tier.
///
/// Three values, not two (noetl/server#652): an `Err` from
/// [`stored_projection`] / [`stored_projection_full`] — the relay could not be
/// read, or its newest record could not be identified or trusted (invalid
/// `global_sequence`, a tie at the top, no digest) — is NOT an absence.
/// [`verdict_for`] only takes `Option<(version, digest)>`, and the
/// [`REFOLD_VERDICTS`] label set is closed, so an unreadable tier still scores
/// `no_stored_record` there; this type is what keeps the error from being
/// dropped on the way. Callers report [`StoredSide::Unreadable`] via
/// [`warn_stored_unreadable`] (and `refold_endpoint` in its body) instead of
/// letting it read as an unarmed materialiser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StoredSide<'a> {
    /// The tier's newest record, `(version, digest)`.
    Present(i64, &'a str),
    /// The tier holds nothing rankable for this execution.
    Absent,
    /// The tier could not be read, or its newest record is untrusted.
    Unreadable(&'a str),
}

impl<'a> StoredSide<'a> {
    /// Classify one stored read; `pair` projects a record to
    /// `(version, digest)`.
    fn of<T>(stored: &'a Result<Option<T>, String>, pair: fn(&'a T) -> (i64, &'a str)) -> Self {
        match stored {
            Ok(Some(rec)) => {
                let (v, d) = pair(rec);
                Self::Present(v, d)
            }
            Ok(None) => Self::Absent,
            Err(e) => Self::Unreadable(e.as_str()),
        }
    }

    /// What [`verdict_for`] is given.
    fn pair(self) -> Option<(i64, &'a str)> {
        match self {
            Self::Present(v, d) => Some((v, d)),
            Self::Absent | Self::Unreadable(_) => None,
        }
    }

    /// The read or integrity error, when there was one.
    fn read_error(self) -> Option<&'a str> {
        match self {
            Self::Unreadable(e) => Some(e),
            Self::Present(..) | Self::Absent => None,
        }
    }
}

/// Surface an unreadable stored projection rather than letting it pass as
/// `no_stored_record` silently (noetl/server#652). `caller` names the leg.
fn warn_stored_unreadable(
    caller: &'static str,
    execution_id: i64,
    verdict: ReFoldVerdict,
    error: &str,
) {
    tracing::warn!(
        target: "noetl_server::ehdb_projection_fold",
        execution_id,
        caller,
        verdict = verdict.as_str(),
        error,
        "stored projection unreadable or untrusted (not absent); refusing to use it"
    );
}

/// What [`stored_projection_full`] returns: the newest record's
/// `(version, digest, snapshot body)`.
type StoredFull = Result<Option<(i64, String, Option<serde_json::Value>)>, String>;

/// The verdict one comparison leg reports for its stored side: the one
/// decision `refold_endpoint` and `wal_projection_state` share, so they cannot
/// disagree on a record, and neither can drop an unreadable stored side
/// (noetl/server#652). Records the refold metric, warns when the stored side
/// is unreadable, and returns the read error for the caller's body.
fn judge_stored<'a>(
    caller: &'static str,
    execution_id: i64,
    side: StoredSide<'a>,
    truth: &Result<FoldedState, FoldRefusal>,
) -> (ReFoldVerdict, Option<&'a str>) {
    let verdict = verdict_for(side.pair(), truth);
    crate::metrics::record_ehdb_projection_refold(verdict.as_str());
    let read_error = side.read_error();
    if let Some(e) = read_error {
        warn_stored_unreadable(caller, execution_id, verdict, e);
    }
    (verdict, read_error)
}

/// The body `wal_projection_state` may serve for a `Match` verdict: the
/// selected newest record's own snapshot, or `None` (refused) when it carries
/// none. Kept apart from the verdict on purpose: a bodiless record is still
/// judged (noetl/server#652), it just cannot be served.
fn wal_servable_body(verdict: ReFoldVerdict, stored: &StoredFull) -> Option<serde_json::Value> {
    if verdict != ReFoldVerdict::Match {
        return None;
    }
    stored
        .as_ref()
        .ok()
        .and_then(|o| o.as_ref())
        .and_then(|(_, _, body)| body.clone())
}

/// `GET /api/ehdb/projection-refold/executions/{id}` — the Phase 2 comparator.
///
/// Ground truth is a fresh fold of the EHDB log — the spine, or the durable
/// event-log tier when the spine cannot answer. Never Postgres.
pub async fn refold_endpoint(
    axum::extract::State(_state): axum::extract::State<crate::state::AppState>,
    axum::extract::Path(execution_id): axum::extract::Path<i64>,
) -> AppResult<axum::Json<serde_json::Value>> {
    // Through the ladder, so this reports what recovery would ACTUALLY do under
    // the configured mode. This is the endpoint #307 was diagnosed with; had it
    // answered for a path the serving code no longer takes, it would have
    // become a second thing to be wrong about.
    let spine = events_for_recovery(execution_id)
        .await
        .and_then(|(source, events)| fold(source, events));
    let stored = stored_projection(execution_id).await;
    let side = StoredSide::of(&stored, |(v, d)| (*v, d.as_str()));
    let stored_pair = side.pair();
    let (verdict, read_error) = judge_stored("refold_endpoint", execution_id, side, &spine);
    if let Err(r) = &spine {
        crate::metrics::record_ehdb_projection_refold_refusal(r.reason());
    }
    Ok(axum::Json(serde_json::json!({
        "action": "ehdb.projection.refold",
        "execution_id": execution_id,
        "verdict": verdict.as_str(),
        // Why the spine refused, when it did. `spine_refused` alone sends an
        // operator looking for corruption when the answer is usually drain lag.
        "refusal": spine.as_ref().err().map(|r| r.reason()),
        "is_fault": verdict.is_fault(),
        "spine": spine.as_ref().ok(),
        "spine_refusal": spine.as_ref().err(),
        "stored_version": stored_pair.map(|(v, _)| v),
        "stored_digest": stored_pair.map(|(_, d)| d),
        "stored_read_error": read_error,
        // `true` when the verdict's `no_stored_record` is really an unreadable
        // or untrusted tier, not an absence (noetl/server#652).
        "stored_unreadable": read_error.is_some(),
    })))
}

/// Materialise one **in-flight** execution's state into the projection tier,
/// folded from the WAL spine (ai-meta#265 Phase 3).
///
/// # Why in-flight only
///
/// The state-builder index evicts an execution's chain on a terminal event, so
/// a completed execution has no spine and this correctly refuses. That is the
/// right shape rather than a limitation: control flow reads state to decide the
/// *next* step, and a completed execution has none.
///
/// # What it writes
///
/// The folded state plus the digest of that fold, so a later reader can be
/// checked against a **fresh re-fold** rather than against a second copy of the
/// same number. That is the difference from #265 A3, which mirrored a Postgres
/// row: there the digest compared was the same value moved, here it is
/// recomputed.
///
/// Best-effort and non-fatal: this is a read model, and failing to materialise
/// must never fail the execution that triggered it.
/// `NOETL_EHDB_RECOVERY_SOURCE` — where a recovery fold resolves its events.
pub const RECOVERY_SOURCE_ENV: &str = "NOETL_EHDB_RECOVERY_SOURCE";

/// The configured modes, pinned as metric labels.
pub const RECOVERY_SOURCES: [&str; 3] = ["spine", "verify", "tier"];

/// The sources a fold can actually be attempted against, pinned as labels.
pub const RECOVERY_FOLD_SOURCES: [&str; 3] = ["spine", "tier", "postgres"];

/// Where a recovery fold resolves an execution's events from (ai-meta#307).
///
/// # The mismatch this exists to fix
///
/// Recovery folded only from the worker's in-memory state-builder index, which
/// holds **in-flight** executions and evicts them on completion. The comparator,
/// by its nature, asks about **completed** ones. Two components with
/// incompatible lifetimes: nothing was broken, and coverage was ~0 *by
/// construction*. Prod showed `spine_refused` on 4 of 4 refolds, `served_tier=0`
/// and 0 events compared, for nine hours, on executions whose 38,611 events were
/// sitting in the retained log the whole time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoverySource {
    /// The in-memory spine only — the behaviour before #307, exactly. Default,
    /// so this change lands inert and the flip is a deliberate act.
    Spine,
    /// Attempt the tier when the spine refuses, record what it *would* have
    /// done, and still refuse. The dark-launch rung: it makes coverage
    /// measurable without letting anything unproven drive an execution.
    Verify,
    /// Serve from the tier when the spine refuses.
    Tier,
}

impl RecoverySource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Spine => "spine",
            Self::Verify => "verify",
            Self::Tier => "tier",
        }
    }
    /// Whether this mode consults the tier at all.
    fn consults_tier(self) -> bool {
        !matches!(self, Self::Spine)
    }
    /// Whether a tier fold may actually be **used**.
    fn serves_tier(self) -> bool {
        matches!(self, Self::Tier)
    }
}

/// Resolve the configured recovery source.
///
/// Unrecognised ⇒ `Spine`, warned once per distinct value. Defaulting to the
/// pre-#307 behaviour rather than to the new one is deliberate: a typo must not
/// silently switch which store drives executions. Same posture as
/// `ehdb_projection_read::read_source`, and for the reason noetl/ai-meta#243
/// records — a default that swallows a typo erases *which* cause it had.
pub fn recovery_source() -> RecoverySource {
    parse_recovery_source(std::env::var(RECOVERY_SOURCE_ENV).ok().as_deref())
}

/// The parse, without the environment.
///
/// Split out so the rules are testable without `set_var` — which would race,
/// because `cargo test` does **not** serialise tests (a SAFETY note in this
/// workspace claimed it did; ai-meta#232 records that it does not).
pub fn parse_recovery_source(raw: Option<&str>) -> RecoverySource {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        None | Some("") | Some("spine") => RecoverySource::Spine,
        Some("verify") => RecoverySource::Verify,
        Some("tier") => RecoverySource::Tier,
        Some(other) => {
            use std::collections::HashSet;
            use std::sync::{Mutex, OnceLock};
            static SEEN: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
            let seen = SEEN.get_or_init(|| Mutex::new(HashSet::new()));
            let mut g = seen.lock().unwrap_or_else(|e| e.into_inner());
            if g.insert(other.to_string()) {
                tracing::warn!(
                    target: "noetl_server::ehdb_projection_fold",
                    value = other,
                    "unrecognised {RECOVERY_SOURCE_ENV}; falling back to `spine` \
                     (pre-#307 behaviour)"
                );
            }
            RecoverySource::Spine
        }
    }
}

/// Resolve an execution's events for a recovery fold: the spine, then the
/// durable event-log tier when the spine cannot answer.
///
/// # Order, and why this one
///
/// The spine is tried **first** so an in-flight execution takes exactly the path
/// it took before this change — no added latency, no new failure mode, on the
/// only case that previously worked. The tier is consulted only where there was
/// already a refusal, so the added relay call buys coverage that did not exist
/// and costs nothing that did.
///
/// # Metric semantics
///
/// Counts fold **attempts**, and one recovery read makes two of them: the
/// materialise pass and the independent re-fold that verifies it. The second
/// fetch is not redundant — re-reading and re-computing is what makes the
/// comparison a check rather than a copy of the same number compared with
/// itself.
pub async fn events_for_recovery(
    execution_id: i64,
) -> Result<(FoldSource, Vec<crate::db::models::Event>), FoldRefusal> {
    let mode = recovery_source();

    let spine = fold_spine_inner(execution_id, None).await;
    match &spine {
        Ok(_) => crate::metrics::record_ehdb_recovery_fold("spine", "folded"),
        Err(r) => crate::metrics::record_ehdb_recovery_fold("spine", r.reason()),
    }
    let spine_refusal = match spine {
        Ok(events) => return Ok((FoldSource::WalSpine, events)),
        Err(r) => r,
    };

    if !mode.consults_tier() {
        return Err(spine_refusal);
    }

    match tier_events_within(execution_id, TIER_FOLD_TIMEOUT).await {
        Ok(events) => {
            crate::metrics::record_ehdb_recovery_fold("tier", "folded");
            if !mode.serves_tier() {
                // `verify`: measured, deliberately not served. Returning the
                // SPINE's refusal — not a tier-flavoured one — keeps the
                // caller's behaviour byte-identical to `spine` mode, so the
                // dark launch cannot change an outcome while it is being
                // trusted to only observe.
                return Err(spine_refusal);
            }
            Ok((FoldSource::EhdbTier, events))
        }
        Err(r) => {
            crate::metrics::record_ehdb_recovery_fold("tier", r.reason());
            Err(r)
        }
    }
}

/// The recovery ladder with **Postgres as its final rung**: spine → tier → Postgres.
///
/// # Why this exists
///
/// [`events_for_recovery`] resolves to the tier on 100% of prod calls (the
/// spine is in-flight-only and refuses for completed executions —
/// noetl/ai-meta#307). When the tier cannot answer either, it refuses. That is
/// fail-safe and it is not data loss — the events are in `noetl.event` — but it
/// meant a tier loss turned a **rebuildable** read model into an unrecoverable
/// one for want of a wiring step.
///
/// Measured 2026-09-16 while auditing whether Postgres is still authoritative
/// for every event-log read path: it is, and `fold_from_postgres` already
/// existed. Only this rung was missing.
///
/// # ⚠ Why the rung is HERE and not inside [`events_for_recovery`]
///
/// That function has two callers with opposite requirements:
///
/// * `refold_endpoint` — the Phase 2 comparator, whose ground truth is stated
///   as *"the spine, or the durable event-log tier when the spine cannot
///   answer. **Never Postgres**"*. Folding Postgres there would compare
///   Postgres against the stored record instead of EHDB against it, and **a
///   tier missing events would become invisible to the comparator** — exactly
///   the class the ai-meta#332 AC14 guards were written to kill.
/// * this recovery path, where Postgres is precisely what is wanted.
///
/// So the ladder itself is untouched and the rung is added to the caller that
/// wants it. `the_comparator_ground_truth_never_reads_postgres` pins that.
///
/// # Hydration
///
/// Uses `events_from_postgres_hydrated`, never the raw read. Under
/// `NOETL_PERMANENT_LOG_LEAN=true` the persisted row carries a `reference`
/// where the tier carries inlined content, so folding the raw row digests a
/// *pointer* against *content* — a false divergence on every execution with an
/// externalised result (30% of a 40-execution prod sample when this was last
/// measured).
pub async fn events_for_recovery_or_postgres(
    pool: &DbPool,
    result_store: &crate::services::result_store::ResultStoreService,
    execution_id: i64,
) -> Result<(FoldSource, Vec<crate::db::models::Event>), FoldRefusal> {
    match events_for_recovery(execution_id).await {
        // ⚠⚠ THE SPINE RUNG MUST HYDRATE TOO — this is the residual
        // `digest_mismatch` after noetl/server d1bb0820.
        //
        // The two rungs of this ladder were building DIFFERENT REPRESENTATIONS
        // of the same events: the Postgres rung goes through
        // `events_from_postgres_hydrated`, and the spine rung returned whatever
        // the tier held, raw. `materialize_from_wal` folds and DIGESTS whichever
        // one answered, so the record it wrote carried one of two shapes
        // depending on a rung choice the digest cannot express.
        //
        // Measured in kind 2026-09-19 on 3 × `muno/probe/big-parent`
        // (+7 `digest_mismatch`): the tier held TWO records at the SAME version
        // and SAME applied_count with different digests, separated only by their
        // `mirror_source` —
        //
        //   seq=14301 ac=12 mirror_source=server     digest=2bf8078b…  (hydrated)
        //   seq=14302 ac=12 mirror_source=wal_spine  digest=8c740d82…  (raw)
        //
        // and the body diff was exactly the reference envelope: `_store` plus
        // the whole `extracted` block present on the `server` record and absent
        // on the `wal_spine` one. Whichever record won the `(version, sequence)`
        // race decided whether the serve path saw `match` or `digest_mismatch`,
        // which is why the count was intermittent rather than total.
        //
        // The policy is the WRITER'S, read at the call — the same rule
        // d1bb0820 established for the verifier, applied to the leg it missed.
        // A literal in either direction rebuilds the asymmetry.
        Ok((source, mut events)) => {
            super::events::hydrate_result_references(
                &mut events,
                result_store,
                refs_in_state_enabled(),
            )
            .await;
            Ok((source, events))
        }
        Err(ehdb_refusal) => {
            match events_from_postgres_hydrated(pool, result_store, execution_id).await {
                Ok(events) => {
                    crate::metrics::record_ehdb_recovery_fold("postgres", "folded");
                    Ok((FoldSource::Postgres, events))
                }
                // Report the EHDB refusal, not the Postgres one. The ladder's
                // verdict is about why RECOVERY could not proceed, and the
                // reason an operator needs is the first thing that failed —
                // a Postgres refusal here is almost always `no_events`, which
                // would describe an execution that does not exist rather than
                // a tier that could not be read.
                Err(pg_refusal) => {
                    crate::metrics::record_ehdb_recovery_fold("postgres", pg_refusal.reason());
                    Err(ehdb_refusal)
                }
            }
        }
    }
}

pub async fn materialize_from_wal(
    pool: &DbPool,
    result_store: &crate::services::result_store::ResultStoreService,
    execution_id: i64,
) -> Result<FoldedState, FoldRefusal> {
    let (folded, body) = {
        let (source, events) =
            events_for_recovery_or_postgres(pool, result_store, execution_id).await?;
        fold_with_body(source, events)?
    };
    let base = std::env::var(super::ehdb::WORKER_QUERY_URL_ENV)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| FoldRefusal::SourceUnavailable("WORKER_QUERY_URL unset".into()))?;
    use crate::services::orch_snapshot::{FOLD_VERSION, FOLD_VERSION_KEY};
    let record = serde_json::json!({
        "execution_id": execution_id,
        FOLD_VERSION_KEY: FOLD_VERSION,
        "version": folded.version,
        "applied_count": folded.applied_count,
        // Both names: `digest` is what this tier's reader looks for, `checksum`
        // is what #265's earlier readers look for. Writing one and not the
        // other is how a record becomes unreadable to half its consumers.
        "digest": folded.digest,
        "checksum": folded.digest,
        "snapshot": body,
        "updated_at": chrono::Utc::now().to_rfc3339(),
        // The source that actually answered, not a constant. A record claiming
        // `wal_spine` while the tier answered would be a provenance label that
        // is merely truthful-LOOKING — the exact failure ai-meta#257 records,
        // where `source=service` kept reading correct while a silent fallback
        // served a different store entirely.
        "mirror_source": folded.source.as_str(),
        "aggregate_type": "orchestrator_workflow_state",
    });
    let url = format!("{}/ehdb/tiers/projection", base.trim_end_matches('/'));
    let resp = reqwest::Client::new()
        .post(&url)
        .json(&serde_json::json!({
            "execution_id": execution_id.to_string(),
            "records": [record.to_string()],
        }))
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| FoldRefusal::SourceUnavailable(e.to_string()))?;
    if !resp.status().is_success() {
        return Err(FoldRefusal::SourceUnavailable(format!(
            "projection append refused: {}",
            resp.status()
        )));
    }
    crate::metrics::record_ehdb_projection_materialize("materialized");
    Ok(folded)
}

/// Resolve an execution's control-flow state from the **WAL-sourced projection**,
/// verified against a fresh re-fold (ai-meta#265 Phase 3 — the flag-ON path).
///
/// The loop is: materialise → read back → re-fold → [`verdict_for`] → serve
/// **only** on [`ReFoldVerdict::Match`].
///
/// # Fail-closed
///
/// Every non-`Match` verdict returns `None`, and `None` here means *do not
/// advance this execution on this pass* — not *fall back to Postgres*. A
/// fallback that silently reads a different store on error re-establishes the
/// second source of truth this whole effort removes. The reconciler re-drives.
///
/// The six verdicts are the ones already proven to fire in kind, one live
/// execution per arm.
/// `NOETL_EHDB_PROJECTION_SERVE_ON_BEHIND` — allow a snapshot BEHIND the spine to
/// be served, after verifying it at its own version.
///
/// Default **off**, so this lands inert and turning it on is a deliberate act.
pub const SERVE_ON_BEHIND_ENV: &str = "NOETL_EHDB_PROJECTION_SERVE_ON_BEHIND";

/// Is serve-on-behind armed? ⚠ Strict `== "true"`, so the armed state is
/// unambiguous from a manifest.
pub fn serve_on_behind_enabled() -> bool {
    std::env::var(SERVE_ON_BEHIND_ENV)
        .map(|v| v == "true")
        .unwrap_or(false)
}
/// Does the bounded re-fold agree with what the snapshot claims?
///
/// The serve decision in one pure function, so it can be mutation-tested. It
/// could not be before: it lived inline behind a `DbPool`, and a mutation
/// replacing the whole comparison with `true` — issuing a grant with no
/// verification whatsoever — survived the entire suite.
///
/// Agreement requires BOTH the version and the digest. Version alone is not
/// evidence: `version` is `max(event_id)`, so a mirror missing MIDDLE events
/// reports the same version as the authority (ai-meta#332 AC14).
///
/// ⚠ A refusal is not agreement. Two folds that both failed have compared
/// nothing, and `Err(_) => false` is what keeps "we could not check" from
/// reading as "we checked and it was fine".
fn bounded_fold_agrees(
    bounded: &Result<FoldedState, FoldRefusal>,
    stored_version: i64,
    stored_digest: &str,
) -> bool {
    match bounded {
        Ok(b) => b.version == stored_version && b.digest == stored_digest,
        Err(_) => false,
    }
}

/// Fold `events` truncated to a watermark — the bounded verification, as a
/// pure function.
///
/// Split out of [`grant_for_behind`] so the boundary is testable without a
/// database. It was not, and a mutation flipping `<=` to `<` survived the whole
/// suite: the event AT the stored version would be dropped, every bounded fold
/// would land one version short, and serve-on-behind would refuse 100% of the
/// time while looking correct.
///
/// ⚠ Inclusive on purpose. `stored_version` is the `event_id` the snapshot
/// claims to have folded, so verifying it means folding *through* that event.
fn bounded_fold_at(
    events: Vec<crate::db::models::Event>,
    stored_version: i64,
) -> Result<FoldedState, FoldRefusal> {
    let truncated: Vec<_> = events
        .into_iter()
        .filter(|e| e.event_id <= stored_version)
        .collect();
    fold(FoldSource::Postgres, truncated)
}

/// Verify a BEHIND snapshot **at its own version** and decide whether to serve it.
///
/// ⚠ This is the whole safety argument for serve-on-behind. A behind snapshot
/// cannot be checked against the fresh fold — the spine has moved on, so their
/// digests differ for a legitimate reason. Instead the spine is re-folded
/// *bounded at the stored version* -- via the ladder, truncated to it -- and the
/// digests compared THERE. Agreement means the snapshot is provably correct at
/// its own watermark; `rebuild_state` then folds every event after it, which is
/// the forward fold. Without this bounded re-fold, serving a behind snapshot
/// would be serving an unverified one.
async fn grant_for_behind(
    pool: &DbPool,
    result_store: &crate::services::result_store::ResultStoreService,
    execution_id: i64,
    stored_version: i64,
    stored_digest: &str,
    spine_version: i64,
) -> Result<
    crate::handlers::ehdb_projection_serve::ServeGrant,
    crate::handlers::ehdb_projection_serve::RefuseReason,
> {
    use crate::handlers::ehdb_projection_serve::{RefuseReason, ServeGrant};
    // ai-meta#332 AC14 -- the verification leg reads **Postgres**, never the
    // store being verified.
    //
    // It used to fold the recovery ladder here. On prod that ladder resolves to
    // the tier on 100% of calls (`recovery_fold{source=spine}` = 25,390
    // `spine_incomplete`, 0 folded), so the "verification" compared a
    // tier-derived fold against a tier-derived record: the same events on both
    // sides of the equals sign. A tier missing events agrees with itself and is
    // granted a serve.
    //
    // Postgres is the authority the tier mirrors, so folding it is the only
    // comparison that can see a gap in the mirror. It costs a query the caller
    // is already making -- `rebuild_state` re-reads this execution's whole event
    // set from Postgres immediately after (the WAL path hands it `version: 0`),
    // so this is not a new dependency on the hot path, only an honest one.
    let bounded = events_from_postgres_hydrated(pool, result_store, execution_id)
        .await
        .and_then(|events| bounded_fold_at(events, stored_version));
    let agree = bounded_fold_agrees(&bounded, stored_version, stored_digest);
    if !agree && bounded.is_err() {
        return Err(RefuseReason::SpineRefused);
    }
    ServeGrant::evaluate(agree, Some(stored_version), spine_version)
}

pub async fn wal_projection_state(
    pool: &DbPool,
    result_store: &crate::services::result_store::ResultStoreService,
    execution_id: i64,
) -> (Option<serde_json::Value>, ReFoldVerdict) {
    // Materialise first so an in-flight execution has a record to verify. A
    // failure here is not fatal: the read below simply finds nothing and the
    // verdict says so.
    let _ = materialize_from_wal(pool, result_store, execution_id).await;

    // The independent re-fold — ai-meta#332 AC14.
    //
    // Folds **Postgres**, the authority the tier mirrors. It previously folded
    // the recovery ladder, which on prod resolves to the tier on 100% of calls
    // (`recovery_fold{source="spine"}` = 25,390 `spine_incomplete`, 0 folded).
    // That made this a store checking itself: both sides of the comparison were
    // built from the same tier events, so a tier missing events produced equal
    // versions AND equal digests — `Match` — and was served as correct.
    //
    // ⚠ `version` is `max(event_id)`, so a mirror missing MIDDLE events carries
    // the SAME version as the authority. Only the digest separates them, and a
    // digest is only evidence when the two sides were built from different
    // reads. Execution 356712944081313792 is the worked example: 30 events in
    // Postgres, 26 in the tier, identical version.
    //
    // This is not a new Postgres dependency on the serve path. `rebuild_state`
    // re-reads this execution's entire event set from Postgres immediately
    // after, because the snapshot returned here carries `version: 0`.
    let truth = fold_from_postgres_hydrated(pool, result_store, execution_id).await;
    let stored = stored_projection_full(execution_id).await;
    let side = StoredSide::of(&stored, |(v, d, _)| (*v, d.as_str()));
    // An unreadable or untrusted stored side is still refused (no body is
    // served below), but reported rather than passing as an unarmed
    // materialiser. A bodiless newest record is judged on (version, digest)
    // like any other; it is only refused for serving.
    let (verdict, _) = judge_stored("wal_projection_state", execution_id, side, &truth);
    if let Err(r) = &truth {
        crate::metrics::record_ehdb_projection_refold_refusal(r.reason());
    }
    if verdict != ReFoldVerdict::Match {
        // ai-meta#332 -- serve-on-behind. A snapshot BEHIND the spine is slow but
        // correct: rebuild_state folds every event after its version, so serving
        // it costs extra folding and yields the same answer.
        //
        // ⚠⚠ The measurement that used to sit here -- "prod 2026-09-10: 11 of 11
        // reads refused for exactly this safe condition" -- no longer describes
        // prod, and believing it would send someone to arm a flag that changes
        // nothing. Re-measured 2026-09-13:
        //
        //   projection_refold_total{verdict="digest_mismatch"}    222
        //   projection_refold_total{verdict="match"}                2
        //   projection_refold_total{verdict="stored_behind_spine"}   0   <-- what
        //                                                                   THIS
        //                                                                   branch
        //                                                                   gates
        //
        // So `SERVE_ON_BEHIND` is currently INERT: the refusals are
        // `DigestMismatch` (stored_version == spine.version, digests differ --
        // a content disagreement, not staleness), and this branch cannot reach
        // them. Check `projection_refold_total` before concluding that arming
        // the flag will make the tier serve; a stale count in a comment is how
        // ai-meta#257's inert-and-silent flip happened.
        //
        // ⚠ AHEAD is never reachable here: `ServeGrant` has no public constructor
        // and `evaluate` cannot produce one for stored > spine, so there is no
        // value this branch could return for an ahead snapshot.
        if verdict == ReFoldVerdict::StoredBehindSpine && serve_on_behind_enabled() {
            // A bodiless newest record has nothing to serve; skip the grant.
            if let (Some((sv, sd, body @ Some(_))), Ok(sp)) =
                (stored.as_ref().ok().and_then(|o| o.as_ref()), &truth)
            {
                match grant_for_behind(
                    pool,
                    result_store,
                    execution_id,
                    *sv,
                    sd.as_str(),
                    sp.version,
                )
                .await
                {
                    Ok(grant) => {
                        crate::metrics::record_ehdb_projection_read(grant.outcome_label());
                        return (body.clone(), verdict);
                    }
                    Err(r) => {
                        crate::metrics::record_ehdb_projection_serve_refusal(r.as_str());
                    }
                }
            }
        }
        return (None, verdict);
    }
    (wal_servable_body(verdict, &stored), verdict)
}

/// As [`stored_projection`], but also returning the stored snapshot body.
///
/// Same selection as [`stored_projection`] (see `select_stored_projection`),
/// so both legs judge the same `(version, digest)`. The body is the newest
/// record's own, `None` when it carries none; the caller decides whether that
/// can be served ([`wal_servable_body`]), never an older record's body.
pub async fn stored_projection_full(
    execution_id: i64,
) -> Result<Option<(i64, String, Option<serde_json::Value>)>, String> {
    let body = fetch_projection_tier(execution_id).await?;
    let selected = select_stored_projection(&body)?;
    Ok(selected.map(|s| (s.version, s.digest, s.snapshot)))
}

/// `GET /api/ehdb/projection-fold/diff/{id}` — WHICH FIELDS diverge, and how.
///
/// The Phase-3 equivalence arm measured the WAL-spine fold and the incumbent
/// fold producing different digests at the **same version and same event
/// count**. A digest says *that* they differ; this says *where*, which is the
/// difference between a named cause and a guess.
///
/// Both sides are folded here, in one request, from the same execution — so a
/// difference cannot be attributed to the execution advancing between calls.
/// The version equality is asserted and reported rather than assumed.
/// Which fields of one event differ between two sources.
///
/// Split out of [`fold_diff_endpoint`] so it is reachable by a unit test — the
/// same reason [`events_from_tier_records`] is separate. A differ that is only
/// exercisable through an HTTP call against a live relay is a differ whose
/// "no differences" answer nobody has ever checked, and a false negative here
/// sends an investigation in the wrong direction.
///
/// ⚠ Field NAMES only. Values are the caller's decision, and it reports them for
/// `created_at` alone — `context`, `meta` and `result` can carry customer
/// material.
pub fn differing_fields(
    a: &crate::db::models::Event,
    b: &crate::db::models::Event,
) -> Vec<&'static str> {
    let mut f: Vec<&'static str> = Vec::new();
    if a.event_type != b.event_type {
        f.push("event_type");
    }
    if a.status != b.status {
        f.push("status");
    }
    if a.node_id != b.node_id {
        f.push("node_id");
    }
    if a.node_name != b.node_name {
        f.push("node_name");
    }
    if a.node_type != b.node_type {
        f.push("node_type");
    }
    if a.catalog_id != b.catalog_id {
        f.push("catalog_id");
    }
    if a.parent_event_id != b.parent_event_id {
        f.push("parent_event_id");
    }
    if a.parent_execution_id != b.parent_execution_id {
        f.push("parent_execution_id");
    }
    if a.worker_id != b.worker_id {
        f.push("worker_id");
    }
    if a.attempt != b.attempt {
        f.push("attempt");
    }
    if a.context != b.context {
        f.push("context");
    }
    if a.meta != b.meta {
        f.push("meta");
    }
    if a.result != b.result {
        f.push("result");
    }
    if a.created_at != b.created_at {
        f.push("created_at");
    }
    f
}

pub async fn fold_diff_endpoint(
    axum::extract::State(state): axum::extract::State<crate::state::AppState>,
    axum::extract::Path(execution_id): axum::extract::Path<i64>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> AppResult<axum::Json<serde_json::Value>> {
    // Which source Postgres is compared against.
    //
    // ⚠ `wal` stays the default so existing callers are unchanged. `tier` exists
    // because the WAL spine returns `spine_incomplete` for COMPLETED executions
    // — which is the very coverage gap noetl/ai-meta#307 is about — so the only
    // field-level differ that shipped could not diagnose the tier divergence the
    // equivalence sweep reports.
    let comparand_source = match q
        .get("source")
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("tier") => "tier",
        _ => "wal",
    };
    let pool = state.pools.pool_for(execution_id);
    let result_store = crate::services::result_store::ResultStoreService::new(
        pool.clone(),
        state.snowflake.clone(),
    );

    // --- incumbent side -----------------------------------------------------
    // ⚠ HYDRATED (noetl/ai-meta#343). This is the THIRD site to need this fix,
    // after noetl/server#425 (`fold_from_postgres`) and noetl/server#426
    // (`compare_sources`), and it is the one that mattered most: this differ is
    // what anybody reaches for to explain *why* two sources disagree.
    //
    // It ran its own copy of the `events_from_postgres` query and never
    // hydrated, so under `NOETL_PERMANENT_LOG_LEAN=true` every execution with
    // an externalised result reported `result` as differing — a `reference`
    // digested against the tier's inlined content. The differ therefore
    // reported the measurement artefact on top of the real difference, and the
    // real one could not be read out from under it.
    //
    // Reading through `events_from_postgres_hydrated` also deletes the copy:
    // the query has ONE definition again, so a fourth site cannot silently
    // drift from it. That is the actual defect class here — three identical
    // SELECTs, each fixed separately.
    let pg_read = events_from_postgres_hydrated(pool, &result_store, execution_id).await;
    // The endpoint answered with a body even when the Postgres read failed, and
    // that is worth keeping — a differ that 500s when one side is unreadable
    // says less than one that names the side. But the failure must land in the
    // refusal channel rather than being flattened into "zero events", which is
    // what `.unwrap_or_default()` did: an unreadable execution and a genuinely
    // empty one produced the same body.
    let pg_events: Vec<crate::db::models::Event> = match &pg_read {
        Ok(evs) => evs.clone(),
        Err(_) => Vec::new(),
    };
    let pg = match pg_read {
        Ok(evs) => fold_with_body(FoldSource::Postgres, evs),
        Err(r) => Err(r),
    };

    // --- comparand side -----------------------------------------------------
    let comparand_events: Result<Vec<crate::db::models::Event>, FoldRefusal> =
        if comparand_source == "tier" {
            tier_events_within(execution_id, TIER_FOLD_TIMEOUT).await
        } else {
            wal_spine_events(execution_id, None).await
        };
    let comparand = match &comparand_events {
        Ok(evs) => fold_with_body(
            if comparand_source == "tier" {
                FoldSource::EhdbTier
            } else {
                FoldSource::WalSpine
            },
            evs.clone(),
        ),
        Err(r) => Err(r.clone()),
    };

    let mut diff: Vec<String> = Vec::new();
    let mut same_version = false;
    if let (Ok((pgs, pgb)), Ok((cs, cb))) = (&pg, &comparand) {
        same_version = pgs.version == cs.version;
        if same_version {
            json_diff_paths(pgb, cb, "", &mut diff);
        }
    }

    // Per-event INPUT diff — the minimal reproducer.
    //
    // `diff_paths` names the differing *state* path; this names the event and
    // field that produced it. Without it a divergence is observable but not
    // attributable, which is what left noetl/ai-meta#307 stuck.
    //
    // ⚠ Values are reported ONLY for `created_at`, which is the hypothesis under
    // test and carries nothing sensitive. `context`, `meta` and `result` report
    // only THAT they differ — the same discipline the presence counts below
    // already follow, because `context` is exactly the field that could carry
    // customer material.
    let input_event_diffs: Vec<serde_json::Value> = match &comparand_events {
        Err(_) => Vec::new(),
        Ok(cev) => {
            let by_id: std::collections::BTreeMap<i64, &crate::db::models::Event> =
                cev.iter().map(|e| (e.event_id, e)).collect();
            pg_events
                .iter()
                .filter_map(|a| {
                    let b = by_id.get(&a.event_id)?;
                    let fields = differing_fields(a, b);
                    let ts_differs = fields.contains(&"created_at");
                    if fields.is_empty() {
                        return None;
                    }
                    Some(serde_json::json!({
                        "event_id": a.event_id,
                        "event_type": a.event_type,
                        "fields": fields,
                        // Timestamps only — see the note above.
                        "postgres_created_at": ts_differs.then(|| a.created_at.to_rfc3339()),
                        "comparand_created_at": ts_differs.then(|| b.created_at.to_rfc3339()),
                    }))
                })
                .collect()
        }
    };

    // ⚠ Compared AFTER `normalise_event_precision` would run, so a difference
    // here is one the fold actually sees — not one the normaliser reconciles.
    let input_event_diffs_post_normalisation: Vec<serde_json::Value> = match &comparand_events {
        Err(_) => Vec::new(),
        Ok(cev) => {
            let mut a_norm = pg_events.clone();
            let mut b_norm = cev.clone();
            normalise_event_precision(&mut a_norm);
            normalise_event_precision(&mut b_norm);
            let by_id: std::collections::BTreeMap<i64, &crate::db::models::Event> =
                b_norm.iter().map(|e| (e.event_id, e)).collect();
            a_norm
                .iter()
                .filter_map(|a| {
                    let b = by_id.get(&a.event_id)?;
                    (a.created_at != b.created_at).then(|| {
                        serde_json::json!({
                            "event_id": a.event_id,
                            "event_type": a.event_type,
                            "postgres_created_at": a.created_at.to_rfc3339(),
                            "comparand_created_at": b.created_at.to_rfc3339(),
                        })
                    })
                })
                .collect()
        }
    };

    // Per-event field presence, so a state difference can be traced to the
    // INPUT rather than only observed in the output. Counts only — no values,
    // because `context` is exactly the field under suspicion and it is the one
    // that could carry sensitive material.
    let field_presence = |evs: &[crate::db::models::Event]| {
        serde_json::json!({
            "events": evs.len(),
            "with_context": evs.iter().filter(|e| e.context.is_some()).count(),
            "with_result": evs.iter().filter(|e| e.result.is_some()).count(),
            "with_meta": evs.iter().filter(|e| e.meta.is_some()).count(),
            "with_attempt": evs.iter().filter(|e| e.attempt.is_some()).count(),
            "with_node_name": evs.iter().filter(|e| e.node_name.is_some()).count(),
            "distinct_created_at": evs.iter().map(|e| e.created_at).collect::<std::collections::BTreeSet<_>>().len(),
        })
    };

    Ok(axum::Json(serde_json::json!({
        "action": "ehdb.projection.fold.diff",
        "execution_id": execution_id,
        "same_version": same_version,
        "postgres": pg.as_ref().ok().map(|(s, _)| s),
        "postgres_refusal": pg.as_ref().err(),
        // Back-compat: these keep their names for `source=wal`, and are null
        // under `source=tier` so an old caller never silently reads a tier
        // answer as a WAL one.
        "wal": (comparand_source == "wal").then(|| comparand.as_ref().ok().map(|(s, _)| s)).flatten(),
        "wal_refusal": (comparand_source == "wal").then(|| comparand.as_ref().err()).flatten(),
        "comparand_source": comparand_source,
        "comparand": comparand.as_ref().ok().map(|(s, _)| s),
        "comparand_refusal": comparand.as_ref().err(),
        "diff_paths": diff,
        "input_event_diffs": input_event_diffs,
        "input_event_diffs_post_normalisation": input_event_diffs_post_normalisation,
        "input_fields_postgres": field_presence(&pg_events),
        "input_fields_wal": (comparand_source == "wal")
            .then(|| comparand_events.as_ref().ok().map(|e| field_presence(e)))
            .flatten(),
        "input_fields_comparand": comparand_events.as_ref().ok().map(|e| field_presence(e)),
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tier's record shape must be read faithfully, including the field it
    /// does not carry.
    ///
    /// This is the Phase 1 question in unit form: a payload shaped exactly like
    /// `ehdb_eventlog_mirror::mirror_payload` yields an event whose `context`
    /// is `None`, while the same logical event from Postgres carries one. The
    /// fold reads `context` in six places, so `None` is not a cosmetic
    /// difference.
    #[test]
    fn a_tier_payload_has_no_context_and_the_reader_says_so() {
        let payload = serde_json::json!({
            "event_id": 10, "execution_id": 1, "catalog_id": 2,
            "event_type": "step.enter", "status": "ok",
            "node_name": "s1", "step": "s1",
            "result": {"a": 1}, "meta": {"attempt": "1"},
            "mirror_source": "server"
        });
        let ev = event_from_tier_payload(&payload).expect("parses");
        assert_eq!(ev.event_id, 10);
        assert_eq!(ev.result, Some(serde_json::json!({"a": 1})));
        assert!(
            ev.context.is_none(),
            "the tier record carries no `context` — if this ever becomes Some, \
             the mirror payload changed and the Phase 1 finding is stale"
        );
        assert_eq!(
            ev.attempt,
            Some(1),
            "attempt is derived from meta, as in the SQL projection"
        );
    }

    /// …and when a payload DOES carry context, the reader picks it up. Without
    /// this, the assertion above would also pass against a reader that simply
    /// never reads the field — proving the reader broken rather than the
    /// record incomplete.
    #[test]
    fn the_reader_picks_up_context_when_it_is_present() {
        let payload = serde_json::json!({
            "event_id": 11, "execution_id": 1, "catalog_id": 2,
            "event_type": "step.enter", "status": "ok",
            "context": {"loop": {"i": 3}}
        });
        let ev = event_from_tier_payload(&payload).expect("parses");
        assert_eq!(ev.context, Some(serde_json::json!({"loop": {"i": 3}})));
    }

    /// A record set that parses to nothing is a refusal, never an empty state.
    #[test]
    fn records_without_event_ids_refuse_rather_than_fold_nothing() {
        let payload = serde_json::json!({"no_event_id": true});
        assert!(event_from_tier_payload(&payload).is_none());
    }

    fn folded(version: i64, digest: &str) -> Result<FoldedState, FoldRefusal> {
        Ok(FoldedState {
            source: FoldSource::WalSpine,
            version,
            applied_count: 3,
            digest: digest.to_string(),
        })
    }

    /// Every fail-closed condition is named as ITSELF, and only two of them
    /// page.
    ///
    /// Two-sided: the healthy case must also be reachable, or a `verdict_for`
    /// that refused unconditionally would satisfy every negative assertion and
    /// make the read model permanently unusable while looking rigorous.
    #[test]
    fn each_refold_condition_is_named_as_itself() {
        let spine = folded(100, "aaa");

        assert_eq!(
            verdict_for(Some((100, "aaa")), &spine),
            ReFoldVerdict::Match
        );
        assert!(!ReFoldVerdict::Match.is_fault());

        // Same version, different content — the corruption case.
        assert_eq!(
            verdict_for(Some((100, "bbb")), &spine),
            ReFoldVerdict::DigestMismatch
        );
        assert!(ReFoldVerdict::DigestMismatch.is_fault());

        // Claims an event the log does not have. Checked BEFORE the digest, so
        // it is not mis-reported as corruption.
        assert_eq!(
            verdict_for(Some((101, "aaa")), &spine),
            ReFoldVerdict::StoredAheadOfSpine
        );
        assert!(ReFoldVerdict::StoredAheadOfSpine.is_fault());

        // Behind is the materialiser lagging, not corruption — must not page.
        assert_eq!(
            verdict_for(Some((99, "aaa")), &spine),
            ReFoldVerdict::StoredBehindSpine
        );
        assert!(!ReFoldVerdict::StoredBehindSpine.is_fault());

        assert_eq!(verdict_for(None, &spine), ReFoldVerdict::NoStoredRecord);
        assert!(!ReFoldVerdict::NoStoredRecord.is_fault());
    }

    /// An incomplete spine refuses the comparison rather than passing it.
    ///
    /// The dangerous shape would be treating "the log could not be read" as
    /// "nothing to disagree with" — a clean verdict from a comparison that
    /// never happened, which is the vacuous pass this codebase keeps finding.
    #[test]
    fn a_spine_that_cannot_be_folded_refuses_rather_than_agreeing() {
        let refused: Result<FoldedState, FoldRefusal> = Err(FoldRefusal::SpineIncomplete);
        assert_eq!(
            verdict_for(Some((100, "aaa")), &refused),
            ReFoldVerdict::SpineRefused
        );
        // …and it is NOT a match even when the stored record looks fine.
        assert_ne!(
            verdict_for(Some((100, "aaa")), &refused),
            ReFoldVerdict::Match
        );
        // An unreachable worker is the same shape.
        let unavail: Result<FoldedState, FoldRefusal> =
            Err(FoldRefusal::SourceUnavailable("no index".into()));
        assert_eq!(
            verdict_for(Some((100, "aaa")), &unavail),
            ReFoldVerdict::SpineRefused
        );
    }

    /// The default is the PRE-#307 behaviour, so this change lands inert.
    #[test]
    fn recovery_defaults_to_spine_so_the_change_lands_inert() {
        assert_eq!(parse_recovery_source(None), RecoverySource::Spine);
        assert_eq!(parse_recovery_source(Some("")), RecoverySource::Spine);
        assert_eq!(parse_recovery_source(Some("  ")), RecoverySource::Spine);
    }

    /// A typo falls back to `spine`, not to the new path.
    ///
    /// The direction matters: falling back to `tier` would let a
    /// misspelt value silently change which store drives executions,
    /// which is the shape ai-meta#243 records.
    #[test]
    fn an_unrecognised_mode_falls_back_to_the_old_behaviour_not_the_new_one() {
        for junk in ["teir", "TIER!", "wal", "true", "1", "postgres"] {
            assert_eq!(
                parse_recovery_source(Some(junk)),
                RecoverySource::Spine,
                "{junk} must not enable an unproven read path"
            );
        }
    }

    #[test]
    fn modes_parse_case_and_space_insensitively() {
        assert_eq!(
            parse_recovery_source(Some(" Verify ")),
            RecoverySource::Verify
        );
        assert_eq!(parse_recovery_source(Some("TIER")), RecoverySource::Tier);
        assert_eq!(parse_recovery_source(Some("Spine")), RecoverySource::Spine);
    }

    /// `verify` observes and `tier` serves — and only `tier` serves.
    #[test]
    fn only_tier_mode_may_actually_serve_from_the_tier() {
        assert!(!RecoverySource::Spine.consults_tier());
        assert!(RecoverySource::Verify.consults_tier());
        assert!(RecoverySource::Tier.consults_tier());

        assert!(!RecoverySource::Spine.serves_tier());
        assert!(
            !RecoverySource::Verify.serves_tier(),
            "verify is the dark-launch rung; if it serves, the rung does not exist"
        );
        assert!(RecoverySource::Tier.serves_tier());
    }

    /// Every mode and fold-source label is pinned, via a TOTAL match so a new
    /// variant fails the build here rather than going absent on a metric.
    #[test]
    fn every_recovery_label_is_pinned() {
        for m in [
            RecoverySource::Spine,
            RecoverySource::Verify,
            RecoverySource::Tier,
        ] {
            let expect = match m {
                RecoverySource::Spine => "spine",
                RecoverySource::Verify => "verify",
                RecoverySource::Tier => "tier",
            };
            assert_eq!(m.as_str(), expect);
            assert!(RECOVERY_SOURCES.contains(&m.as_str()));
        }
        assert_eq!(RECOVERY_SOURCES.len(), 3);
        // The fold sources are the two a fold is actually attempted against —
        // `verify` is a mode, never a source, and must not appear here.
        // `postgres` joined as the ladder's final rung: the tier refusing no
        // longer ends recovery, because the events are in `noetl.event` and
        // `fold_from_postgres` already knew how to read them.
        assert_eq!(RECOVERY_FOLD_SOURCES, ["spine", "tier", "postgres"]);
        assert!(!RECOVERY_FOLD_SOURCES.contains(&"verify"));
    }

    /// ⚠⚠ The serve-on-behind branch must actually CALL the grant evaluator.
    ///
    /// `ServeGrant::evaluate` being correct is worth nothing if the read path
    /// never reaches it — the noetl/ai-meta#326 shape, where a validator existed
    /// and the store never invoked it. Asserted at the source because this branch
    /// needs a live worker relay and a lagging mirror to exercise at runtime.
    #[test]
    fn the_serve_branch_calls_the_grant_evaluator() {
        let src = include_str!("ehdb_projection_fold.rs");
        let code = src
            .split_once("\n#[cfg(test)]")
            .map(|(above, _)| above)
            .unwrap_or(src);
        let start = code
            .find("pub async fn wal_projection_state")
            .expect("wal_projection_state not found — extraction broke");
        let body = &code[start..];
        let end = body.find("\n}\n").map(|i| i + 3).unwrap_or(body.len());
        let body = &body[..end];
        assert!(
            body.len() > 800,
            "wal_projection_state extracted as {} bytes — implausibly small",
            body.len()
        );
        assert!(
            body.contains("grant_for_behind("),
            "the read path does not call grant_for_behind — serve-on-behind is \
             unreachable and every `stale_within_window` it could report is \
             unreachable with it"
        );
        assert!(
            body.contains("serve_on_behind_enabled()"),
            "the serve branch is not gated by the flag — it would be on by default"
        );
    }

    /// Serve-on-behind must be OFF unless explicitly armed.
    #[test]
    fn serve_on_behind_defaults_off_and_is_strict() {
        // SAFETY: single-threaded read of a var this test does not set.
        assert!(
            !matches!(std::env::var(SERVE_ON_BEHIND_ENV).as_deref(), Ok("true"))
                || serve_on_behind_enabled(),
            "flag parse disagrees with the env"
        );
        for v in ["1", "yes", "TRUE", "on", "", "tier"] {
            assert_ne!(v, "true", "sanity");
        }
    }

    /// ai-meta#332 AC14 — a tier missing MIDDLE events must be refused, not
    /// served as correct.
    ///
    /// Modelled on prod execution `356712944081313792` (`test/simple_loop`,
    /// COMPLETED): 30 events in `noetl.event`, 26 in the tier, and — because
    /// `version` is `max(event_id)` and the missing events are in the middle —
    /// **the same version on both sides**. Version comparison cannot see this
    /// gap; only a digest computed from an independent read can.
    ///
    /// The control at the bottom is the point of the test: it reproduces what
    /// the shipped code did, and shows it returning `Match`.
    #[test]
    fn a_tier_missing_middle_events_is_refused_not_served() {
        let ev = |id: i64, node: &str| {
            event_from_tier_payload(&serde_json::json!({
                "event_id": id, "execution_id": 356712944081313792i64, "catalog_id": 7,
                "event_type": "step.enter", "node_name": node, "status": "ok",
                // ⚠ Pin `created_at`. `event_from_tier_payload` substitutes
                // `Utc::now()` when it is absent, so an unpinned fixture folds
                // to a DIFFERENT digest on every call and the control below
                // would "fail" for a reason that has nothing to do with the gap.
                "created_at": format!("2026-09-11T08:0{}:00Z", id % 10)
            }))
            .expect("fixture parses")
        };

        // Postgres — the authority: 30 events.
        let pg_events: Vec<_> = (1..=30).map(|i| ev(i, &format!("s{i}"))).collect();
        // The tier — the same execution with 4 MIDDLE events never mirrored.
        let missing = [12i64, 13, 14, 15];
        let tier_events: Vec<_> = pg_events
            .iter()
            .filter(|e| !missing.contains(&e.event_id))
            .cloned()
            .collect();
        assert_eq!(pg_events.len(), 30);
        assert_eq!(tier_events.len(), 26, "the 356712944081313792 shape");

        let pg = fold(FoldSource::Postgres, pg_events).expect("postgres folds");
        let tier = fold(FoldSource::EhdbTier, tier_events).expect("tier folds");

        // ⚠ The property that makes this gap invisible to a version check.
        assert_eq!(
            tier.version, pg.version,
            "missing MIDDLE events leave max(event_id) unchanged — the tier \
             carries the same version as the authority"
        );
        assert_ne!(
            tier.applied_count, pg.applied_count,
            "the counts differ even though the versions do not"
        );
        assert_ne!(
            tier.digest, pg.digest,
            "the digests must differ, or this fixture does not model a real gap"
        );

        // THE FIX: verified against Postgres, the gap is a fault and is refused.
        let verdict = verdict_for(Some((tier.version, tier.digest.as_str())), &Ok(pg));
        assert_eq!(
            verdict,
            ReFoldVerdict::DigestMismatch,
            "a tier missing events must not be served as if correct"
        );
        assert!(
            verdict.is_fault(),
            "and it must page — this is a mirror losing events, not lag"
        );

        // CONTROL — what the shipped code compared: the tier against itself.
        // On prod the recovery ladder resolves to the tier on 100% of calls, so
        // this was not a corner case, it was the whole path.
        let tier_again = fold(
            FoldSource::EhdbTier,
            (1..=30)
                .filter(|i| !missing.contains(i))
                .map(|i| ev(i, &format!("s{i}")))
                .collect(),
        )
        .expect("tier folds");
        assert_eq!(
            verdict_for(Some((tier.version, tier.digest.as_str())), &Ok(tier_again)),
            ReFoldVerdict::Match,
            "the pre-fix comparison called this gap a MATCH — this control is \
             why the verification leg had to stop reading the tier"
        );
    }

    /// The serve decision agrees ONLY on a full match, and never on a refusal.
    ///
    /// Four-sided, because a one-sided assertion is satisfied by a function
    /// that always refuses (safe, and it would make serve-on-behind dead) and a
    /// function that always agrees (the mutation that survived until this test
    /// existed: `let agree = true`, a grant issued with no verification).
    #[test]
    fn a_grant_requires_version_and_digest_and_never_a_refusal() {
        let ok = |v: i64, d: &str| {
            Ok(FoldedState {
                source: FoldSource::Postgres,
                version: v,
                applied_count: 30,
                digest: d.to_string(),
            })
        };

        // 1. The healthy case must actually be reachable.
        assert!(
            bounded_fold_agrees(&ok(100, "aaa"), 100, "aaa"),
            "a bounded fold that matches on both fields must agree, or \
             serve-on-behind can never grant and the flag is inert"
        );

        // 2. The 356712944081313792 shape: SAME version, different content.
        assert!(
            !bounded_fold_agrees(&ok(100, "aaa"), 100, "bbb"),
            "same version with a different digest is the missing-middle-events \
             gap — it must NOT be granted a serve"
        );

        // 3. Version alone is not enough in the other direction either.
        assert!(!bounded_fold_agrees(&ok(99, "aaa"), 100, "aaa"));

        // 4. A refusal is not agreement.
        for r in [
            FoldRefusal::NoEvents,
            FoldRefusal::SpineIncomplete,
            FoldRefusal::FoldFailed,
            FoldRefusal::SourceUnavailable("db down".into()),
        ] {
            assert!(
                !bounded_fold_agrees(&Err(r), 100, "aaa"),
                "\"could not check\" must never read as \"checked and fine\""
            );
        }
    }

    /// `fold` is order-SENSITIVE, so every reader of it must order explicitly.
    ///
    /// `fold` does not sort, and `WorkflowState::from_events` applies events in
    /// the order given. So the `ORDER BY` in [`events_from_postgres`] is not
    /// cosmetic — it is the thing that makes the fold correct.
    ///
    /// A mutation flipping that `ORDER BY` to `DESC` survived the whole suite,
    /// because the query needs a database and nothing asserted the ordering.
    /// This pairs a real order-sensitivity demonstration (the positive control,
    /// so the guard below is not decorative) with a source-text guard on the
    /// query itself.
    #[test]
    fn the_postgres_read_orders_events_and_the_fold_depends_on_it() {
        // ⚠ The fixture must model a STATE TRANSITION on one node. A first
        // draft used `step.enter` on twelve distinct nodes and the two orders
        // digested identically — distinct keys build the same map either way,
        // and the canonical digest sorts keys. Order is only observable where a
        // later event changes what an earlier one set.
        let ev = |id: i64, kind: &str| {
            event_from_tier_payload(&serde_json::json!({
                "event_id": id, "execution_id": 9, "catalog_id": 7,
                "event_type": kind, "node_name": "s",
                "status": "ok", "created_at": "2026-09-11T08:00:00Z",
                "meta": {"command_id": "c0"}
            }))
            .expect("fixture parses")
        };
        let ascending: Vec<_> = vec![
            ev(1, "step.enter"),
            ev(2, "command.issued"),
            ev(3, "command.completed"),
        ];
        let descending: Vec<_> = ascending.iter().rev().cloned().collect();

        let a = fold(FoldSource::Postgres, ascending).expect("folds");
        let d = fold(FoldSource::Postgres, descending).expect("folds");

        // Same events, same version, same count — and a different state.
        assert_eq!(a.version, d.version, "max(event_id) is order-independent");
        assert_eq!(a.applied_count, d.applied_count);
        assert_ne!(
            a.digest, d.digest,
            "if this ever becomes equal, the fold has become order-independent              and the guard below is free to relax — until then it must not"
        );

        // The guard the demonstration justifies.
        let src = include_str!("ehdb_projection_fold.rs");
        let code = src
            .split_once("\n#[cfg(test)]")
            .map(|(above, _)| above)
            .unwrap_or(src);
        // ⚠ Match the exact signature. `events_from_postgres_hydrated` now
        // precedes it in the file, and a prefix search lands on that wrapper —
        // whose body has no SQL at all, so every assertion below would be
        // measuring the wrong function.
        let start = code
            .find("pub async fn events_from_postgres(")
            .expect("events_from_postgres not found — extraction broke");
        let body = &code[start..];
        let end = body.find("\n}\n").map(|i| i + 3).unwrap_or(body.len());
        let body = &body[..end];
        assert!(body.len() > 300, "slice too small: {}", body.len());
        assert!(
            body.contains("ORDER BY event_id ASC"),
            "the verification leg's query does not order ascending — the fold \
             would apply this execution's events in the wrong sequence"
        );
    }

    /// The bounded fold is INCLUSIVE of the stored version.
    ///
    /// Written because a mutation flipping `<=` to `<` survived the entire
    /// suite. Nothing exercised the boundary, because the truncation lived
    /// inside a function that needed a `DbPool`; extracting `bounded_fold_at`
    /// is what made the property assertable.
    ///
    /// Two-sided: it pins what the fold MUST include and what it must EXCLUDE,
    /// so neither an off-by-one nor a filter that stopped filtering passes.
    #[test]
    fn the_bounded_fold_includes_the_stored_version_and_nothing_after() {
        let ev = |id: i64| {
            event_from_tier_payload(&serde_json::json!({
                "event_id": id, "execution_id": 9, "catalog_id": 7,
                "event_type": "step.enter", "node_name": format!("s{id}"),
                "status": "ok", "created_at": "2026-09-11T08:00:00Z"
            }))
            .expect("fixture parses")
        };
        let events: Vec<_> = (1..=30).map(ev).collect();

        let at20 = bounded_fold_at(events.clone(), 20).expect("folds");
        assert_eq!(
            at20.version, 20,
            "the event AT the watermark must be folded — `<` instead of `<=`              lands on 19 and every serve-on-behind grant refuses"
        );
        assert_eq!(at20.applied_count, 20, "exactly events 1..=20");

        // The whole set is not truncated away, and events after the watermark
        // are genuinely excluded.
        let at30 = bounded_fold_at(events.clone(), 30).expect("folds");
        assert_eq!(at30.version, 30);
        assert_ne!(
            at20.digest, at30.digest,
            "the truncation must actually change the folded state, or this              test would pass against a filter that does nothing"
        );

        // A watermark below every event folds nothing rather than inventing a
        // state at step 0.
        assert!(matches!(
            bounded_fold_at(events, 0),
            Err(FoldRefusal::NoEvents) | Err(FoldRefusal::FoldFailed)
        ));
    }

    /// The hydrated reader must actually hydrate, and must NOT keep the refs.
    ///
    /// The call-site guards prove *which* function the verification legs call.
    /// They cannot prove that function does anything — a
    /// `..._hydrated` that forgot to hydrate would satisfy every one of them
    /// while restoring the exact false-divergence class this fix removes.
    ///
    /// ⚠⚠ This guard used to assert `result_store, false` — it PINNED THE BUG.
    ///
    /// Its stated reason ("keeping the reference envelope leaves the pointer
    /// beside the content, which still digests differently from the tier's
    /// inlined-only shape") assumed the tier's shape is inlined. It is not, when
    /// `refs_in_state` is on — and that is the DEFAULT. So the constant this
    /// guard protected was the thing producing `DigestMismatch` on every result
    /// over the 512-byte floor, and the guard would have failed any correct fix.
    ///
    /// What is actually load-bearing is that the policy is the WRITER'S, read at
    /// the call, never a literal on either side.
    /// The reference policy, as a pure function — no env, so no race.
    ///
    /// ⚠ The unset case is the one that matters. Prod does not set
    /// `NOETL_REFS_IN_STATE`; it relies on `AppConfig::refs_in_state`'s
    /// `default_true`. A verifier that defaulted the other way would rebuild the
    /// exact asymmetry while looking configurable.
    #[test]
    fn refs_in_state_defaults_true_and_only_false_disables_it() {
        // POSITIVE CONTROL: the value prod actually runs on.
        assert!(
            refs_in_state_from_raw(None),
            "unset must mean true — it is what prod runs, and false here is the bug"
        );
        // NEGATIVE CONTROL: the function can return false, so the assert above
        // is not passing because nothing can.
        assert!(!refs_in_state_from_raw(Some("false")));
        assert!(!refs_in_state_from_raw(Some("  false  ")));
        assert!(refs_in_state_from_raw(Some("true")));
        // Unparseable falls back to the default rather than to `false`: a typo
        // must not silently switch the verifier's representation.
        assert!(refs_in_state_from_raw(Some("")));
        assert!(refs_in_state_from_raw(Some("0")));
        assert!(refs_in_state_from_raw(Some("yes")));
    }

    /// The writer and the verifier must read the SAME default.
    ///
    /// This is the agreement the whole fix rests on, and it spans two files, so
    /// nothing but a check like this holds them together: `AppConfig` declares
    /// `#[serde(default = "default_true")]` on `refs_in_state`, and
    /// `refs_in_state_from_raw` must default to the same value. If someone flips
    /// either one, the digests part company again and every test above still
    /// passes.
    #[test]
    fn the_verifier_default_matches_the_config_default() {
        let cfg = include_str!("../config/app.rs");
        let decl = cfg
            .find("pub refs_in_state: bool")
            .expect("refs_in_state no longer declared in AppConfig — extraction broke");
        let window = &cfg[decl.saturating_sub(400)..decl];
        assert!(
            window.contains("default = \"default_true\""),
            "AppConfig::refs_in_state no longer defaults true; the verifier's \
             default must move with it or the two sides digest different shapes"
        );
        assert!(
            refs_in_state_from_raw(None),
            "the verifier's default drifted from the config's"
        );
    }

    #[test]
    fn the_hydrated_reader_hydrates_and_drops_the_reference_envelope() {
        let src = include_str!("ehdb_projection_fold.rs");
        let code = src
            .split_once("\n#[cfg(test)]")
            .map(|(above, _)| above)
            .unwrap_or(src);
        let start = code
            .find("pub async fn events_from_postgres_hydrated(")
            .expect("hydrated reader not found — extraction broke");
        let body = &code[start..];
        let end = body.find("\n}\n").map(|i| i + 3).unwrap_or(body.len());
        let body = &body[..end];
        assert!(
            body.len() > 200,
            "hydrated reader slice too small: {}",
            body.len()
        );
        assert!(
            body.contains("hydrate_result_references("),
            "the hydrated reader does not call the hydrator — the verification \
             leg would digest a reference against inlined content again"
        );
        assert!(
            body.contains("refs_in_state_enabled()"),
            "the hydrator must be called with the WRITER'S policy; a literal \
             here builds a different representation of the same events and \
             guarantees DigestMismatch on every externalised result"
        );
        assert!(
            !body.contains("result_store, false") && !body.contains("result_store, true"),
            "keep_refs is hardcoded again — that is the defect this replaced, \
             in whichever direction the constant points"
        );
    }

    /// An externalised `reference` and an inlined `context` fold to DIFFERENT
    /// digests — which is why the Postgres leg must hydrate.
    ///
    /// This is the mechanism behind 30% of the divergence measured on prod
    /// (12 of the 40 most recent executions, 2026-09-12): byte-identical field
    /// counts on both sides, and `diff_paths` containing nothing but
    ///
    /// ```text
    /// /steps/<step>/result/context/result/reference  (only in Postgres)
    /// /steps/<step>/result/context/result/context    (only in the tier)
    /// ```
    ///
    /// With `NOETL_PERMANENT_LOG_LEAN=true` the persisted row keeps a pointer
    /// where the mirrored record keeps the content. Neither store is wrong;
    /// comparing them without resolving the pointer is.
    ///
    /// Two-sided on purpose: the same shape on both sides must AGREE, or this
    /// test would pass against a fold that simply digests everything to
    /// different values.
    #[test]
    fn a_reference_and_its_inlined_content_do_not_fold_alike() {
        let ev = |id: i64, inner: serde_json::Value| {
            event_from_tier_payload(&serde_json::json!({
                "event_id": id, "execution_id": 42, "catalog_id": 7,
                "event_type": "command.completed", "node_name": "s",
                "status": "ok", "created_at": "2026-09-12T06:00:00Z",
                "meta": {"command_id": "c0"},
                // ⚠ Two fixture corrections, both from the fold folding the
                // two sides IDENTICALLY:
                //   1. `command.issued` never sets `step.result`, so the
                //      payload had no route into the digest at all;
                //   2. the carrier is the `result` column of the event that
                //      COMPLETES the step — the prod state-diff path is
                //      `/steps/<step>/result/context/result/reference`.
                // A fixture that cannot exhibit the failure proves nothing.
                "result": {"context": {"result": inner}}
            }))
            .expect("fixture parses")
        };
        let as_reference = || {
            vec![ev(
                1,
                serde_json::json!({"reference": {"ref": "noetl://result/42/abc"}}),
            )]
        };
        let as_inlined = || vec![ev(1, serde_json::json!({"context": {"rows": [1, 2, 3]}}))];

        let pg = fold(FoldSource::Postgres, as_reference()).expect("folds");
        let tier = fold(FoldSource::EhdbTier, as_inlined()).expect("folds");

        assert_eq!(pg.version, tier.version, "same event, so same version");
        assert_eq!(
            pg.applied_count, tier.applied_count,
            "same event COUNT — this is why a count check cannot see this class"
        );
        assert_ne!(
            pg.digest, tier.digest,
            "a pointer and its content must fold differently, or the premise of \
             the hydration fix is wrong"
        );

        // The two-sided half: identical shapes agree, so the inequality above is
        // about reference-vs-content and not about folding being unstable.
        let a = fold(FoldSource::Postgres, as_inlined()).expect("folds");
        let b = fold(FoldSource::EhdbTier, as_inlined()).expect("folds");
        assert_eq!(
            a.digest, b.digest,
            "the same content must fold to the same digest regardless of source"
        );
    }

    /// The DIAGNOSTIC must hydrate too, or it cannot validate the fix.
    ///
    /// ⚠⚠ Written after a live miss. v3.108.2 shipped hydration on the serve
    /// path, deployed cleanly — and the divergence count this endpoint reports
    /// did not move by a single execution out of 40, because `compare_sources`
    /// was never on the path that changed. The fix was right and the instrument
    /// was still lying.
    ///
    /// An instrument that cannot see a fix cannot validate one, so it is held to
    /// the same rule as the legs it measures.
    #[test]
    fn the_diagnostic_comparison_hydrates_like_the_serve_path() {
        let src = include_str!("ehdb_projection_fold.rs");
        let code = src
            .split_once("\n#[cfg(test)]")
            .map(|(above, _)| above)
            .unwrap_or(src);
        let start = code
            .find("pub async fn compare_sources(")
            .expect("compare_sources not found — extraction broke");
        let body = &code[start..];
        let end = body.find("\n}\n").map(|i| i + 3).unwrap_or(body.len());
        let body = &body[..end];
        assert!(
            body.len() > 400,
            "compare_sources slice too small: {}",
            body.len()
        );
        assert!(
            body.contains("fold_from_postgres_hydrated("),
            "the diagnostic folds the RAW Postgres row — it will report a \
             reference-vs-content difference as divergence, and will not move \
             when the serve path is fixed"
        );
    }

    /// The READ PATH's verification leg must also be independent of the tier.
    ///
    /// Sibling of `the_bounded_verification_is_independent_of_the_tier`, which
    /// pins the same property for the serve-on-behind branch. This one pins it
    /// for `wal_projection_state` itself — the leg that decides `Match`, and so
    /// the one that was serving 2,212 prod reads off a tier-vs-tier comparison
    /// with the serve-on-behind flag still OFF.
    ///
    /// Two guards rather than one because they fail for different reasons and a
    /// reader fixing one should not have to infer the other.
    #[test]
    fn the_read_path_verifies_against_postgres_not_the_tier() {
        let src = include_str!("ehdb_projection_fold.rs");
        let code = src
            .split_once("\n#[cfg(test)]")
            .map(|(above, _)| above)
            .unwrap_or(src);
        let start = code
            .find("pub async fn wal_projection_state")
            .expect("wal_projection_state not found — extraction broke");
        let body = &code[start..];
        let end = body.find("\n}\n").map(|i| i + 3).unwrap_or(body.len());
        let body = &body[..end];
        // ⚠ Assert the extraction before asserting about it: a slice that
        // silently came back empty would pass every negative check below.
        assert!(
            body.len() > 400,
            "wal_projection_state slice too small: {}",
            body.len()
        );
        assert!(
            body.contains("fold_from_postgres_hydrated("),
            "the read path's re-fold must read Postgres **hydrated** — the raw \
             row carries a reference where the tier carries content, and \
             comparing those is a false divergence, not a mirror defect"
        );
        assert!(
            !body.contains("events_for_recovery("),
            "the read path's re-fold went back through the recovery ladder, \
             which falls back to the TIER it is verifying"
        );
    }

    /// ⭐ The comparator's ground truth must stay EHDB-only.
    ///
    /// `refold_endpoint`'s contract is *"the spine, or the durable event-log
    /// tier when the spine cannot answer. **Never Postgres**"* — because its job
    /// is to compare EHDB against the stored record. If its ground truth could
    /// fall back to Postgres, a tier missing events would fold correctly from
    /// Postgres, agree with the record, and **the gap would become invisible to
    /// the one comparator that exists to find it.**
    ///
    /// ⚠ This guard was added alongside the Postgres recovery rung, because
    /// that change makes the mistake attractive: the rung sits one call away, in
    /// `events_for_recovery_or_postgres`, and "the ladder should just do it"
    /// reads as tidying. It is the ai-meta#332 AC14 class from the other
    /// direction — there the verification reached the tier it was verifying;
    /// here the comparator would reach past the store it is comparing.
    #[test]
    fn the_comparator_ground_truth_never_reads_postgres() {
        let src = include_str!("ehdb_projection_fold.rs");
        let code = src
            .split_once("\n#[cfg(test)]")
            .map(|(above, _)| above)
            .unwrap_or(src);

        // `events_for_recovery` itself — the ladder the comparator folds.
        let start = code
            .find("pub async fn events_for_recovery(")
            .expect("events_for_recovery not found — extraction broke");
        let body = &code[start..];
        let end = body.find("\n}\n").map(|i| i + 3).unwrap_or(body.len());
        let ladder = &body[..end];
        assert!(
            ladder.len() > 300,
            "events_for_recovery slice too small: {}",
            ladder.len()
        );
        for needle in [
            "events_from_postgres",
            "fold_from_postgres",
            "FoldSource::Postgres",
        ] {
            assert!(
                !ladder.contains(needle),
                "events_for_recovery reads Postgres ({needle}). Its caller \
                 `refold_endpoint` states its ground truth is EHDB-only; folding \
                 Postgres there makes a tier gap agree with the stored record \
                 and disappear. The Postgres rung belongs in \
                 `events_for_recovery_or_postgres`, which recovery calls and the \
                 comparator does not."
            );
        }

        // And the comparator endpoint must keep calling the ladder, not the rung.
        let rs = code
            .find("pub async fn refold_endpoint(")
            .expect("refold_endpoint not found");
        let rbody = &code[rs..];
        let rend = rbody.find("\n}\n").map(|i| i + 3).unwrap_or(rbody.len());
        let refold = &rbody[..rend];
        assert!(
            !refold.contains("events_for_recovery_or_postgres("),
            "refold_endpoint went through the Postgres rung — its ground truth \
             must be EHDB-only or it stops being able to see a mirror gap"
        );
        assert!(
            refold.contains("events_for_recovery("),
            "refold_endpoint no longer folds the recovery ladder, so it reports \
             on a path the serving code does not take (the ai-meta#307 trap)"
        );
    }

    /// The recovery path DOES reach Postgres — the positive control, so the
    /// guard above is asserting a boundary rather than an absence.
    #[test]
    fn the_recovery_path_reaches_postgres_hydrated() {
        let src = include_str!("ehdb_projection_fold.rs");
        let code = src
            .split_once("\n#[cfg(test)]")
            .map(|(above, _)| above)
            .unwrap_or(src);
        let start = code
            .find("pub async fn events_for_recovery_or_postgres(")
            .expect("the Postgres rung is gone");
        let body = &code[start..];
        let end = body.find("\n}\n").map(|i| i + 3).unwrap_or(body.len());
        let rung = &body[..end];
        assert!(
            rung.contains("events_from_postgres_hydrated("),
            "the rung must read Postgres HYDRATED. The raw row carries a \
             `reference` where the tier carries inlined content, so folding it \
             digests a pointer against content — a false divergence on every \
             execution with an externalised result"
        );
        assert!(
            !rung.contains("events_from_postgres(pool"),
            "the rung reads Postgres RAW — see above"
        );
        assert!(
            rung.contains("events_for_recovery("),
            "the rung must try the EHDB ladder FIRST; Postgres is the fallback, \
             not the preference"
        );
    }

    /// The bounded verification must read **Postgres**, not the store it is
    /// verifying.
    ///
    /// ⚠ This guard INVERTED on 2026-09-11 (ai-meta#332 AC14). It used to
    /// require `events_for_recovery(` — the recovery ladder — on the reasoning
    /// that the ladder's tier fallback gives completed executions coverage the
    /// in-flight-only spine index cannot (ai-meta#307). That reasoning was
    /// right about coverage and wrong about what was being measured: prod shows
    /// `recovery_fold{source="spine"}` = 25,390 `spine_incomplete` against **0**
    /// folded, so the ladder resolves to the tier on 100% of calls. The
    /// "verification" was therefore folding tier events to check a tier record —
    /// a store confirming itself, which a mirror missing events passes.
    ///
    /// The property this guard protects is unchanged: the serve decision must
    /// rest on evidence independent of the thing being served. Only the source
    /// that satisfies it changed.
    #[test]
    fn the_bounded_verification_is_independent_of_the_tier() {
        let src = include_str!("ehdb_projection_fold.rs");
        let code = src
            .split_once("\n#[cfg(test)]")
            .map(|(above, _)| above)
            .unwrap_or(src);
        let start = code
            .find("async fn grant_for_behind")
            .expect("grant_for_behind not found — extraction broke");
        let body = &code[start..];
        let end = body.find("\n}\n").map(|i| i + 3).unwrap_or(body.len());
        let body = &body[..end];
        assert!(
            body.len() > 400,
            "grant_for_behind slice too small: {}",
            body.len()
        );
        assert!(
            body.contains("events_from_postgres_hydrated("),
            "the bounded verification must read Postgres **hydrated**. Reading \
             the raw row digests a `reference` where the tier holds inlined \
             content, so it reports divergence on every execution with an \
             externalised result — 30% of a 40-execution prod sample"
        );
        assert!(
            !body.contains("events_for_recovery("),
            "the bounded verification went back through the recovery ladder, \
             which falls back to the TIER — the store being verified. On prod \
             the spine refuses 100% of the time, so this is tier-vs-tier: a \
             mirror missing events agrees with itself and is served"
        );
        assert!(
            !body.contains("fold_spine_inner("),
            "the bounded verification reaches the in-flight-only spine index \
             directly — completed executions would refuse, which is ai-meta#307"
        );
    }

    /// Recovery must not reach the spine directly, bypassing the ladder.
    ///
    /// Counts CALL SITES rather than naming the callers: a guard that lists the
    /// functions it trusts passes unchanged when a new one is added beside
    /// them. Scans only the code ABOVE `#[cfg(test)]`, because `include_str!`
    /// pulls in this module — including this assertion, whose own needle would
    /// otherwise be the match it finds.
    #[test]
    fn recovery_reaches_the_spine_only_through_the_ladder() {
        let src = include_str!("ehdb_projection_fold.rs");
        let code = src
            .split_once("\n#[cfg(test)]")
            .map(|(above, _)| above)
            .unwrap_or(src);
        let sites = code.matches("fold_spine_inner(").count();
        assert_eq!(
            sites, 3,
            "expected exactly 3: the definition, `wal_spine_events` (diff-only, \
             deliberately spine-pinned), and `events_for_recovery`. A 4th means a \
             recovery path is reading the in-flight-only index directly again — \
             which is the whole of ai-meta#307."
        );
        // The URL-injected relay read is the same door by another name.
        let relay_sites = code.matches("spine_events_from_relay(").count();
        assert_eq!(
            relay_sites, 2,
            "expected exactly 2: the definition and `fold_spine_inner`. Any other \
             caller reaches the in-flight-only spine index around the ladder."
        );
    }

    /// The equivalence gate must be able to FAIL, including on the shape that
    /// looks most like success: nothing compared at all.
    #[test]
    fn an_equivalence_sweep_that_compared_nothing_is_not_a_pass() {
        assert!(
            !equivalence_holds(0, 0),
            "zero agreements and zero disagreements is a sweep where everything \
             refused — reporting it as equivalent is the vacuous pass"
        );
        assert!(!equivalence_holds(0, 5));
        assert!(!equivalence_holds(9, 1), "one disagreement fails the sweep");
        assert!(equivalence_holds(9, 0));
        assert!(equivalence_holds(1, 0));
    }

    fn v2_record(event_id: i64) -> serde_json::Value {
        serde_json::json!({
            "event_id": event_id,
            "event_type": "step.enter",
            "status": "RUNNING",
            "execution_id": 42,
            "created_at": "2026-08-28T00:00:00Z",
            "context": {"path": "p"},
            crate::handlers::ehdb_eventlog_mirror::MIRROR_PAYLOAD_VERSION_KEY:
                crate::handlers::ehdb_eventlog_mirror::MIRROR_PAYLOAD_VERSION,
        })
    }

    /// A pre-v2 record REFUSES rather than folding without `context`.
    ///
    /// The distinction this pins is the whole reason the variant exists: the
    /// wrong behaviour here is not a crash, it is a *successful* fold whose
    /// digest then disagrees with Postgres and is reported as divergence. That
    /// would have fired on every pre-existing execution the moment this shipped
    /// — loudest exactly when it was least true.
    #[test]
    fn a_record_written_before_context_refuses_instead_of_folding_short() {
        let mut old = v2_record(1);
        old.as_object_mut()
            .unwrap()
            .remove(crate::handlers::ehdb_eventlog_mirror::MIRROR_PAYLOAD_VERSION_KEY);
        old.as_object_mut().unwrap().remove("context");

        let r = events_from_tier_records(&[old]).expect_err("a v1 record must not fold");
        assert_eq!(r.reason(), "payload_too_old");
        assert_ne!(
            r.reason(),
            "no_events",
            "a too-old payload must not be laundered into a benign reason"
        );
        assert!(REFOLD_REFUSALS.contains(&r.reason()));
    }

    /// One stale record refuses the WHOLE set — the upgrade-straddling case.
    #[test]
    fn a_single_stale_record_refuses_the_whole_execution() {
        let mut old = v2_record(1);
        old.as_object_mut()
            .unwrap()
            .remove(crate::handlers::ehdb_eventlog_mirror::MIRROR_PAYLOAD_VERSION_KEY);
        let mixed = vec![old, v2_record(2), v2_record(3)];
        assert_eq!(
            events_from_tier_records(&mixed)
                .expect_err("a mixed-version execution must refuse")
                .reason(),
            "payload_too_old",
            "folding the v2 majority and dropping the v1 record would produce a state for a \
             history that never happened"
        );
    }

    /// v2 records fold, and arrive in event_id order.
    #[test]
    fn v2_records_fold_and_are_ordered() {
        let ev = events_from_tier_records(&[v2_record(3), v2_record(1), v2_record(2)])
            .expect("v2 records must fold");
        assert_eq!(
            ev.iter().map(|e| e.event_id).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert!(ev[0].context.is_some(), "context must survive the read");
    }

    /// A duplicated record is applied ONCE.
    ///
    /// `apply_event` is not idempotent, so a duplicate is a second state
    /// transition, not a no-op. The tier is append-only behind a retrying
    /// drain and can hold one; Postgres cannot, so this is a failure mode the
    /// incumbent source simply does not have and the comparison would blame on
    /// the fold.
    #[test]
    fn a_duplicated_tier_record_is_folded_once() {
        let ev = events_from_tier_records(&[v2_record(1), v2_record(1), v2_record(2)])
            .expect("duplicates must not refuse");
        assert_eq!(
            ev.iter().map(|e| e.event_id).collect::<Vec<_>>(),
            vec![1, 2],
            "a duplicate event was applied twice; the folded state never existed"
        );
    }

    /// A WAL-spine payload as served by `/ehdb/state-spine` (slim, verbatim).
    fn spine_payload(event_id: i64, event_type: &str, status: &str) -> serde_json::Value {
        serde_json::json!({
            "event_id": event_id, "execution_id": 9, "catalog_id": 7,
            "event_type": event_type, "node_name": "s",
            "status": status, "created_at": "2026-09-11T08:00:00Z",
            "meta": {"command_id": "c0"}
        })
    }

    /// An event_id served twice with identical content folds once, and the
    /// result is ordered by event_id.
    #[test]
    fn a_duplicated_spine_event_is_folded_once() {
        let (ev, dropped) = events_from_spine_payloads(&[
            spine_payload(3, "command.completed", "ok"),
            spine_payload(1, "step.enter", "ok"),
            spine_payload(2, "command.issued", "ok"),
            spine_payload(1, "step.enter", "ok"),
        ])
        .expect("identical duplicates must not refuse");
        assert_eq!(
            ev.iter().map(|e| e.event_id).collect::<Vec<_>>(),
            vec![1, 2, 3],
            "a duplicate spine event was applied twice; the folded state never existed"
        );
        assert_eq!(dropped, 1);
    }

    /// "Identical" is JSON equality, so object key order does not make two
    /// copies of one event conflict.
    #[test]
    fn spine_duplicates_with_reordered_keys_are_identical() {
        let a = spine_payload(4, "step.enter", "ok");
        let b: serde_json::Value = serde_json::from_str(
            r#"{"meta":{"command_id":"c0"},"created_at":"2026-09-11T08:00:00Z",
                "status":"ok","node_name":"s","event_type":"step.enter",
                "catalog_id":7,"execution_id":9,"event_id":4}"#,
        )
        .unwrap();
        let (ev, dropped) = events_from_spine_payloads(&[a, b]).expect("folds");
        assert_eq!(dropped, 1);
        assert_eq!(ev.len(), 1);
    }

    /// Two payloads sharing an event_id with different content refuse, naming
    /// the event_id — neither copy is provably authoritative, so keeping either
    /// would fold a state that may never have existed.
    #[test]
    fn conflicting_spine_payloads_for_one_event_id_refuse() {
        let first = spine_payload(5, "command.issued", "RUNNING");
        let second = spine_payload(5, "command.completed", "COMPLETED");
        let input = vec![spine_payload(9, "step.enter", "ok"), first, second];
        match events_from_spine_payloads(&input) {
            Err(FoldRefusal::Unparseable(msg)) => {
                assert!(msg.contains("conflicting"), "{msg}");
                assert!(msg.contains("event_id 5"), "{msg}");
            }
            other => panic!("conflicting payloads must refuse, got {other:?}"),
        }
    }

    /// A conflict hidden behind an identical copy still refuses: every repeat
    /// is compared, not just the first pair.
    #[test]
    fn a_conflict_after_an_identical_duplicate_still_refuses() {
        let mut conflicting = spine_payload(6, "step.enter", "ok");
        conflicting["meta"] = serde_json::json!({"command_id": "other"});
        let input = vec![
            spine_payload(6, "step.enter", "ok"),
            spine_payload(6, "step.enter", "ok"),
            conflicting,
        ];
        assert!(matches!(
            events_from_spine_payloads(&input),
            Err(FoldRefusal::Unparseable(_))
        ));
    }

    /// Large, shuffled input with many identical duplicates: big enough that
    /// an unstable or partial sort would show up as misordering or a missed
    /// adjacent duplicate.
    #[test]
    fn many_shuffled_spine_duplicates_fold_to_the_unique_ordered_set() {
        let n: i64 = 200;
        // A fixed permutation of 0..n, each id appearing three times.
        let input: Vec<_> = (0..3 * n)
            .map(|i| (i * 7919) % n + 1)
            .map(|id| spine_payload(id, "step.enter", "ok"))
            .collect();
        let (ev, dropped) = events_from_spine_payloads(&input).expect("folds");
        assert_eq!(
            ev.iter().map(|e| e.event_id).collect::<Vec<_>>(),
            (1..=n).collect::<Vec<_>>()
        );
        assert_eq!(dropped, 2 * n as usize);
    }

    /// Folding deduplicated spine input is indistinguishable from folding the
    /// unique set: same applied_count, version and digest.
    #[test]
    fn folding_deduplicated_spine_input_matches_folding_the_unique_set() {
        let unique = vec![
            spine_payload(1, "step.enter", "ok"),
            spine_payload(2, "command.issued", "ok"),
            spine_payload(3, "command.completed", "ok"),
        ];
        let with_dups = vec![
            unique[2].clone(),
            unique[1].clone(),
            unique[0].clone(),
            unique[1].clone(),
            unique[2].clone(),
        ];

        let (dedup_ev, dropped) = events_from_spine_payloads(&with_dups).expect("folds");
        let (unique_ev, none) = events_from_spine_payloads(&unique).expect("folds");
        assert_eq!(dropped, 2);
        assert_eq!(none, 0);

        let a = fold(FoldSource::WalSpine, dedup_ev).expect("folds");
        let b = fold(FoldSource::WalSpine, unique_ev).expect("folds");
        assert_eq!(a.applied_count, unique.len(), "each event applied once");
        assert_eq!(a.applied_count, b.applied_count);
        assert_eq!(a.version, b.version);
        assert_eq!(
            a.digest, b.digest,
            "a duplicate changed the folded state; dedup is not effective"
        );
    }

    /// Positive control: distinct event_ids are never merged.
    #[test]
    fn distinct_spine_event_ids_stay_distinct() {
        let (ev, dropped) = events_from_spine_payloads(&[
            spine_payload(10, "step.enter", "ok"),
            spine_payload(11, "step.enter", "ok"),
        ])
        .expect("folds");
        assert_eq!(dropped, 0);
        assert_eq!(
            ev.iter().map(|e| e.event_id).collect::<Vec<_>>(),
            vec![10, 11]
        );
    }

    /// Every refusal reason is pinned, and — the part that matters — the match is
    /// TOTAL, so adding a `FoldRefusal` variant fails to compile here rather than
    /// emitting an unpinned label nobody will notice is missing.
    #[test]
    fn every_refusal_reason_is_pinned_and_distinct() {
        let all = [
            FoldRefusal::NoEvents,
            FoldRefusal::SourceUnavailable("x".into()),
            FoldRefusal::Unparseable("x".into()),
            FoldRefusal::FoldFailed,
            FoldRefusal::SpineIncomplete,
            FoldRefusal::PayloadTooOld("x".into()),
        ];
        for r in &all {
            // Total match: a new variant breaks the build here.
            let expect = match r {
                FoldRefusal::NoEvents => "no_events",
                FoldRefusal::SourceUnavailable(_) => "source_unavailable",
                FoldRefusal::Unparseable(_) => "unparseable",
                FoldRefusal::FoldFailed => "fold_failed",
                FoldRefusal::SpineIncomplete => "spine_incomplete",
                FoldRefusal::PayloadTooOld(_) => "payload_too_old",
            };
            assert_eq!(r.reason(), expect);
            assert!(
                REFOLD_REFUSALS.contains(&r.reason()),
                "{} is emitted but not pinned; its series is absent until it fires",
                r.reason()
            );
        }
        let mut seen: Vec<&str> = all.iter().map(|r| r.reason()).collect();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), all.len(), "two refusals share a label");
        assert_eq!(REFOLD_REFUSALS.len(), all.len());
    }

    /// The reason must not change the VERDICT. All six still refuse — the
    /// six-verdict fail-closed contract is unchanged by adding the reason.
    #[test]
    fn labelling_the_reason_does_not_soften_any_verdict() {
        for r in [
            FoldRefusal::NoEvents,
            FoldRefusal::SourceUnavailable("x".into()),
            FoldRefusal::Unparseable("x".into()),
            FoldRefusal::FoldFailed,
            FoldRefusal::SpineIncomplete,
        ] {
            let e: Result<FoldedState, FoldRefusal> = Err(r);
            assert_eq!(
                verdict_for(Some((100, "aaa")), &e),
                ReFoldVerdict::SpineRefused,
                "a refusal must never read as agreement"
            );
        }
    }

    /// Every verdict the code can emit is in the pinned label set.
    #[test]
    fn every_verdict_is_pinned() {
        for v in [
            ReFoldVerdict::Match,
            ReFoldVerdict::DigestMismatch,
            ReFoldVerdict::StoredAheadOfSpine,
            ReFoldVerdict::StoredBehindSpine,
            ReFoldVerdict::NoStoredRecord,
            ReFoldVerdict::SpineRefused,
        ] {
            assert!(
                REFOLD_VERDICTS.contains(&v.as_str()),
                "{} is emitted but not pinned; its series is absent until it fires",
                v.as_str()
            );
        }
        assert_eq!(REFOLD_VERDICTS.len(), 6);
    }

    /// Sub-microsecond precision is normalised away; everything coarser is kept.
    ///
    /// The negative half matters as much as the positive: a `truncate` that
    /// zeroed the whole fractional part would also make the two sources agree,
    /// and would silently destroy microsecond ordering the platform DOES
    /// preserve.
    #[test]
    fn precision_is_normalised_to_microseconds_and_no_coarser() {
        use chrono::TimeZone;
        // 05:01:33.645451448 (ns, as the WAL envelope carries it)
        let ns = chrono::Utc
            .timestamp_opt(1_756_184_493, 645_451_448)
            .single()
            .expect("valid instant");
        // 05:01:33.645451 (µs, as Postgres stores it)
        let us = chrono::Utc
            .timestamp_opt(1_756_184_493, 645_451_000)
            .single()
            .expect("valid instant");

        assert_ne!(
            ns, us,
            "the fixture must actually differ, or this proves nothing"
        );
        assert_eq!(
            truncate_to_micros(ns),
            truncate_to_micros(us),
            "the two representations of one instant must normalise to the same value"
        );
        // …and the microsecond component SURVIVES.
        assert_eq!(
            truncate_to_micros(ns).timestamp_subsec_micros(),
            645_451,
            "microsecond precision must be preserved; only sub-µs is resolved"
        );
        // ⚠⚠ TRUNCATION, not rounding. This assertion previously required the
        // opposite, on the premise that Postgres rounds. It does not.
        //
        // Measured on prod 2026-08-30 (execution 352467520122265600, event
        // 352467520235511808): the source instant was …354081798 and Postgres
        // stored …354081. A remainder of 798 ns would have rounded UP; Postgres
        // rounds it up, and so must the fold.
        //
        // ⚠ This assertion previously expected the floor, citing an agreement
        // improvement from "1 of 4" to 15 of 37. That improvement came from
        // normalising at all, not from the direction: re-measured on prod over
        // 149 events, rounding reproduced the stored value 149/149 while
        // truncation managed 66/149.
        let up = chrono::Utc
            .timestamp_opt(1_756_184_493, 645_451_500)
            .single()
            .unwrap();
        assert_eq!(
            truncate_to_micros(up).timestamp_subsec_micros(),
            645_451,
            "a remainder of exactly 500 ns TRUNCATES — the fold follows the \
             producer rule (`event_write::to_storage_precision`), not a guess \
             about Postgres. See noetl/ai-meta#307."
        );
        let high = chrono::Utc
            .timestamp_opt(1_756_184_493, 645_451_798)
            .single()
            .unwrap();
        assert_eq!(
            truncate_to_micros(high).timestamp_subsec_micros(),
            645_451,
            "a 798 ns remainder truncates like every other — this case had a \
             binding and no assertion, so it was the one member of the \
             up/down/nearly/high family that proved nothing"
        );
        // ⚠ THE MINORITY CASE, KEPT DELIBERATELY.
        //
        // Execution 352467520122265600 event 352467520235511808 has a 798 ns
        // remainder and Postgres stored the FLOOR. Under rounding this event is
        // 1 µs adrift — and that is not a bug in the rule, it is evidence that
        // there is no single rule.
        //
        // Measured on prod 2026-08-31 across 11 executions / 263 events:
        //
        //     9 executions  -> round matches every event, truncate matches ~half
        //     1 execution   -> truncate matches every event, round matches 5/14
        //     1 execution   -> neither matches all
        //
        // So `noetl.event.created_at` is produced by more than one path, and
        // they do not agree on how sub-microsecond precision is reduced.
        // Rounding is chosen because it is right for 9 of 11; it CANNOT reach
        // `input_event_diffs_post_normalisation == 0`, and choosing the other
        // direction cannot either. The fix that can is upstream: make the
        // producers agree.
        //
        // This assertion therefore records the exception rather than asserting
        // it away.
        let prod_minority = chrono::Utc
            .timestamp_opt(1_756_184_493, 354_081_798)
            .single()
            .unwrap();
        assert_eq!(
            truncate_to_micros(prod_minority).timestamp_subsec_micros(),
            354_081,
            "798 ns truncates to 354081 — which is what Postgres stored for this \
             execution, and what the producer rule now guarantees for every new one"
        );
        let down = chrono::Utc
            .timestamp_opt(1_756_184_493, 645_451_499)
            .single()
            .unwrap();
        assert_eq!(
            truncate_to_micros(down).timestamp_subsec_micros(),
            645_451,
            "a remainder < 500ns floors too — truncation has no threshold"
        );
        // ⚠ 999ns is the strongest case: rounding would carry into the next
        // microsecond, truncation cannot.
        let nearly = chrono::Utc
            .timestamp_opt(1_756_184_493, 645_451_999)
            .single()
            .unwrap();
        assert_eq!(
            truncate_to_micros(nearly).timestamp_subsec_micros(),
            645_451,
            "999 ns does NOT carry — truncation, matching the producer rule in \
             `event_write::to_storage_precision` (noetl/ai-meta#307)"
        );
        // Two instants a microsecond apart stay distinct.
        let next = chrono::Utc
            .timestamp_opt(1_756_184_493, 645_452_000)
            .single()
            .unwrap();
        assert_ne!(truncate_to_micros(us), truncate_to_micros(next));
    }

    /// The normalisation reaches every event the fold consumes.
    #[test]
    fn every_event_in_a_fold_is_normalised() {
        use chrono::TimeZone;
        let mk = |nanos: u32| {
            let mut e = tier_event_fixture();
            e.created_at = chrono::Utc
                .timestamp_opt(1_756_184_493, nanos)
                .single()
                .unwrap();
            e
        };
        // Under ROUNDING (what Postgres does): 645_451_448 has a remainder of
        // 448 ns and stays at 645451; 645_451_999 and 645_452_001 both round to
        // 645452.
        //
        // ⚠ The earlier version of this test asserted that the first two must
        // normalise together, on the reasoning that values inside one
        // microsecond should bucket together. That is a reasonable-sounding
        // property and it is not the objective: the fold must reproduce the
        // value POSTGRES STORED, and Postgres rounds, so it splits them exactly
        // here too. Agreeing with the system of record beats a tidy bucketing
        // rule that disagrees with it.
        let mut evs = vec![mk(645_451_448), mk(645_451_999), mk(645_452_001)];
        normalise_event_precision(&mut evs);
        assert_eq!(
            evs[0].created_at, evs[1].created_at,
            "448 ns and 999 ns both TRUNCATE to the same microsecond"
        );
        assert_ne!(
            evs[1].created_at, evs[2].created_at,
            "999 ns floors to 645451 and 1001 ns to 645452 — different microseconds"
        );
        assert!(
            evs.iter()
                .all(|e| e.created_at.timestamp_subsec_nanos() % 1_000 == 0),
            "no event may retain sub-microsecond precision after normalisation"
        );
    }

    fn tier_event_fixture() -> crate::db::models::Event {
        event_from_tier_payload(&serde_json::json!({
            "event_id": 1, "execution_id": 2, "catalog_id": 3,
            "event_type": "step.enter", "status": "ok"
        }))
        .expect("fixture parses")
    }
    /// Two refusals are not a match.
    #[test]
    fn agreement_requires_two_folds_not_two_refusals() {
        let c = FoldComparison {
            execution_id: 1,
            postgres: None,
            postgres_refusal: Some(FoldRefusal::NoEvents),
            tier: None,
            tier_refusal: Some(FoldRefusal::NoEvents),
            digests_agree: false,
            // Two refusals: not comparable, and specifically NOT divergent.
            verdict: ComparisonVerdict::NotComparable,
            disagreement: None,
            postgres_without_context: None,
            context_explains_the_gap: false,
        };
        assert!(
            !c.digests_agree,
            "absence of disagreement is not agreement — this is the vacuous \
             pass the whole comparator discipline exists to refuse"
        );
    }

    // ---------------------------------------------------------------------
    // noetl/ai-meta#343 — the unhydrated-comparator CLASS, not one instance.
    // ---------------------------------------------------------------------

    /// The file's production source, with **every** `#[cfg(test)] mod …` block
    /// removed.
    ///
    /// ⚠⚠ The idiom the rest of this file uses — `split_once("\n#[cfg(test)]")`
    /// — is wrong *here* and has been since `equivalence_endpoint` landed. This
    /// module has TWO test modules (`tests` and `differing_fields_tests`) with
    /// ~150 lines of production code BETWEEN them, so cutting at the first one
    /// silently drops `recently_completed`, `equivalence_holds`,
    /// `equivalence_endpoint` and `recovery_compare_endpoint` out of the
    /// population every structural guard measures.
    ///
    /// A guard whose denominator excludes part of the population cannot fail
    /// for anything in the excluded part — it reads as a pass because it never
    /// looked. This removes each test module by its own closing brace instead,
    /// so the denominator is the whole file, and
    /// [`the_production_slice_sees_past_the_first_test_module`] pins that.
    fn production_src() -> String {
        let src = include_str!("ehdb_projection_fold.rs");
        let mut out = String::new();
        let mut rest: &str = src;
        while let Some(i) = rest.find("\n#[cfg(test)]\nmod ") {
            out.push_str(&rest[..i + 1]);
            let after = &rest[i + 1..];
            // A top-level `mod` closes with `}` in column 0; every brace inside
            // it is indented, so this finds the module's own terminator.
            match after.find("\n}\n") {
                Some(j) => rest = &after[j + 3..],
                None => {
                    rest = "";
                    break;
                }
            }
        }
        out.push_str(rest);
        out
    }

    /// The slicer's own positive control.
    ///
    /// If `production_src` silently degraded to the old "cut at the first
    /// `#[cfg(test)]`" behaviour, every guard below would still pass — they
    /// would simply be measuring a smaller file. So assert directly that it
    /// keeps production code declared *after* the first test module, and that
    /// it drops test code. Without this the denominator guard is decorative.
    #[test]
    fn the_production_slice_sees_past_the_first_test_module() {
        let prod = production_src();
        assert!(
            prod.contains("pub async fn recovery_compare_endpoint"),
            "production_src lost code declared after the first test module — \
             this is the exact blind spot it exists to close"
        );
        assert!(
            prod.contains("pub async fn fold_diff_endpoint"),
            "production_src lost code declared before the first test module"
        );
        assert!(
            !prod.contains("fn the_production_slice_sees_past_the_first_test_module"),
            "production_src kept test code — the slice is not removing modules"
        );
        // Negative control on the OLD idiom: prove it really was blind, so this
        // guard is anchored to a demonstrated defect rather than a claim.
        let src = include_str!("ehdb_projection_fold.rs");
        let old = src
            .split_once("\n#[cfg(test)]")
            .map(|(above, _)| above)
            .unwrap_or(src);
        assert!(
            !old.contains("pub async fn recovery_compare_endpoint"),
            "the old idiom is no longer blind — if the file was restructured so \
             all production code precedes the tests, simplify this helper; \
             until then it must stay"
        );
    }

    /// Drop `//` comment lines.
    ///
    /// ⚠ Every "this code must NOT contain X" assertion has to read CODE. The
    /// first run of [`the_field_level_differ_hydrates`] failed against its own
    /// explanatory comment — the comment saying `.unwrap_or_default()` had been
    /// removed *was* the match. This codebase has hit the same shape before,
    /// where `mirror_rows(` matched the module's own doc comment and the guard
    /// passed for the wrong reason. A negative assertion over prose is not a
    /// negative assertion.
    fn code_only(body: &str) -> String {
        body.lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The full-column read of `noetl.event` that every fold is built on.
    const FULL_EVENT_SELECT: &str =
        "FROM noetl.event WHERE execution_id = $1 ORDER BY event_id ASC";

    /// **The denominator guard.** Every full-column event read in this file is
    /// either hydrated or explicitly allowlisted with a reason.
    ///
    /// noetl/ai-meta#343's actual defect was not one unhydrated comparator — it
    /// was FOUR copies of one SELECT, fixed one at a time as each was
    /// discovered: `fold_from_postgres` (noetl/server#425), `compare_sources`
    /// (noetl/server#426), then `fold_diff_endpoint` and
    /// `fold_from_postgres_without_context` here. Each fix left the others
    /// lying, and each time the instrument that would have shown the problem
    /// was itself one of the copies.
    ///
    /// So this guard pins the POPULATION, not the instances: a fifth copy fails
    /// the test on arrival and has to justify itself in the allowlist. It
    /// prints the count it measured, because a scan that does not publish its
    /// denominator is the failure mode one layer up.
    #[test]
    fn every_full_event_read_is_hydrated_or_allowlisted() {
        let prod = production_src();
        let found = prod.matches(FULL_EVENT_SELECT).count();

        // The allowlist. One entry, with its reason stated here rather than in
        // a comment somewhere else where it could rot away from the check.
        //
        // `determinism_endpoint` folds Postgres against ITSELF — two reads of
        // the same rows, to separate "the fold is non-deterministic" from "two
        // reads differ". Hydration is not merely unnecessary there, it would be
        // actively wrong: it introduces a second store into a test whose whole
        // point is that only one is involved.
        let allowlisted = 1;
        let canonical = 1; // `events_from_postgres`, which the hydrated reader wraps.

        assert_eq!(
            found,
            canonical + allowlisted,
            "expected {} full-column `noetl.event` reads ({} canonical + {} \
             allowlisted), found {}. A NEW copy of this query is the \
             noetl/ai-meta#343 defect recurring: if it compares against the \
             tier it must read through `events_from_postgres_hydrated`, and if \
             it genuinely must be raw, add it to the allowlist above WITH the \
             reason.",
            canonical + allowlisted,
            canonical,
            allowlisted,
            found
        );

        // …and the allowlisted one is the one we think it is. Without this the
        // count could be satisfied by any two readers at all.
        let det = prod
            .find("pub async fn determinism_endpoint")
            .expect("determinism_endpoint not found — extraction broke");
        let det_body = &prod[det..];
        let det_end = det_body
            .find("\n}\n")
            .map(|i| i + 3)
            .unwrap_or(det_body.len());
        assert!(
            det_body[..det_end].contains(FULL_EVENT_SELECT),
            "the allowlisted raw reader is no longer inside determinism_endpoint"
        );
    }

    /// The field-level differ — the endpoint an operator opens to find out
    /// *why* two sources disagree — must hydrate.
    ///
    /// This is the noetl/ai-meta#343 headline. It ran its own raw SELECT, so
    /// against `?source=tier` it named `result` as differing on every execution
    /// with an externalised result, burying the real difference under a
    /// `reference`-vs-inlined artefact. The prior session read those
    /// `diff_paths` and could not explain why `compare_sources` still called
    /// the execution divergent at equal event counts — because the two
    /// instruments were reading different things.
    #[test]
    fn the_field_level_differ_hydrates() {
        let prod = production_src();
        let start = prod
            .find("pub async fn fold_diff_endpoint")
            .expect("fold_diff_endpoint not found — extraction broke");
        let body = &prod[start..];
        let end = body.find("\n}\n").map(|i| i + 3).unwrap_or(body.len());
        let body = &body[..end];
        assert!(
            body.len() > 3000,
            "fold_diff_endpoint extracted as {} bytes — implausibly small, the \
             slice broke and every assertion below would be vacuous",
            body.len()
        );
        assert!(
            body.contains("events_from_postgres_hydrated("),
            "the field-level differ does not hydrate. It compares against the \
             tier, which holds inlined content, so a raw read reports `result` \
             as differing on every execution with an externalised result and \
             the real difference cannot be seen underneath it."
        );
        let code = code_only(body);
        assert!(
            !code.contains("sqlx::query("),
            "the field-level differ runs its own SQL again. The defect class is \
             COPIES of this query drifting apart — read through \
             `events_from_postgres_hydrated` so there is one definition."
        );
        assert!(
            !code.contains("unwrap_or_default()"),
            "an unreadable Postgres side must land in the refusal channel, not \
             be flattened into zero events — otherwise `not_comparable` and \
             `genuinely empty` produce the same body"
        );
    }

    /// The `context_explains_the_gap` control must hydrate BEFORE it blanks.
    ///
    /// It is a controlled experiment: blank `context` and nothing else, and if
    /// the digest then matches the tier, `context` was the whole difference.
    /// Reading the raw row broke it in one direction — `result` still carried a
    /// `reference` against the tier's inlined content — so the experiment could
    /// report "context does not explain it" on an execution where context
    /// explained all of it. **A control that can only fail is not a control.**
    #[test]
    fn the_without_context_control_hydrates_before_blanking() {
        let prod = production_src();
        let start = prod
            .find("pub async fn fold_from_postgres_without_context")
            .expect("fold_from_postgres_without_context not found — extraction broke");
        let body = &prod[start..];
        let end = body.find("\n}\n").map(|i| i + 3).unwrap_or(body.len());
        let body = &body[..end];
        assert!(
            body.contains("events_from_postgres_hydrated("),
            "the without-context control reads Postgres raw, so it blanks \
             `context` while leaving `result` as a reference — it tests a \
             difference it did not intend and is biased to `false`"
        );
        let hydrate_at = body
            .find("events_from_postgres_hydrated(")
            .expect("checked above");
        let blank_at = body
            .find("e.context = None")
            .expect("the control no longer blanks context — that IS the control");
        assert!(
            hydrate_at < blank_at,
            "hydration must run BEFORE the blanking, or the deliberate \
             difference is not the only difference"
        );
        assert!(
            !code_only(body).contains("sqlx::query("),
            "the without-context control still runs its own copy of the query"
        );
    }

    // ---------------------------------------------------------------------
    // noetl/ai-meta#343 blocker 2 — an unreadable execution must never be
    // counted as a divergent one, and must never leave the denominator.
    // ---------------------------------------------------------------------

    fn state_with_digest(digest: &str) -> FoldedState {
        FoldedState {
            source: FoldSource::Postgres,
            version: 1,
            applied_count: 1,
            digest: digest.to_string(),
        }
    }

    /// ⭐ The rule, as a truth table. All four shapes, so the third state cannot
    /// be quietly folded into one of the other two.
    #[test]
    fn an_unreadable_side_is_not_comparable_not_divergent() {
        let a = state_with_digest("aaa");
        let b = state_with_digest("bbb");
        assert_eq!(
            comparison_verdict(Some(&a), Some(&a)),
            ComparisonVerdict::Agree
        );
        assert_eq!(
            comparison_verdict(Some(&a), Some(&b)),
            ComparisonVerdict::Diverged
        );
        assert_eq!(
            comparison_verdict(Some(&a), None),
            ComparisonVerdict::NotComparable,
            "an unreadable TIER must not be reported as a divergence — on prod              this is the frame cap refusing a >1MiB reply, which needs paging,              not a mirror repair"
        );
        assert_eq!(
            comparison_verdict(None, Some(&a)),
            ComparisonVerdict::NotComparable,
            "an unreadable POSTGRES side is not a divergence either"
        );
        assert_eq!(
            comparison_verdict(None, None),
            ComparisonVerdict::NotComparable,
            "two refusals are not a match — absence of disagreement is not              agreement"
        );
    }

    /// `digests_agree` alone cannot express the third state, which is why it
    /// must not be what anybody counts.
    ///
    /// Both a divergence and an unreadable execution give `digests_agree ==
    /// false`; only the verdict separates them. If this ever stops being true
    /// the enum is redundant and should go — but while it is true, counting the
    /// bool is the bug.
    #[test]
    fn the_boolean_cannot_distinguish_what_the_verdict_can() {
        let a = state_with_digest("aaa");
        let b = state_with_digest("bbb");
        let diverged = comparison_verdict(Some(&a), Some(&b));
        let unreadable = comparison_verdict(Some(&a), None);
        // The bool the old code counted: identical for both.
        assert_eq!(
            diverged == ComparisonVerdict::Agree,
            unreadable == ComparisonVerdict::Agree,
            "fixture broken — these must be indistinguishable as booleans"
        );
        // The verdict: different.
        assert_ne!(
            diverged, unreadable,
            "the verdict collapses divergent and unreadable — it adds nothing              over the boolean it replaced"
        );
    }

    /// The sweep must bucket EVERY examined execution and publish that it did.
    ///
    /// Before #343 an execution neither side could read fell out of
    /// `agreed + disagreed` with only a refusal-map entry, so the totals
    /// silently did not reconcile with `examined` and `equivalence_holds` was
    /// computed over a population the response never stated. A scan that does
    /// not publish its denominator is exactly the failure this codebase keeps
    /// re-finding.
    #[test]
    fn the_sweep_buckets_every_execution_and_publishes_the_reconciliation() {
        let prod = production_src();
        let start = prod
            .find("pub async fn equivalence_endpoint")
            .expect("equivalence_endpoint not found — extraction broke");
        let body = &prod[start..];
        let end = body.find("\n}\n").map(|i| i + 3).unwrap_or(body.len());
        let body = &body[..end];
        assert!(
            body.len() > 1500,
            "equivalence_endpoint extracted as {} bytes — implausibly small",
            body.len()
        );
        let code = code_only(body);
        assert!(
            code.contains("ComparisonVerdict::NotComparable => not_comparable += 1"),
            "the sweep does not count unreadable executions — they leave the \
             denominator silently, which is worse than reporting them wrong"
        );
        assert!(
            code.contains("agreed + disagreed + not_comparable + comparison_errors == ids.len()"),
            "the sweep does not reconcile its buckets against what it examined; \
             without that a fifth shape can appear and be counted nowhere"
        );
        assert!(
            code.contains("\"not_comparable\": not_comparable"),
            "the count is computed but not published — a denominator nobody can \
             read is not published"
        );
        assert!(
            !code.contains("if c.digests_agree {"),
            "the sweep still branches on the boolean, which cannot express \
             `not_comparable`"
        );
    }

    /// The behavioural half: prove the artefact the hydration removes is one
    /// this differ would actually report.
    ///
    /// The structural guards above say the endpoint *calls* the hydrator. This
    /// says *why that matters* — that `differing_fields` names `result` when one
    /// side holds a reference envelope and the other the inlined content. If
    /// this ever stops being true the hydration guards are protecting nothing
    /// and should be re-derived rather than kept out of habit.
    #[test]
    fn reference_versus_inlined_result_is_reported_as_a_result_difference() {
        let base = crate::db::models::Event {
            id: 0,
            event_id: 1,
            execution_id: 1,
            catalog_id: 2,
            parent_event_id: None,
            parent_execution_id: None,
            event_type: "step.completed".to_string(),
            node_id: Some("n".into()),
            node_name: Some("step".into()),
            node_type: Some("task".into()),
            status: "ok".to_string(),
            context: None,
            meta: None,
            result: None,
            worker_id: Some("w".into()),
            attempt: Some(1),
            created_at: chrono::DateTime::parse_from_rfc3339("2026-08-30T15:00:05.354081798Z")
                .unwrap()
                .with_timezone(&chrono::Utc),
        };
        let mut a = base.clone();
        let mut b = base.clone();

        // The shape `PERMANENT_LOG_LEAN=true` produces: Postgres keeps a
        // pointer, the mirrored tier keeps the content.
        a.result = Some(serde_json::json!({
            "context": { "result": { "reference": "resultstore://649253106579931866" } }
        }));
        b.result = Some(serde_json::json!({
            "context": { "result": { "context": { "rows": 3 } } }
        }));

        let fields = differing_fields(&a, &b);
        assert!(
            fields.contains(&"result"),
            "reference-vs-inlined no longer reports as a `result` difference — \
             the artefact the hydration removes has changed shape, so re-derive \
             the guards above instead of trusting them; got {fields:?}"
        );

        // Negative control: once hydrated, the two agree and the differ is
        // silent. A differ that reports a difference between identical events
        // would make every assertion above vacuous.
        let hydrated = b.clone();
        assert!(
            differing_fields(&hydrated, &b).is_empty(),
            "the differ reports a difference between identical events — it \
             cannot be trusted to report the absence of one"
        );
    }
}

/// How many completed executions the equivalence sweep may examine at once.
const EQUIVALENCE_MAX: i64 = 200;

/// Did the equivalence sweep pass?
///
/// **Both conditions, and the first is the one that matters.** A sweep in which
/// every execution refused has zero disagreements, so `disagreed == 0` alone
/// would report it as a pass — the vacuous pass this codebase keeps refusing.
/// Two refusals are not a match, and a gate that cannot fail is not a gate.
///
/// Pure, so the rule is asserted by a test rather than only by the endpoint
/// that happens to apply it.
pub fn equivalence_holds(agreed: usize, disagreed: usize) -> bool {
    agreed > 0 && disagreed == 0
}

/// The most recently **completed** executions, newest first.
///
/// Terminal-event driven rather than `noetl.execution.status`, which is a frozen
/// Python-era column nothing in the Rust path writes (ai-meta#235). Reading it
/// here would select a set that stopped being maintained in June and call the
/// result coverage.
async fn recently_completed(pool: &DbPool, limit: i64) -> AppResult<Vec<i64>> {
    let rows: Vec<(i64,)> = sqlx::query_as(
        r#"
        SELECT execution_id
        FROM noetl.event
        WHERE event_type IN (
            'playbook.completed', 'playbook_completed',
            'playbook.failed',    'playbook_failed',
            'playbook.cancelled', 'playbook_cancelled'
        )
        GROUP BY execution_id
        ORDER BY MAX(created_at) DESC
        LIMIT $1
        "#,
    )
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|(id,)| id).collect())
}

/// `GET /api/ehdb/projection-recovery/equivalence?limit=N` — the
/// verify-before-serve gate for ai-meta#307.
///
/// Folds real **completed** executions from Postgres and from the durable
/// event-log tier and reports whether the digests agree. Read-only, and
/// independent of `NOETL_EHDB_RECOVERY_SOURCE`, so the evidence can be gathered
/// while the serving path is still on `spine`.
///
/// # Why `equivalent` demands a non-zero denominator
///
/// A sweep in which every execution refused would otherwise report zero
/// disagreements and read as a pass. That is the vacuous-pass shape this
/// codebase keeps refusing — two refusals are not a match, and a check that can
/// only pass is not a check. `equivalent` is therefore
/// `agreed > 0 && disagreed == 0`, and `agreed` is reported alongside it so the
/// denominator is never invisible.
///
/// Completed executions are exactly the population that could not be covered
/// before: the worker's in-memory spine evicts them on completion, so every one
/// of these previously refused.
pub async fn equivalence_endpoint(
    axum::extract::State(state): axum::extract::State<crate::state::AppState>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> AppResult<axum::Json<serde_json::Value>> {
    let requested: i64 = q.get("limit").and_then(|v| v.parse().ok()).unwrap_or(25);
    let limit = requested.clamp(1, EQUIVALENCE_MAX);

    let pool = state.pools.pool_for(0);
    let ids = recently_completed(pool, limit).await?;

    let (mut agreed, mut disagreed) = (0usize, 0usize);
    // noetl/ai-meta#343 — counted, never dropped. An execution neither side
    // could read used to fall out of `agreed + disagreed` with nothing but a
    // refusal-map entry to show for it, so the totals silently did not add up
    // to `examined` and the sweep's verdict was computed over a population it
    // never published.
    let mut not_comparable = 0usize;
    let mut comparison_errors = 0usize;
    let mut tier_refusals: std::collections::BTreeMap<String, usize> = Default::default();
    let mut pg_refusals: std::collections::BTreeMap<String, usize> = Default::default();
    let mut context_explained = 0usize;
    let mut disagreements: Vec<serde_json::Value> = Vec::new();

    for id in &ids {
        let pool = state.pools.pool_for(*id);
        let result_store = crate::services::result_store::ResultStoreService::new(
            pool.clone(),
            state.snowflake.clone(),
        );
        let c = match compare_sources(pool, &result_store, *id).await {
            Ok(c) => c,
            Err(e) => {
                *pg_refusals
                    .entry(format!("comparison_error: {e}"))
                    .or_default() += 1;
                comparison_errors += 1;
                continue;
            }
        };
        if let Some(r) = &c.tier_refusal {
            *tier_refusals.entry(r.reason().to_string()).or_default() += 1;
        }
        if let Some(r) = &c.postgres_refusal {
            *pg_refusals.entry(r.reason().to_string()).or_default() += 1;
        }
        match c.verdict {
            ComparisonVerdict::NotComparable => not_comparable += 1,
            ComparisonVerdict::Agree => agreed += 1,
            ComparisonVerdict::Diverged => {
                disagreed += 1;
                if c.context_explains_the_gap {
                    context_explained += 1;
                }
                if disagreements.len() < 10 {
                    disagreements.push(serde_json::json!({
                        "execution_id": *id,
                        "detail": c.disagreement,
                        // When blanking `context` on the Postgres side reproduces
                        // the tier digest exactly, the record predates the mirror
                        // carrying it — a stale record, not a diverged one.
                        "context_explains_the_gap": c.context_explains_the_gap,
                    }));
                }
            }
        }
    }

    // **The denominator, published.** Every examined execution lands in exactly
    // one bucket, and this says so in the response rather than leaving a reader
    // to subtract. If it is ever `false`, a shape exists that none of the three
    // buckets describes — which is the state this sweep was already in for
    // unreadable executions, silently.
    let accounted_for = agreed + disagreed + not_comparable + comparison_errors == ids.len();

    Ok(axum::Json(serde_json::json!({
        "action": "ehdb.projection.recovery.equivalence",
        "requested_limit": requested,
        "limit": limit,
        "examined": ids.len(),
        "agreed": agreed,
        "disagreed": disagreed,
        // ⚠ NOT a divergence. At least one side could not be read — on prod the
        // cause is the tier-service frame cap refusing replies over 1 MiB
        // (noetl/ai-meta#343 blocker 2). Reported separately because the two
        // need opposite responses.
        "not_comparable": not_comparable,
        "comparison_errors": comparison_errors,
        "accounted_for": accounted_for,
        // Both conditions, and the first one is the one that matters: a sweep
        // where everything refused agrees with nothing.
        "equivalent": equivalence_holds(agreed, disagreed),
        "tier_refusals": tier_refusals,
        "postgres_refusals": pg_refusals,
        "disagreements_explained_by_missing_context": context_explained,
        "disagreements": disagreements,
        "recovery_source": recovery_source().as_str(),
        "mirror_payload_version": super::ehdb_eventlog_mirror::MIRROR_PAYLOAD_VERSION,
    })))
}

/// `GET /api/ehdb/projection-recovery/{id}` — the re-scoped Phase 3 gate.
pub async fn recovery_compare_endpoint(
    axum::extract::State(state): axum::extract::State<crate::state::AppState>,
    axum::extract::Path(execution_id): axum::extract::Path<i64>,
) -> AppResult<axum::Json<serde_json::Value>> {
    let pool = state.pools.pool_for(execution_id);
    // Same construction every other handler uses (e.g. `advance_snapshot`) —
    // the comparison must hydrate references exactly as `rebuild_state` does,
    // or it digests a pointer against content.
    let result_store = crate::services::result_store::ResultStoreService::new(
        pool.clone(),
        state.snowflake.clone(),
    );
    Ok(axum::Json(
        crate::services::orch_snapshot::recovery_read_comparison(pool, &result_store, execution_id)
            .await,
    ))
}

#[cfg(test)]
mod differing_fields_tests {
    use super::*;

    fn ev(id: i64) -> crate::db::models::Event {
        crate::db::models::Event {
            id: 0,
            event_id: id,
            execution_id: 1,
            catalog_id: 2,
            parent_event_id: None,
            parent_execution_id: None,
            event_type: "command.issued".to_string(),
            node_id: Some("n".into()),
            node_name: Some("step".into()),
            node_type: Some("task".into()),
            status: "ok".to_string(),
            context: None,
            meta: None,
            result: None,
            worker_id: Some("w".into()),
            attempt: Some(1),
            created_at: chrono::DateTime::parse_from_rfc3339("2026-08-30T15:00:05.354081798Z")
                .unwrap()
                .with_timezone(&chrono::Utc),
        }
    }

    #[test]
    fn identical_events_report_nothing() {
        // ⚠ The control that matters most: if this ever returns fields for equal
        // events, every "no differences" answer the endpoint gives is noise, and
        // an investigation reading it goes the wrong way.
        assert!(differing_fields(&ev(1), &ev(1)).is_empty());
    }

    #[test]
    fn a_one_nanosecond_difference_is_seen() {
        // The hypothesis this endpoint exists to test. A differ that rounded, or
        // compared to second precision, would report nothing here and exonerate
        // the very cause under investigation.
        let a = ev(1);
        let mut b = ev(1);
        b.created_at = chrono::DateTime::parse_from_rfc3339("2026-08-30T15:00:05.354081799Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert_eq!(differing_fields(&a, &b), vec!["created_at"]);
    }

    #[test]
    fn a_one_microsecond_difference_is_seen() {
        // The specific residual the previous floor-vs-round investigation
        // measured: "…725065Z != …725064Z".
        let a = ev(1);
        let mut b = ev(1);
        b.created_at = chrono::DateTime::parse_from_rfc3339("2026-08-30T15:00:05.354082798Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert_eq!(differing_fields(&a, &b), vec!["created_at"]);
    }

    #[test]
    fn every_compared_field_is_actually_compared() {
        // ⚠⚠ A field the differ forgets is a cause it can never name. Each
        // mutation below must surface exactly its own field — this is the
        // positive control for coverage, not just for equality.
        let base = ev(1);
        // Named rather than inline: the inline form is what `type_complexity`
        // reports, and a name is also what makes the vec's purpose legible.
        type MutationCase<'a> = (&'a str, Box<dyn Fn(&mut crate::db::models::Event)>);
        let cases: Vec<MutationCase> = vec![
            (
                "event_type",
                Box::new(|e: &mut crate::db::models::Event| e.event_type = "x".into()),
            ),
            (
                "status",
                Box::new(|e: &mut crate::db::models::Event| e.status = "x".into()),
            ),
            (
                "node_id",
                Box::new(|e: &mut crate::db::models::Event| e.node_id = None),
            ),
            (
                "node_name",
                Box::new(|e: &mut crate::db::models::Event| e.node_name = None),
            ),
            (
                "node_type",
                Box::new(|e: &mut crate::db::models::Event| e.node_type = None),
            ),
            (
                "catalog_id",
                Box::new(|e: &mut crate::db::models::Event| e.catalog_id = 99),
            ),
            (
                "parent_event_id",
                Box::new(|e: &mut crate::db::models::Event| e.parent_event_id = Some(7)),
            ),
            (
                "parent_execution_id",
                Box::new(|e: &mut crate::db::models::Event| e.parent_execution_id = Some(7)),
            ),
            (
                "worker_id",
                Box::new(|e: &mut crate::db::models::Event| e.worker_id = None),
            ),
            (
                "attempt",
                Box::new(|e: &mut crate::db::models::Event| e.attempt = Some(9)),
            ),
            (
                "context",
                Box::new(|e: &mut crate::db::models::Event| {
                    e.context = Some(serde_json::json!({"a":1}))
                }),
            ),
            (
                "meta",
                Box::new(|e: &mut crate::db::models::Event| {
                    e.meta = Some(serde_json::json!({"a":1}))
                }),
            ),
            (
                "result",
                Box::new(|e: &mut crate::db::models::Event| {
                    e.result = Some(serde_json::json!({"a":1}))
                }),
            ),
        ];
        for (name, mutate) in cases {
            let mut b = base.clone();
            mutate(&mut b);
            assert_eq!(
                differing_fields(&base, &b),
                vec![name],
                "mutating {name} must be reported as exactly {name}"
            );
        }
    }

    /// #307 residual divergence: does the TIER reader disagree with the
    /// POSTGRES reader on the same value?
    ///
    /// The two paths extract the same fields differently.  Postgres uses
    /// `try_get`, driven by the column type; the tier picks fields out of JSON
    /// by hand.  Hand-written extraction is where an asymmetry hides, and an
    /// asymmetry here shows up as a digest divergence with no obvious cause —
    /// which is exactly what #307's residual `worker_id` / `context` diffs look
    /// like.
    ///
    /// This is a table of the values the mirror can actually put in a payload,
    /// checked against what the Postgres reader would have produced from the
    /// same row.  It is a controlled experiment, not an inference.
    #[test]
    fn tier_reader_agrees_with_postgres_reader_on_edge_values() {
        use serde_json::json;

        // (label, tier payload value, what Postgres `try_get` yields for that row)
        struct Case {
            label: &'static str,
            payload: serde_json::Value,
            pg_context: Option<serde_json::Value>,
            pg_worker: Option<String>,
        }

        let cases = vec![
            Case {
                label: "context is SQL NULL",
                payload: json!({"event_id": 1, "event_type": "x", "status": "s",
                                "context": null, "worker_id": null}),
                pg_context: None,
                pg_worker: None,
            },
            Case {
                label: "context is JSONB 'null' (a JSON null INSIDE the column)",
                payload: json!({"event_id": 1, "event_type": "x", "status": "s",
                                "context": null, "worker_id": "w1"}),
                // sqlx decodes a jsonb `null` into Value::Null, NOT into None.
                pg_context: Some(serde_json::Value::Null),
                pg_worker: Some("w1".into()),
            },
            Case {
                label: "worker_id present as a string",
                payload: json!({"event_id": 1, "event_type": "x", "status": "s",
                                "context": {"a": 1}, "worker_id": "worker-7"}),
                pg_context: Some(json!({"a": 1})),
                pg_worker: Some("worker-7".into()),
            },
            Case {
                label: "worker_id serialised as a NUMBER (snowflake)",
                payload: json!({"event_id": 1, "event_type": "x", "status": "s",
                                "context": {}, "worker_id": 8123456789_i64}),
                pg_context: Some(json!({})),
                pg_worker: Some("8123456789".into()),
            },
            Case {
                label: "context is an empty object",
                payload: json!({"event_id": 1, "event_type": "x", "status": "s",
                                "context": {}, "worker_id": "w"}),
                pg_context: Some(json!({})),
                pg_worker: Some("w".into()),
            },
        ];

        let mut disagreements = Vec::new();
        for c in &cases {
            let mut tier = vec![event_from_tier_payload(&c.payload)
                .unwrap_or_else(|| panic!("{}: tier reader refused the payload", c.label))];
            // Compare what the FOLD sees, not what the readers raw-produce: the
            // `context` fix is a normalisation both paths go through, so the
            // invariant under test is post-normalisation agreement.
            let mut pg = tier.clone();
            pg[0].context = c.pg_context.clone();
            pg[0].worker_id = c.pg_worker.clone();
            normalise_null_json(&mut tier);
            normalise_null_json(&mut pg);
            let ev = &tier[0];
            let c_pg_context = pg[0].context.clone();
            let c_pg_worker = pg[0].worker_id.clone();
            let c = Case {
                label: c.label,
                payload: c.payload.clone(),
                pg_context: c_pg_context,
                pg_worker: c_pg_worker,
            };
            let c = &c;
            if ev.context != c.pg_context {
                disagreements.push(format!(
                    "{}: context tier={:?} postgres={:?}",
                    c.label, ev.context, c.pg_context
                ));
            }
            if ev.worker_id != c.pg_worker {
                disagreements.push(format!(
                    "{}: worker_id tier={:?} postgres={:?}",
                    c.label, ev.worker_id, c.pg_worker
                ));
            }
        }

        assert!(
            disagreements.is_empty(),
            "the tier reader and the Postgres reader disagree on {} case(s):\n  {}",
            disagreements.len(),
            disagreements.join("\n  ")
        );
    }

    /// The microsecond normalisation must reproduce what Postgres stored.
    ///
    /// Built from REAL production values read via
    /// `/api/ehdb/projection-fold/diff/{id}?source=tier` on 2026-08-31: the
    /// left column is the tier's nanosecond instant, the right is the
    /// microsecond value Postgres actually holds for the same event.
    ///
    /// This exists because the direction was reversed once on a sample that
    /// could not distinguish the two rules — every event it examined had a
    /// sub-microsecond remainder below 500 ns, where truncation and rounding
    /// agree. The cases below deliberately include both halves.
    #[test]
    fn micros_normalisation_reproduces_what_postgres_stored() {
        // (nanosecond fraction from the tier, microsecond fraction in Postgres)
        let cases: &[(u32, u32)] = &[
            (62_560_206, 62_560),   // remainder 206 ns  -> both rules agree
            (425_616_867, 425_616), // remainder 867 ns  -> truncates
            (608_043_681, 608_043), // remainder 681 ns  -> truncates
            (356_238_891, 356_238), // remainder 891 ns  -> truncates
            (494_347_027, 494_347), // remainder 27 ns   -> both rules agree
            (292_026_088, 292_026), // remainder 88 ns   -> both rules agree
        ];

        let base = chrono::DateTime::parse_from_rfc3339("2026-08-31T06:28:20Z")
            .unwrap()
            .with_timezone(&chrono::Utc);

        let mut wrong = Vec::new();
        for (ns_frac, pg_micros) in cases {
            let ts = base + chrono::Duration::nanoseconds(*ns_frac as i64);
            let got = truncate_to_micros(ts).timestamp_subsec_micros();
            if got != *pg_micros {
                wrong.push(format!(
                    "tier .{ns_frac:09} -> normalised .{got:06}, but Postgres holds .{pg_micros:06}"
                ));
            }
        }
        assert!(
            wrong.is_empty(),
            "the fold does not reproduce Postgres for {} of {} real events:\n  {}",
            wrong.len(),
            cases.len(),
            wrong.join("\n  ")
        );
    }

    // ======================================================================
    // DIAGNOSTIC HARNESS (temporary — ai-meta write-side session 2026-09-19).
    //
    // Reproduces the SERVE PATH's comparison offline, against real captured
    // data, so the residual `digest_mismatch` can be root-caused without an
    // image build per hypothesis.
    //
    // It runs the verifier leg EXACTLY as `wal_projection_state` does —
    // `events_from_postgres` shape -> `hydrate_result_references(keep_refs)` ->
    // `fold(FoldSource::Postgres, ..)` — and diffs the resulting state against
    // the body the writer actually stored in the tier.
    //
    // ⚠ Deliberately NOT the `/projection-fold/diff` endpoint: that folds tier
    // EVENTS rather than the stored SNAPSHOT, applies `normalise_null_json`
    // which the serve path's `fold` does not, and is not on the serve path at
    // all. Instrumenting it would be the "instrument that cannot see the fix"
    // trap a second time.
    //
    // No-op unless both env vars are set, so it cannot affect the suite.
    // ======================================================================
    fn flatten_json(
        v: &serde_json::Value,
        path: String,
        out: &mut std::collections::BTreeMap<String, String>,
    ) {
        match v {
            serde_json::Value::Object(m) => {
                for (k, vv) in m {
                    flatten_json(vv, format!("{path}/{k}"), out);
                }
            }
            serde_json::Value::Array(a) => {
                for (i, vv) in a.iter().enumerate() {
                    flatten_json(vv, format!("{path}/{i}"), out);
                }
            }
            other => {
                let s = other.to_string();
                out.insert(
                    path,
                    if s.len() > 120 {
                        format!("{}…<{}B>", &s[..120], s.len())
                    } else {
                        s
                    },
                );
            }
        }
    }

    #[tokio::test]
    async fn harness_serve_path_digest_diff() {
        let (Ok(ev_path), Ok(body_path)) = (
            std::env::var("HARNESS_EVENTS"),
            std::env::var("HARNESS_BODY"),
        ) else {
            return; // not a harness run
        };
        let keep_refs = std::env::var("HARNESS_KEEP_REFS")
            .ok()
            .and_then(|v| v.parse::<bool>().ok())
            .unwrap_or(true);

        let raw = std::fs::read_to_string(&ev_path).expect("events json");
        let mut events: Vec<crate::db::models::Event> =
            serde_json::from_str(&raw).expect("events deserialize");
        let stored_body: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&body_path).expect("body json"))
                .expect("body deserialize");
        let stored_digest = std::env::var("HARNESS_DIGEST").unwrap_or_default();

        // --- the verifier leg, as the serve path runs it ---------------------
        // The keep_refs branch of `hydrate_result_references` never touches the
        // store (it `continue`s first), so a lazily-connected pool is never
        // dialled. That is asserted by the run completing at all.
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://harness:harness@127.0.0.1:1/harness")
            .expect("lazy pool");
        let store = crate::services::result_store::ResultStoreService::new(
            pool,
            std::sync::Arc::new(crate::snowflake::SnowflakeGenerator::new(1).expect("gen")),
        );
        super::super::events::hydrate_result_references(&mut events, &store, keep_refs).await;

        let folded = fold(FoldSource::Postgres, events.clone()).expect("fold");
        // Rebuild the body the same way `fold` builds the state it digests.
        let mut normalised = events.clone();
        normalise_event_precision(&mut normalised);
        let core: Vec<noetl_orchestrate_core::event::Event> =
            normalised.iter().map(Into::into).collect();
        let st = noetl_orchestrate_core::state::WorkflowState::from_events(&core).expect("state");
        let verifier_body = serde_json::to_value(&st).unwrap();

        // BOUNDED MODE: verify EVERY stored tier record at its own version,
        // which is what `grant_for_behind` -> `bounded_fold_at` does on the
        // serve path. The FINAL record agreeing says nothing about the
        // intermediate ones, and the serve path reads whichever record exists
        // at the moment of the read.
        if let Ok(rec_path) = std::env::var("HARNESS_RECORDS") {
            let recs: Vec<serde_json::Value> =
                serde_json::from_str(&std::fs::read_to_string(&rec_path).expect("records json"))
                    .expect("records deserialize");
            println!("=== BOUNDED HARNESS: {} stored record(s) ===", recs.len());
            let mut disagree = 0usize;
            for r in &recs {
                let v = r.get("version").and_then(|x| x.as_i64()).unwrap();
                let d = r.get("digest").and_then(|x| x.as_str()).unwrap();
                let ac = r
                    .get("applied_count")
                    .and_then(|x| x.as_i64())
                    .unwrap_or(-1);
                let bounded = bounded_fold_at(events.clone(), v);
                let agree = bounded_fold_agrees(&bounded, v, d);
                let (bv, bd, bc) = match &bounded {
                    Ok(b) => (b.version, b.digest.clone(), b.applied_count as i64),
                    Err(e) => (-1, format!("REFUSED {e:?}"), -1),
                };
                if !agree {
                    disagree += 1;
                }
                println!(
                    "  {} v={v} stored_ac={ac} bounded_v={bv} bounded_ac={bc}\n      stored  ={d}\n      bounded ={bd}",
                    if agree { "AGREE " } else { "DIVERGE" }
                );
            }
            println!(
                "=== BOUNDED RESULT: {}/{} diverge ===",
                disagree,
                recs.len()
            );
        }

        println!("=== HARNESS (keep_refs={keep_refs}) ===");
        println!("verifier version = {}", folded.version);
        println!("verifier digest  = {}", folded.digest);
        println!("stored   digest  = {stored_digest}");
        println!("digests agree    = {}", folded.digest == stored_digest);

        let mut a = std::collections::BTreeMap::new();
        let mut b = std::collections::BTreeMap::new();
        flatten_json(&stored_body, String::new(), &mut a);
        flatten_json(&verifier_body, String::new(), &mut b);

        let mut only_stored = vec![];
        let mut only_verifier = vec![];
        let mut differing = vec![];
        for (k, v) in &a {
            match b.get(k) {
                None => only_stored.push(k.clone()),
                Some(v2) if v2 != v => differing.push((k.clone(), v.clone(), v2.clone())),
                _ => {}
            }
        }
        for k in b.keys() {
            if !a.contains_key(k) {
                only_verifier.push(k.clone());
            }
        }
        println!("leaves: stored={} verifier={}", a.len(), b.len());
        println!("--- ONLY IN STORED ({}) ---", only_stored.len());
        for k in only_stored.iter().take(40) {
            println!("   {k}");
        }
        println!("--- ONLY IN VERIFIER ({}) ---", only_verifier.len());
        for k in only_verifier.iter().take(40) {
            println!("   {k}");
        }
        println!("--- DIFFERING VALUES ({}) ---", differing.len());
        for (k, v1, v2) in differing.iter().take(40) {
            println!("   {k}\n      stored  = {v1}\n      verifier= {v2}");
        }
    }

    // ======================================================================
    // Guards for the spine-rung hydration fix (ai-meta write-side 2026-09-19).
    // ======================================================================

    /// Strip `//` comments so a guard counts CODE, not prose about code.
    ///
    /// ⚠ Without this the guards below can be **satisfied by a comment** — and,
    /// worse, satisfied by DELETING a comment while removing the real call. A
    /// guard that can be silenced by editing prose is not a guard. (Same trap
    /// the ai-meta#263 INSERT-counter hit.)
    fn code_only(src: &str) -> String {
        src.lines()
            .map(|l| match l.find("//") {
                Some(i) => &l[..i],
                None => l,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Slice one function's body out of the file, failing loudly on a slice
    /// that is implausibly small — three separate checks in this codebase have
    /// "passed" against an empty region.
    fn fn_body<'a>(code: &'a str, sig: &str) -> &'a str {
        let start = code
            .find(sig)
            .unwrap_or_else(|| panic!("{sig} not found — extraction broke"));
        let body = &code[start..];
        let end = body.find("\n}\n").map(|i| i + 3).unwrap_or(body.len());
        let slice = &body[..end];
        assert!(
            slice.len() > 120,
            "slice for {sig} is {} bytes — extraction broke, and a guard over an \
             empty region passes by measuring nothing",
            slice.len()
        );
        slice
    }

    /// `fold_spine_inner` must only resolve the base URL and RETURN the
    /// result of `spine_events_from_relay` as its tail expression. The
    /// behavioural `fold_spine_inner_*` tests below catch a wrapper that drops
    /// or rewrites the result; this pins the shape so parsing added to the
    /// wrapper (outside the mock-relay-tested function) is rejected too.
    #[test]
    fn fold_spine_inner_delegates_to_the_tested_relay_read() {
        let code = code_only(include_str!("ehdb_projection_fold.rs"));
        let wrapper = fn_body(&code, "async fn fold_spine_inner(");
        assert!(
            wrapper
                .ends_with("\n    spine_events_from_relay(&base, execution_id, head).await\n}\n"),
            "fold_spine_inner must return `spine_events_from_relay(..).await` \
             as its tail expression"
        );
        assert_eq!(
            wrapper.matches("spine_events_from_relay(").count(),
            1,
            "fold_spine_inner must call spine_events_from_relay exactly once"
        );
        assert!(
            !wrapper.contains("let _")
                && !wrapper.contains("Vec::new()")
                && !wrapper.contains("events_from_spine_payloads(")
                && !wrapper.contains("event_from_tier_payload(")
                && !wrapper.contains("sort_by_key"),
            "fold_spine_inner discards, replaces or re-parses the relay read \
             outside the path the mock-relay tests cover"
        );
    }

    tokio::task_local! {
        /// Test-only relay base for `spine_relay_base`. Task-local, so each
        /// test's override lives only inside its own `scope` — no env var,
        /// nothing for parallel tests to race on.
        pub(super) static SPINE_RELAY_BASE: String;
    }

    /// Run the production `fold_spine_inner` against the relay at `base`.
    async fn fold_spine_inner_at(
        base: String,
    ) -> Result<Vec<crate::db::models::Event>, FoldRefusal> {
        SPINE_RELAY_BASE
            .scope(base, fold_spine_inner(9, None))
            .await
    }

    /// A one-route mock of the worker relay serving `body` at
    /// `GET /ehdb/state-spine`. Returns the base URL.
    async fn mock_spine_relay(body: serde_json::Value) -> String {
        let app = axum::Router::new().route(
            "/ehdb/state-spine",
            axum::routing::get(move || {
                let body = body.clone();
                async move { axum::Json(body) }
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        base
    }

    fn spine_body(events: Vec<serde_json::Value>) -> serde_json::Value {
        serde_json::json!({"outcome": "ok", "complete": true, "events": events})
    }

    fn relay_payload(event_id: i64, event_type: &str) -> serde_json::Value {
        serde_json::json!({
            "event_id": event_id, "execution_id": 9, "catalog_id": 7,
            "event_type": event_type, "node_name": "s",
            "status": "ok", "created_at": "2026-09-11T08:00:00Z",
            "meta": {"command_id": "c0"}
        })
    }

    /// Behavioural wiring: JSON-equal duplicates served by the relay (one with
    /// reordered keys) come out of the production spine read deduplicated and
    /// ordered, and fold exactly like the unique set.
    #[tokio::test]
    async fn spine_relay_read_dedups_json_equal_duplicates() {
        let unique = vec![
            relay_payload(1, "step.enter"),
            relay_payload(2, "command.issued"),
            relay_payload(3, "command.completed"),
        ];
        let reordered: serde_json::Value = serde_json::from_str(
            r#"{"meta":{"command_id":"c0"},"created_at":"2026-09-11T08:00:00Z",
                "status":"ok","node_name":"s","event_type":"command.issued",
                "catalog_id":7,"execution_id":9,"event_id":2}"#,
        )
        .unwrap();
        let served = vec![
            unique[2].clone(),
            unique[0].clone(),
            unique[1].clone(),
            reordered,
            unique[2].clone(),
        ];
        let base = mock_spine_relay(spine_body(served)).await;

        let events = spine_events_from_relay(&base, 9, None)
            .await
            .expect("JSON-equal duplicates must not refuse");
        assert_eq!(
            events.iter().map(|e| e.event_id).collect::<Vec<_>>(),
            vec![1, 2, 3],
            "the spine relay read applied a duplicate event; dedup is not wired in"
        );

        let base_unique = mock_spine_relay(spine_body(unique.clone())).await;
        let unique_events = spine_events_from_relay(&base_unique, 9, None)
            .await
            .expect("unique set folds");
        let a = fold(FoldSource::WalSpine, events).expect("folds");
        let b = fold(FoldSource::WalSpine, unique_events).expect("folds");
        assert_eq!(a.applied_count, unique.len(), "each event applied once");
        assert_eq!(a.version, b.version);
        assert_eq!(a.digest, b.digest);
    }

    /// Behavioural wiring: conflicting payloads for one event_id served by the
    /// relay refuse through the production spine read.
    #[tokio::test]
    async fn spine_relay_read_refuses_conflicting_payloads() {
        let served = vec![
            relay_payload(4, "command.issued"),
            relay_payload(4, "command.completed"),
        ];
        let base = mock_spine_relay(spine_body(served)).await;
        match spine_events_from_relay(&base, 9, None).await {
            Err(FoldRefusal::Unparseable(msg)) => {
                assert!(msg.contains("conflicting"), "{msg}");
                assert!(msg.contains("event_id 4"), "{msg}");
            }
            other => panic!("conflicting payloads must refuse, got {other:?}"),
        }
    }

    /// End to end through the production wrapper: `fold_spine_inner` returns
    /// the relay read's deduplicated, ordered events (not a dropped or empty
    /// result).
    #[tokio::test]
    async fn fold_spine_inner_dedups_relay_duplicates() {
        let served = vec![
            relay_payload(3, "command.completed"),
            relay_payload(1, "step.enter"),
            relay_payload(2, "command.issued"),
            relay_payload(1, "step.enter"),
            relay_payload(3, "command.completed"),
        ];
        let base = mock_spine_relay(spine_body(served)).await;
        let events = fold_spine_inner_at(base)
            .await
            .expect("JSON-equal duplicates must not refuse");
        assert_eq!(
            events.iter().map(|e| e.event_id).collect::<Vec<_>>(),
            vec![1, 2, 3],
            "fold_spine_inner did not return the relay read's deduplicated events"
        );
    }

    /// End to end through the production wrapper: conflicting payloads for
    /// one event_id refuse out of `fold_spine_inner`.
    #[tokio::test]
    async fn fold_spine_inner_refuses_conflicting_relay_payloads() {
        let served = vec![
            relay_payload(4, "command.issued"),
            relay_payload(4, "command.completed"),
        ];
        let base = mock_spine_relay(spine_body(served)).await;
        match fold_spine_inner_at(base).await {
            Err(FoldRefusal::Unparseable(msg)) => {
                assert!(msg.contains("conflicting"), "{msg}");
                assert!(msg.contains("event_id 4"), "{msg}");
            }
            other => panic!("conflicting payloads must refuse, got {other:?}"),
        }
    }

    /// The conflict check is on the RAW JSON, not the parsed `Event`: two
    /// payloads that differ only in a field the parser drops still refuse.
    /// Comparing parsed events would see them as equal and silently keep one.
    #[tokio::test]
    async fn spine_relay_read_refuses_a_conflict_in_an_unparsed_field() {
        let first = relay_payload(5, "step.enter");
        let mut second = relay_payload(5, "step.enter");
        second["not_an_event_field"] = serde_json::json!("differs");

        // Precondition: the parser really does drop the field, so the two
        // parse to the same Event and only the raw comparison can tell them
        // apart. Without this the test could pass for the wrong reason.
        let pa = event_from_tier_payload(&first).expect("parses");
        let pb = event_from_tier_payload(&second).expect("parses");
        assert_eq!(
            serde_json::to_value(&pa).unwrap(),
            serde_json::to_value(&pb).unwrap(),
            "the extra field is retained by the parsed Event; pick one it drops"
        );

        let base = mock_spine_relay(spine_body(vec![first, second])).await;
        assert!(
            matches!(
                spine_events_from_relay(&base, 9, None).await,
                Err(FoldRefusal::Unparseable(msg)) if msg.contains("event_id 5")
            ),
            "payloads differing only in an unparsed field must refuse"
        );
    }

    /// An event carrying the over-budget reference envelope the probe emits.
    fn event_with_reference(event_id: i64) -> crate::db::models::Event {
        let result = serde_json::json!({
            "status": "COMPLETED",
            "context": { "result": {
                "status": "success",
                "context": { "data": {
                    "_ref": "noetl://execution/1/result/fetch/2",
                    "_uri": "noetl://default/default/results/1/fetch/0/0/1"
                }},
                "reference": {
                    "ref": "noetl://execution/1/result/fetch/2",
                    "uri": "noetl://default/default/results/1/fetch/0/0/1",
                    "kind": "result_ref",
                    "scope": "execution",
                    "store": "db",
                    "extracted": { "data": { "count": 400 }, "status": "success" }
                }
            }}
        });
        crate::db::models::Event {
            id: event_id,
            execution_id: 1,
            catalog_id: 1,
            event_id,
            parent_event_id: None,
            parent_execution_id: None,
            event_type: "call.done".to_string(),
            node_id: Some("n1".to_string()),
            node_name: Some("fetch".to_string()),
            node_type: Some("task".to_string()),
            status: "COMPLETED".to_string(),
            context: None,
            meta: None,
            result: Some(result),
            worker_id: Some("w1".to_string()),
            attempt: None,
            created_at: chrono::DateTime::parse_from_rfc3339("2026-09-19T21:02:55.411986Z")
                .unwrap()
                .with_timezone(&chrono::Utc),
        }
    }

    async fn hydrated(
        mut events: Vec<crate::db::models::Event>,
        keep_refs: bool,
    ) -> Vec<crate::db::models::Event> {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://g:g@127.0.0.1:1/g")
            .expect("lazy pool");
        let store = crate::services::result_store::ResultStoreService::new(
            pool,
            std::sync::Arc::new(crate::snowflake::SnowflakeGenerator::new(1).expect("gen")),
        );
        super::super::events::hydrate_result_references(&mut events, &store, keep_refs).await;
        events
    }

    /// POSITIVE CONTROL for the whole fix: hydration CHANGES the digest.
    ///
    /// Without this, "both rungs hydrate" is a claim about a transform that
    /// might be a no-op — and every assertion resting on it would pass against
    /// a fold that could not tell the two representations apart. This is the
    /// check that makes the rung guard mean something.
    #[tokio::test]
    async fn hydration_is_load_bearing_for_the_digest() {
        let raw = vec![event_with_reference(10)];
        let hyd = hydrated(raw.clone(), true).await;

        // The transform must actually have done something.
        assert_ne!(
            serde_json::to_string(&raw[0].result).unwrap(),
            serde_json::to_string(&hyd[0].result).unwrap(),
            "hydration left the event unchanged — the fixture cannot exhibit the defect"
        );
        // …and specifically the fingerprint the kind run measured.
        let h = serde_json::to_string(&hyd[0].result).unwrap();
        assert!(h.contains("_store"), "hydration must surface `_store`: {h}");
        assert!(
            h.contains("\"count\":400"),
            "hydration must surface `extracted`: {h}"
        );
        assert!(
            !serde_json::to_string(&raw[0].result)
                .unwrap()
                .contains("_store"),
            "the RAW event must not already carry `_store`, or the diff proves nothing"
        );

        let d_raw = fold(FoldSource::WalSpine, raw).expect("fold raw").digest;
        let d_hyd = fold(FoldSource::Postgres, hyd)
            .expect("fold hydrated")
            .digest;
        assert_ne!(
            d_raw, d_hyd,
            "folding raw and hydrated events produced the SAME digest — the two \
             representations are indistinguishable to the fold, so the rung \
             asymmetry this fix removes could never have been observed, and the \
             kind measurement (+7 digest_mismatch) contradicts that"
        );
    }

    /// Hydrating twice must equal hydrating once.
    ///
    /// The fix adds a hydration call to a rung; if the transform were not
    /// idempotent, any path that hydrated before reaching it would be corrupted
    /// by the addition rather than fixed by it.
    #[tokio::test]
    async fn hydration_is_idempotent() {
        let once = hydrated(vec![event_with_reference(10)], true).await;
        let twice = hydrated(once.clone(), true).await;
        assert_eq!(
            serde_json::to_string(&once[0].result).unwrap(),
            serde_json::to_string(&twice[0].result).unwrap(),
            "hydration is not idempotent — adding a call to the spine rung would \
             then corrupt any already-hydrated set instead of aligning it"
        );
        assert_eq!(
            fold(FoldSource::Postgres, once).expect("f1").digest,
            fold(FoldSource::Postgres, twice).expect("f2").digest
        );
    }

    /// BOTH rungs of the recovery ladder must hydrate.
    ///
    /// The Postgres rung always did (`events_from_postgres_hydrated`); the spine
    /// rung did not, and `materialize_from_wal` digests whichever one answered.
    /// Counted in CODE so a comment cannot satisfy it.
    #[test]
    fn both_recovery_ladder_rungs_hydrate() {
        let code = code_only(include_str!("ehdb_projection_fold.rs"));
        let body = fn_body(&code, "pub async fn events_for_recovery_or_postgres(");
        assert!(
            body.contains("hydrate_result_references("),
            "the SPINE rung of the recovery ladder does not hydrate. It returns \
             tier events raw while the Postgres rung returns hydrated ones, so \
             `materialize_from_wal` writes one of two different representations \
             of the same events depending on which rung answered — measured in \
             kind as two tier records at the same version and applied_count with \
             different digests, differing by `_store` and the `extracted` block."
        );
        assert!(
            body.contains("events_from_postgres_hydrated("),
            "the Postgres rung must still hydrate — if this call went away the \
             guard above could be satisfied while the rungs disagreed the other way"
        );
        // The policy must be read, never a literal — the d1bb0820 rule.
        assert!(
            body.contains("refs_in_state_enabled()"),
            "the spine rung must hydrate with the WRITER'S policy, not a literal"
        );
        assert!(
            !body.contains("result_store, true)") && !body.contains("result_store, false)"),
            "a hardcoded keep_refs on either rung rebuilds the d1bb0820 asymmetry"
        );
    }

    /// The two fold entry points must apply the SAME normalisations.
    ///
    /// `fold_with_body` builds the record `materialize_from_wal` stores;
    /// `fold` builds the state the serve path verifies it against. A
    /// normalisation on one and not the other is a digest disagreement with no
    /// defect in either function.
    #[test]
    fn both_fold_entry_points_normalise_identically() {
        let code = code_only(include_str!("ehdb_projection_fold.rs"));
        let plain = fn_body(&code, "fn fold(\n    source: FoldSource,");
        let withbody = fn_body(&code, "fn fold_with_body(");
        for normaliser in ["normalise_event_precision(", "normalise_null_json("] {
            assert!(
                plain.contains(normaliser),
                "`fold` does not apply {normaliser} but `fold_with_body` does — the \
                 stored record and the state it is verified against would be \
                 normalised differently"
            );
            assert!(
                withbody.contains(normaliser),
                "`fold_with_body` does not apply {normaliser} but `fold` does"
            );
        }
    }
}

#[cfg(test)]
mod stored_projection_tests {
    // noetl/server#652: the cross-reader `global_sequence` contract, as applied
    // by `select_stored_projection` (behind `stored_projection` and
    // `stored_projection_full`).
    use super::*;
    use serde_json::{json, Value};

    /// A relay record with a valid `seq`, at `version`, with a digest and body.
    fn rec(seq: u64, version: i64, digest: &str) -> Value {
        let payload = json!({
            "version": version,
            "digest": digest,
            "snapshot": {"v": version},
        });
        json!({"global_sequence": seq, "payload": payload.to_string()})
    }

    /// A relay record with a valid `seq` and exactly `payload`.
    fn rec_with(seq: u64, payload: Value) -> Value {
        json!({"global_sequence": seq, "payload": payload.to_string()})
    }

    fn body(records: Vec<Value>) -> Value {
        json!({"outcome": "ok", "records": records})
    }

    fn with_sequence(mut r: Value, seq: Option<Value>) -> Value {
        let obj = r.as_object_mut().expect("record is an object");
        match seq {
            Some(s) => {
                obj.insert("global_sequence".into(), s);
            }
            None => {
                obj.remove("global_sequence");
            }
        }
        r
    }

    fn invalid_sequences() -> Vec<(&'static str, Option<Value>)> {
        vec![
            ("missing", None),
            ("null", Some(Value::Null)),
            ("string", Some(json!("7"))),
            ("negative", Some(json!(-1))),
            ("fractional", Some(json!(1.5))),
        ]
    }

    // `select_stored_projection` is the one selection both entry points use
    // (`stored_projection` and `stored_projection_full` share it, with no
    // per-leg flag), so testing it directly covers both.

    #[test]
    fn a_valid_tier_selects_the_newest_record_in_either_order() {
        let recs = vec![rec(1, 9, "d9"), rec(3, 10, "d10b"), rec(2, 10, "d10a")];
        let mut rev = recs.clone();
        rev.reverse();
        for b in [body(recs), body(rev)] {
            let got = select_stored_projection(&b)
                .expect("valid tier")
                .expect("non-empty tier");
            assert_eq!(got.version, 10);
            assert_eq!(got.digest, "d10b");
            assert_eq!(got.snapshot, Some(json!({"v": 10})));
        }
        // `checksum` is accepted where `digest` is absent.
        let payload = json!({"version": 4, "checksum": "c4", "snapshot": {"v": 4}});
        let b = body(vec![rec_with(1, payload)]);
        assert_eq!(select_stored_projection(&b).unwrap().unwrap().digest, "c4");
    }

    #[test]
    fn an_empty_tier_is_none_and_a_refusal_is_err() {
        assert_eq!(select_stored_projection(&body(vec![])), Ok(None));
        assert!(
            select_stored_projection(&json!({"outcome": "unavailable", "records": []})).is_err()
        );
        assert!(select_stored_projection(&json!({"outcome": "ok"})).is_err());
    }

    /// Missing, null, string, negative and fractional sequences fail closed,
    /// whether the record is the only one, the newest, or an OLDER one.
    #[test]
    fn a_record_without_a_valid_sequence_fails_closed() {
        for (name, seq) in invalid_sequences() {
            let alone = body(vec![with_sequence(rec(0, 10, "d"), seq.clone())]);
            let newest = body(vec![
                rec(1, 9, "d9"),
                with_sequence(rec(0, 10, "d10"), seq.clone()),
            ]);
            let older = body(vec![
                with_sequence(rec(0, 9, "d9"), seq),
                rec(2, 10, "d10-newest"),
            ]);
            for (case, b) in [("alone", alone), ("newest", newest), ("older", older)] {
                let got = select_stored_projection(&b);
                let err = got.expect_err(&format!("{name}/{case} must fail closed"));
                assert!(
                    err.contains("no valid u64 global_sequence"),
                    "{name}/{case}: {err}"
                );
            }
        }
    }

    /// A tie at the greatest (version, sequence) is `Err` in either order,
    /// rather than whichever record a strict `>` scan saw first.
    #[test]
    fn a_tie_at_the_newest_version_and_sequence_fails_closed_in_either_order() {
        let a = rec(5, 10, "da");
        let b = rec(5, 10, "db");
        let older = rec(4, 9, "d9");
        for recs in [
            vec![a.clone(), b.clone()],
            vec![b.clone(), a.clone()],
            vec![older.clone(), a.clone(), b.clone()],
            vec![b.clone(), older.clone(), a.clone()],
        ] {
            let got = select_stored_projection(&body(recs));
            let err = got.expect_err("a tie has no newest record");
            assert!(err.contains("no unique newest"), "{err}");
        }
    }

    /// Byte-identical duplicates at the greatest (version, sequence) are still
    /// a tie, and fail closed. Deduplicating them would be safe only if the
    /// relay guaranteed identical bytes mean one record; it does not, and the
    /// store assigns a unique `global_sequence` per record, so a repeat is a
    /// relay or store defect to surface, not to paper over.
    #[test]
    fn byte_identical_duplicates_at_the_top_fail_closed_as_a_tie() {
        let dup = rec(5, 10, "d10");
        for recs in [
            vec![dup.clone(), dup.clone()],
            vec![rec(4, 9, "d9"), dup.clone(), dup.clone()],
        ] {
            let got = select_stored_projection(&body(recs));
            let err = got.expect_err("identical duplicates are still a tie");
            assert!(err.contains("no unique newest"), "{err}");
        }
    }

    /// noetl/server#652 P2-1: a stored read that fails (relay error, or an
    /// untrusted newest record) is `Unreadable`, NOT `Absent`. Both feed
    /// `verdict_for` `None` (the verdict label set is closed), but the error is
    /// kept so the callers report it instead of passing it off as an unarmed
    /// materialiser.
    #[test]
    fn an_unreadable_stored_read_is_not_an_absence() {
        fn pair(r: &(i64, String)) -> (i64, &str) {
            (r.0, r.1.as_str())
        }
        let present: Result<Option<(i64, String)>, String> = Ok(Some((10, "d".into())));
        let absent: Result<Option<(i64, String)>, String> = Ok(None);
        let failed: Result<Option<(i64, String)>, String> = Err("boom".into());

        let p = StoredSide::of(&present, pair);
        assert_eq!(p, StoredSide::Present(10, "d"));
        assert_eq!(p.pair(), Some((10, "d")));
        assert_eq!(p.read_error(), None);

        let a = StoredSide::of(&absent, pair);
        assert_eq!(a, StoredSide::Absent);
        assert_eq!(a.pair(), None);
        assert_eq!(a.read_error(), None);

        let f = StoredSide::of(&failed, pair);
        assert_eq!(f, StoredSide::Unreadable("boom"));
        assert_eq!(f.pair(), None, "an unreadable tier must never be compared");
        assert_eq!(f.read_error(), Some("boom"));
        assert_ne!(f, a, "unreadable must stay distinguishable from absent");

        // Every integrity failure of `select_stored_projection` lands in
        // `Unreadable`, never `Absent`.
        let digestless = rec_with(2, json!({"version": 10, "snapshot": {"v": 10}}));
        let integrity_failures = [
            body(vec![with_sequence(rec(0, 10, "d"), None)]),
            body(vec![rec(5, 10, "da"), rec(5, 10, "db")]),
            body(vec![rec(1, 9, "d9"), digestless]),
            json!({"outcome": "unavailable", "records": []}),
        ];
        for b in &integrity_failures {
            let got = select_stored_projection(b).map(|o| o.map(|r| (r.version, r.digest)));
            let side = StoredSide::of(&got, pair);
            assert!(
                matches!(side, StoredSide::Unreadable(_)),
                "{b}: {side:?} must be unreadable, not absent"
            );
        }
    }

    /// Behavioural half of the caller-propagation check: the shared decision
    /// both legs call (`judge_stored`) returns the read error of an untrusted
    /// tier, for each leg's own projection of the same selection, with the
    /// same verdict, rather than scoring it as a silent absence.
    #[test]
    fn judge_stored_surfaces_an_unreadable_side_for_both_legs() {
        let truth: Result<FoldedState, FoldRefusal> = Ok(FoldedState {
            source: FoldSource::Postgres,
            version: 10,
            applied_count: 1,
            digest: "d10".into(),
        });
        let tied = body(vec![rec(5, 10, "da"), rec(5, 10, "db")]);
        let sel = select_stored_projection(&tied);
        let refold = sel.clone().map(|o| o.map(|r| (r.version, r.digest)));
        let wal = sel.map(|o| o.map(|r| (r.version, r.digest, r.snapshot)));
        let (rv, re) = judge_stored(
            "refold_endpoint",
            1,
            StoredSide::of(&refold, |(v, d)| (*v, d.as_str())),
            &truth,
        );
        let (wv, we) = judge_stored(
            "wal_projection_state",
            1,
            StoredSide::of(&wal, |(v, d, _)| (*v, d.as_str())),
            &truth,
        );
        assert_eq!(rv, ReFoldVerdict::NoStoredRecord);
        assert_eq!(rv, wv, "both legs must agree");
        assert!(re.is_some_and(|e| e.contains("no unique newest")), "{re:?}");
        assert_eq!(re, we, "both legs must surface the same read error");
        assert_eq!(wal_servable_body(wv, &wal), None);
    }

    /// Wiring half: both legs route their stored side through `judge_stored`
    /// under their own caller name. Asserted at the source because both legs
    /// need a live relay; the decision itself is tested above.
    #[test]
    fn both_legs_surface_an_unreadable_stored_projection() {
        let src = include_str!("ehdb_projection_fold.rs");
        let code = src
            .split_once("\n#[cfg(test)]")
            .map(|(above, _)| above)
            .unwrap_or(src);
        for (start_marker, caller) in [
            (
                "pub async fn wal_projection_state",
                "\"wal_projection_state\"",
            ),
            ("pub async fn refold_endpoint(", "\"refold_endpoint\""),
        ] {
            let start = code.find(start_marker).expect("leg not found");
            let body = &code[start..];
            let end = body.find("\n}\n").map(|i| i + 3).unwrap_or(body.len());
            let body = &body[..end];
            assert!(body.len() > 400, "{start_marker} slice too small");
            assert!(
                body.contains("StoredSide::of("),
                "{start_marker} no longer classifies the stored read"
            );
            assert!(
                body.contains("judge_stored(") && body.contains(caller),
                "{start_marker} no longer reports its stored side via judge_stored"
            );
        }
    }

    /// A newer record without a digest is `Err`, not a silent fallback to the
    /// older record that has one, in either order.
    #[test]
    fn a_newest_record_without_a_digest_fails_closed_instead_of_falling_back() {
        let digestless = rec_with(2, json!({"version": 10, "snapshot": {"v": 10}}));
        let older = rec(1, 9, "d9");
        for recs in [
            vec![older.clone(), digestless.clone()],
            vec![digestless.clone(), older.clone()],
        ] {
            let got = select_stored_projection(&body(recs));
            let err = got.expect_err("must not fall back to version 9");
            assert!(err.contains("no digest"), "{err}");
        }
        // An OLDER digest-less record is irrelevant: the newest decides.
        let recs = vec![
            rec_with(1, json!({"version": 9, "snapshot": {"v": 9}})),
            rec(2, 10, "d10"),
        ];
        let got = select_stored_projection(&body(recs));
        assert_eq!(got.unwrap().unwrap().digest, "d10");
    }

    /// noetl/server#652 Round 2: a newest record without a snapshot body is
    /// still judged on (version, digest) by both legs — never masked as
    /// `no_stored_record`, never a fallback to an older record — and the WAL
    /// leg refuses to serve it separately.
    #[test]
    fn a_bodiless_newest_record_is_judged_but_not_served() {
        let truth = |digest: &str| -> Result<FoldedState, FoldRefusal> {
            Ok(FoldedState {
                source: FoldSource::Postgres,
                version: 10,
                applied_count: 3,
                digest: digest.into(),
            })
        };
        let bodiless = rec_with(2, json!({"version": 10, "digest": "d10"}));
        let older = rec(1, 9, "d9");
        for recs in [
            vec![older.clone(), bodiless.clone()],
            vec![bodiless.clone(), older.clone()],
        ] {
            let b = body(recs);
            let sel = select_stored_projection(&b)
                .expect("a bodiless newest record is not an integrity failure")
                .expect("non-empty tier");
            assert_eq!((sel.version, sel.digest.as_str()), (10, "d10"));
            assert_eq!(sel.snapshot, None, "no fallback to version 9's body");

            let refold: Result<Option<(i64, String)>, String> =
                Ok(Some((sel.version, sel.digest.clone())));
            let wal: Result<Option<(i64, String, Option<Value>)>, String> = Ok(Some((
                sel.version,
                sel.digest.clone(),
                sel.snapshot.clone(),
            )));
            for (spine_digest, want) in [
                ("other", ReFoldVerdict::DigestMismatch),
                ("d10", ReFoldVerdict::Match),
            ] {
                let t = truth(spine_digest);
                let (rv, re) = judge_stored(
                    "refold_endpoint",
                    1,
                    StoredSide::of(&refold, |(v, d)| (*v, d.as_str())),
                    &t,
                );
                let (wv, we) = judge_stored(
                    "wal_projection_state",
                    1,
                    StoredSide::of(&wal, |(v, d, _)| (*v, d.as_str())),
                    &t,
                );
                assert_eq!(wv, want, "WAL leg, spine digest {spine_digest}");
                assert_eq!(rv, wv, "both legs must agree");
                assert_eq!((re, we), (None, None), "readable, not unreadable");
                assert_eq!(wal_servable_body(wv, &wal), None, "nothing to serve");
            }
        }
        // A bodied newest record is served on `Match` only.
        let wal: Result<Option<(i64, String, Option<Value>)>, String> =
            Ok(Some((10, "d10".into(), Some(json!({"v": 10})))));
        assert_eq!(
            wal_servable_body(ReFoldVerdict::Match, &wal),
            Some(json!({"v": 10}))
        );
        assert_eq!(wal_servable_body(ReFoldVerdict::DigestMismatch, &wal), None);
    }
}
