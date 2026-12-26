//! **Repair an execution's tier coverage** — re-mirror only the events the
//! comparator says are absent (noetl/ai-meta#313).
//!
//! # Why this has to exist as an endpoint
//!
//! The parity comparator reports which mirror-expected events the tier does not
//! hold, but nothing can act on that report. The mirror fires on write; there is
//! no re-drive. And a repair cannot run from outside the server:
//! `data-access-boundary.md` restricts `noetl.*` reads to the server, so the
//! authoritative rows are only reachable here.
//!
//! # Why it is safe to run now and was not before
//!
//! Re-mirroring used to mean duplicating: the tier had no idempotency key, so a
//! record delivered twice landed twice — that is noetl/ai-meta#313, which
//! observed 11 duplicates from exactly this shape. With `event_id` now carried on
//! the tier append and deduplicated at the driver, a re-delivery is acknowledged
//! at its existing position instead. **A repair is therefore idempotent by
//! construction, not by bookkeeping here.**
//!
//! # Three properties this deliberately holds
//!
//! * **Scoped.** Only the ids the comparator reported absent are re-mirrored,
//!   never the execution's whole log. A blind full re-mirror would be correct
//!   *only because* dedupe absorbs it — which is a guarantee borrowed from
//!   another component, on the write path of a `primary`-serving tier.
//! * **Non-inflating.** Both comparisons run with [`ParityRecording::Inspect`].
//!   noetl/ai-meta#264: the parity *endpoint* used to write the very counters its
//!   own paging alert read, so investigating a divergence inflated it. A repair
//!   that recorded would do the same, and would additionally make its own
//!   before/after numbers unreadable.
//! * **Honest about what it cannot fix.** An id the comparator calls absent but
//!   for which no authoritative row comes back is reported as `unrecoverable`,
//!   not quietly dropped from the count. That is the difference between "the gap
//!   closed" and "the gap stopped being measured".

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use serde_json::json;

use crate::handlers::ehdb_parity::{compare_execution, ParityRecording};
use crate::handlers::event_write::EventRow;
use crate::state::AppState;

/// The ids the comparator called absent for which no authoritative row exists.
///
/// ⚠ Reported, never subtracted. An id with no authoritative row cannot be
/// repaired from here — the source is gone — and quietly dropping it from the
/// count is how "the gap closed" comes to mean "the gap stopped being measured".
pub fn unrecoverable_ids(missing: &[i64], fetched: impl Iterator<Item = i64>) -> Vec<i64> {
    let have: std::collections::HashSet<i64> = fetched.collect();
    missing
        .iter()
        .copied()
        .filter(|id| !have.contains(id))
        .collect()
}

/// `repaired` only when NOTHING is still missing.
///
/// ⚠ Keyed on the after-count, not on how many rows were delivered. A repair that
/// mirrored ten records while ten others remain absent has not repaired the
/// execution, and reporting on the delivery count would say it had.
pub fn repair_outcome(missing_after: usize) -> &'static str {
    if missing_after == 0 {
        "repaired"
    } else {
        "partial"
    }
}

/// Fetch the full rows for a specific set of event ids.
///
/// ⚠ Scoped by BOTH `execution_id` and the id list. The id list alone would let a
/// comparator bug on one execution pull rows belonging to another into that
/// execution's tier stream.
async fn fetch_rows(
    state: &AppState,
    execution_id: i64,
    ids: &[i64],
) -> Result<Vec<EventRow>, sqlx::Error> {
    use sqlx::Row;
    // ⚠ Mapped by hand rather than `query_as`: `EventRow` carries no `FromRow`
    // derive, and adding one to a type the write path also constructs would tie a
    // hot struct to this read.
    let rows = sqlx::query(
        "SELECT event_id, execution_id, catalog_id, event_type, status, \
                created_at AT TIME ZONE 'UTC' AS created_at, prev_event_id, \
                node_id, node_name, node_type, parent_event_id, parent_execution_id, \
                context, result, meta, error, worker_id \
           FROM noetl.event \
          WHERE execution_id = $1 AND event_id = ANY($2) \
          ORDER BY event_id",
    )
    .bind(execution_id)
    .bind(ids)
    .fetch_all(state.pools.pool_for(execution_id))
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| EventRow {
            event_id: r.get("event_id"),
            execution_id: r.get("execution_id"),
            catalog_id: r.get("catalog_id"),
            event_type: r.get("event_type"),
            status: r.get("status"),
            created_at: r.get("created_at"),
            prev_event_id: r.get("prev_event_id"),
            node_id: r.get("node_id"),
            node_name: r.get("node_name"),
            node_type: r.get("node_type"),
            parent_event_id: r.get("parent_event_id"),
            parent_execution_id: r.get("parent_execution_id"),
            context: r.get("context"),
            result: r.get("result"),
            meta: r.get("meta"),
            error: r.get("error"),
            worker_id: r.get("worker_id"),
        })
        .collect())
}

/// `POST /api/ehdb/repair/executions/{execution_id}`
pub async fn repair_execution_endpoint(
    State(state): State<AppState>,
    Path(execution_id): Path<i64>,
) -> impl IntoResponse {
    // ⚠ Records nothing. The gap counters (noetl/server#651) are the sweep's
    // observations; an operator re-running a repair must not inflate them.
    let result = repair_execution(&state, execution_id, RepairOrigin::Operator).await;
    (StatusCode::OK, Json(result.body))
}

/// Who asked for a repair (noetl/server#651 review round 2).
///
/// Decides only whether a re-send that ends `unverified` (a negative 2xx
/// receipt, which on a re-send may be the worker's dedupe reply) hints the
/// repair sweep. Nothing else about the repair differs by origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepairOrigin {
    /// `POST /api/ehdb/repair/executions/{execution_id}`. Keeps the hint: the
    /// operator may be repairing an execution outside the scan's lookback
    /// window, and the hint is its follow-up.
    Operator,
    /// `sweep_once`. No hint: this repair's own after-check against Postgres
    /// decides the pass, `sweep_once` deliberately does not re-hint a failed
    /// repair, and a hint inserted after `candidates` drained the set would
    /// re-queue the execution ahead of the scan on every later pass.
    Sweep,
}

impl RepairOrigin {
    /// The mirror's hint policy for this origin's re-send.
    pub fn unverified_hint(self) -> crate::handlers::ehdb_eventlog_mirror::UnverifiedHint {
        use crate::handlers::ehdb_eventlog_mirror::UnverifiedHint;
        match self {
            RepairOrigin::Operator => UnverifiedHint::Emit,
            RepairOrigin::Sweep => UnverifiedHint::Suppress,
        }
    }
}

/// What one repair concluded.
#[derive(Debug, Clone)]
pub struct RepairResult {
    /// The outcome label — the vocabulary of `noetl_ehdb_mirror_repair_total`.
    pub outcome: &'static str,
    /// The JSON report the endpoint returns.
    pub body: serde_json::Value,
    /// **Repairable** missing events the pre-repair check found: the
    /// comparator's missing ids minus those already known to be unmirrorable
    /// (oversize, noetl/ehdb#444). 0 when nothing was comparable, nothing was
    /// missing, or everything missing was unmirrorable. Feeds the sweep's gap
    /// counters (noetl/server#651); the endpoint ignores it.
    pub missing_before: usize,
}

impl RepairResult {
    fn new(outcome: &'static str, body: serde_json::Value, missing_before: usize) -> Self {
        Self {
            outcome,
            body,
            missing_before,
        }
    }
}

/// Repair one execution's tier coverage. **The one implementation**, shared by
/// the endpoint and the background sweep (noetl/ai-meta#342).
///
/// Returns a [`RepairResult`]: the outcome, the report, and the repairable
/// `missing_before`. The outcome string is the same vocabulary the endpoint
/// reports, so the sweep's metrics and the endpoint's JSON cannot drift into
/// describing different things.
///
/// ⚠ Extracted rather than duplicated. A second repair implementation would be a
/// second thing to keep true, on the write path of a tier that serves reads.
/// Resolve `result` references on rows about to be re-mirrored, in place.
///
/// Delegates to `events::hydrate_result_references` — the ONE hydrator, the
/// same one `rebuild_state` uses at all eight of its fold sites. A second
/// implementation here is exactly how this area accumulated four copies of one
/// Postgres read, each fixed separately (noetl/server#425, #426, #427).
///
/// `EventRow` and `Event` are different types, so this adapts rather than
/// reimplements: shells carrying only the fields the hydrator reads
/// (`result`, and `execution_id` for its warnings) go in, and the resolved
/// `result` comes back by index. Returns how many were resolved.
async fn hydrate_rows(state: &AppState, execution_id: i64, rows: &mut [EventRow]) -> usize {
    let result_store = crate::services::result_store::ResultStoreService::new(
        state.pools.pool_for(execution_id).clone(),
        state.snowflake.clone(),
    );
    let mut shells: Vec<crate::db::models::Event> = rows
        .iter()
        .map(|r| crate::db::models::Event {
            id: 0,
            event_id: r.event_id,
            execution_id: r.execution_id,
            catalog_id: r.catalog_id,
            parent_event_id: r.parent_event_id,
            parent_execution_id: r.parent_execution_id,
            event_type: r.event_type.clone(),
            node_id: r.node_id.clone(),
            node_name: r.node_name.clone(),
            node_type: r.node_type.clone(),
            status: r.status.clone(),
            context: None,
            meta: None,
            result: r.result.clone(),
            worker_id: None,
            attempt: None,
            created_at: r.created_at,
        })
        .collect();

    // `keep_refs = false`: drop the reference envelope once resolved, so the
    // row reads as inline — which is the shape the live mirror delivers.
    crate::handlers::events::hydrate_result_references(&mut shells, &result_store, false).await;

    let mut changed = 0usize;
    for (row, shell) in rows.iter_mut().zip(shells) {
        if row.result != shell.result {
            row.result = shell.result;
            changed += 1;
        }
    }
    changed
}

/// Repair one execution (see the shared-implementation note above
/// `hydrate_rows`). `origin` ([`RepairOrigin`]) only decides whether a
/// re-send that ends `unverified` hints the repair sweep: the operator endpoint
/// passes [`RepairOrigin::Operator`], `sweep_once` [`RepairOrigin::Sweep`].
pub async fn repair_execution(
    state: &AppState,
    execution_id: i64,
    origin: RepairOrigin,
) -> RepairResult {
    // Before. Inspect, never Record — see the module note on #264.
    let before = compare_execution(state, execution_id, ParityRecording::Inspect, None).await;
    let Some(report) = before.report.as_ref() else {
        return RepairResult::new(
            "not_comparable",
            json!({
                "action": "ehdb.tier.repair",
                "execution_id": execution_id.to_string(),
                "outcome": "not_comparable",
                "detail": before.detail,
            }),
            0,
        );
    };

    // noetl/ehdb#444 — an id the tier has already refused as over its frame
    // cap is reported, not re-sent. Re-sending it can never succeed, and on
    // prod it was re-sent every sweep for two days: 8 attempts, ~63 s, every
    // 2 min, each one a worker-side `unavailable` that held DEMOTED open.
    let (unmirrorable, missing) = split_unmirrorable(&report.missing_event_ids, |id| {
        crate::handlers::ehdb_eventlog_mirror::is_unmirrorable(id)
    });
    // noetl/server#651 — the REPAIRABLE gap the pre-repair check found, for the
    // sweep's gap counters: known-unmirrorable ids are excluded (they were
    // counted when refused and would repeat every pass). Every return below
    // reports this value; on the all-unmirrorable and already-complete returns
    // `missing` is empty, so they contribute 0.
    let repairable_missing_before = missing.len();
    if missing.is_empty() && !unmirrorable.is_empty() {
        return RepairResult::new(
            "unmirrorable",
            json!({
                "action": "ehdb.tier.repair",
                "execution_id": execution_id.to_string(),
                "outcome": "unmirrorable",
                "missing_before": unmirrorable.len(),
                "repaired": 0,
                "unmirrorable": unmirrorable,
                "unmirrorable_count": unmirrorable.len(),
                "detail": "every missing event was refused by the tier as over its request-frame \
                           cap; re-sending cannot succeed (noetl/ehdb#444)",
            }),
            repairable_missing_before,
        );
    }
    if missing.is_empty() {
        return RepairResult::new(
            "already_complete",
            json!({
                "action": "ehdb.tier.repair",
                "execution_id": execution_id.to_string(),
                "outcome": "already_complete",
                "missing_before": 0,
                "repaired": 0,
                "authoritative_expected": report.authoritative_expected,
                "ehdb_before": report.ehdb_count,
            }),
            repairable_missing_before,
        );
    }

    let mut rows = match fetch_rows(state, execution_id, &missing).await {
        Ok(r) => r,
        Err(e) => {
            // The gap WAS observed before the read failed, so it is reported.
            return RepairResult::new(
                "authoritative_read_failed",
                json!({
                    "action": "ehdb.tier.repair",
                    "execution_id": execution_id.to_string(),
                    "outcome": "authoritative_read_failed",
                    "detail": e.to_string(),
                }),
                repairable_missing_before,
            );
        }
    };

    // ⚠ An id the comparator called absent but that has no authoritative row is
    // UNRECOVERABLE, and is reported rather than subtracted. Silently narrowing
    // the denominator is how "the gap closed" comes to mean "the gap stopped
    // being measured".
    let unrecoverable = unrecoverable_ids(&missing, rows.iter().map(|r| r.event_id));

    // ⚠ HYDRATE FIRST (noetl/ai-meta#343).
    //
    // The comment that stood here claimed a repaired record was "byte-identical
    // to a first-delivery one". It was not, and prod proved it: the live path
    // mirrors the EventRow the writer holds in memory, whose `result` carries
    // inlined content, while this path re-reads the PERSISTED row, whose
    // `result` carries a `reference` under NOETL_PERMANENT_LOG_LEAN=true.
    //
    // So a repair closed the COUNT gap and opened a CONTENT gap, and repairing
    // again could not fix it — it rewrote the same reference. Measured on prod
    // 2026-09-12, on the two executions the #342 sweep had repaired: every
    // event still differing on `result` was in the re-mirrored set (3 of 39 and
    // 3 of 26, zero outside it), and a comparable execution that was never
    // repaired showed none. Three of each because only results over the inline
    // budget are externalised.
    //
    // Hydrating here restores the property the comment asserted.
    let hydrated = hydrate_rows(state, execution_id, &mut rows).await;
    // Delivered in THIS task, never through the live async queue
    // (noetl/ehdb#444): a repair batch that retries must not hold every live
    // execution's mirror behind it, and the after-check below only means
    // something once delivery has actually happened. Same chokepoint, same
    // payload as the live path — only the queueing differs. `origin` decides
    // whether an `unverified` re-send hints the sweep (noetl/server#651).
    crate::handlers::ehdb_eventlog_mirror::mirror_rows_background(
        state,
        &rows,
        origin.unverified_hint(),
    )
    .await;

    // After. Inspect again, for the same reason.
    let after = compare_execution(state, execution_id, ParityRecording::Inspect, None).await;
    // Ids refused as oversize during THIS repair are not "still missing for an
    // unknown reason"; they are named under `unmirrorable` instead.
    let (unmirrorable_after, missing_after, ehdb_after) = match after.report.as_ref() {
        Some(r) => {
            let (u, m) = split_unmirrorable(&r.missing_event_ids, |id| {
                crate::handlers::ehdb_eventlog_mirror::is_unmirrorable(id)
            });
            (u, m.len(), r.ehdb_count)
        }
        None => (unmirrorable.clone(), missing.len(), report.ehdb_count),
    };
    let outcome = if missing_after == 0 && !unmirrorable_after.is_empty() {
        "unmirrorable"
    } else {
        repair_outcome(missing_after)
    };

    RepairResult::new(
        outcome,
        json!({
            "action": "ehdb.tier.repair",
            "execution_id": execution_id.to_string(),
            "outcome": outcome,
            // How many re-mirrored rows carried an externalised result that had
            // to be resolved before sending. Reported because a repair that
            // closes the count and leaves content divergent looks identical to
            // a clean one from `missing_after` alone (noetl/ai-meta#343).
            "hydrated": hydrated,
            "authoritative_expected": report.authoritative_expected,
            "ehdb_before": report.ehdb_count,
            "ehdb_after": ehdb_after,
            "missing_before": missing.len(),
            "missing_after": missing_after,
            "remirrored": rows.len(),
            "unrecoverable": unrecoverable,
            "unrecoverable_count": unrecoverable.len(),
            "unmirrorable": unmirrorable_after,
            "unmirrorable_count": unmirrorable_after.len(),
        }),
        repairable_missing_before,
    )
}

/// Split missing ids into `(unmirrorable, still_to_repair)`, order kept.
fn split_unmirrorable(ids: &[i64], is_unmirrorable: impl Fn(i64) -> bool) -> (Vec<i64>, Vec<i64>) {
    ids.iter().copied().partition(|id| is_unmirrorable(*id))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The handler source WITHOUT this test module.
    ///
    /// ⚠ `include_str!` on a file pulls in the tests too, so an assertion string
    /// here becomes a match in the thing being asserted about. The first version
    /// of these gates failed for exactly that reason: `ParityRecording::Record`
    /// appears below, in the sentence forbidding it.
    fn src() -> &'static str {
        const RAW: &str = include_str!("ehdb_tier_repair.rs");
        let cut = RAW
            .find("\n#[cfg(test)]")
            .expect("this file must carry exactly one test module, at the end");
        let head = &RAW[..cut];
        assert!(
            head.len() > 2000,
            "extracted an implausibly short handler body ({} bytes) — the cut is \
             wrong and every assertion below would be vacuous",
            head.len()
        );
        head
    }

    /// ⚠⚠ Both comparisons must use `Inspect`, never `Record`.
    ///
    /// noetl/ai-meta#264: the parity endpoint used to write the very counters its
    /// own paging alert read, so investigating a divergence inflated it. A repair
    /// that recorded would do the same — and would additionally corrupt its own
    /// before/after numbers, which are the only evidence the gap closed.
    #[test]
    fn both_comparisons_are_inspect_never_record() {
        // ⚠ Count the CALL form, not raw mentions: the module doc links
        // [`ParityRecording::Inspect`], and counting that made this read 3.
        assert_eq!(
            src()
                .matches("compare_execution(state, execution_id, ParityRecording::Inspect, None)")
                .count(),
            2,
            "the before and after comparisons must BOTH be Inspect"
        );
        assert!(
            !src().contains("ParityRecording::Record"),
            "a repair must never record parity outcomes — it would inflate the \
             counters it exists to repair (#264)"
        );
    }

    /// ⚠ The repair is SCOPED: it mirrors only the ids the comparator reported.
    ///
    /// A blind full re-mirror would be correct *only because* the tier dedupe
    /// absorbs it — a guarantee borrowed from another component, on the write path
    /// of a `primary`-serving tier.
    #[test]
    fn the_repair_is_scoped_to_the_reported_absent_ids() {
        assert!(
            // noetl/ehdb#444: the comparator's ids, minus the ones the tier has
            // already refused as oversize (which are reported, not re-sent).
            src().contains("split_unmirrorable(&report.missing_event_ids"),
            "the repair set must come from the comparator's structured ids"
        );
        assert!(
            src().contains("WHERE execution_id = $1 AND event_id = ANY($2)"),
            "the fetch must be bounded by BOTH the execution and the id list; the \
             id list alone would let a comparator bug on one execution pull another \
             execution's rows into this tier stream"
        );
        assert!(
            !src().contains("fetch_all_events") && !src().contains("SELECT * FROM noetl.event"),
            "no unbounded read of the execution's log"
        );
    }

    /// ⚠ It re-uses the live mirror chokepoint rather than re-implementing one.
    #[test]
    fn it_mirrors_through_the_same_chokepoint_the_live_path_uses() {
        assert!(
            src().contains("ehdb_eventlog_mirror::mirror_rows_background("),
            "a second mirror implementation would be a second thing to keep true, \
             and a repaired record must be byte-identical to a first delivery"
        );
    }

    /// noetl/server#651 round 2 — the repair hands its origin's hint policy to
    /// the mirror, the operator endpoint is `Operator` (keeps the hint) and
    /// only the sweep is `Sweep` (no self-hint).
    #[test]
    fn the_repair_origin_decides_the_unverified_hint() {
        use crate::handlers::ehdb_eventlog_mirror::UnverifiedHint;
        assert_eq!(
            RepairOrigin::Operator.unverified_hint(),
            UnverifiedHint::Emit
        );
        assert_eq!(
            RepairOrigin::Sweep.unverified_hint(),
            UnverifiedHint::Suppress
        );

        let code = src();
        let start = code
            .find("pub async fn repair_execution(")
            .expect("repair_execution moved");
        let body = &code[start..];
        let body = &body[..body.find("\n}\n").expect("repair_execution body ends")];
        assert!(
            body.contains("origin: RepairOrigin,"),
            "repair_execution must take the origin"
        );
        let m = body
            .find("ehdb_eventlog_mirror::mirror_rows_background(")
            .expect("the repair no longer re-mirrors");
        let call = &body[m..m + body[m..].find(".await").expect("the re-mirror is awaited")];
        assert!(
            call.contains("origin.unverified_hint()"),
            "the re-mirror must use the origin's hint policy, not a fixed one"
        );

        let ep = code
            .find("pub async fn repair_execution_endpoint")
            .expect("endpoint moved");
        let ep_body = &code[ep..];
        let ep_body = &ep_body[..ep_body.find("\n}\n").expect("endpoint body ends")];
        assert!(
            ep_body.contains("repair_execution(&state, execution_id, RepairOrigin::Operator)"),
            "the operator endpoint must keep the unverified hint (RepairOrigin::Operator)"
        );
        assert!(
            !ep_body.contains("RepairOrigin::Sweep"),
            "the operator endpoint must not suppress the hint"
        );

        const SWEEP: &str = include_str!("ehdb_mirror_repair_sweep.rs");
        // Cut at the test MODULE: this file also has #[cfg(test)] items above
        // sweep_once (e.g. clear_hints), so the first #[cfg(test)] is too early.
        let sweep = SWEEP
            .split_once("\n#[cfg(test)]\nmod tests")
            .map(|(above, _)| above)
            .unwrap_or(SWEEP);
        let start = sweep
            .find("pub async fn sweep_once")
            .expect("sweep_once moved");
        let sweep_body = &sweep[start..];
        let sweep_body = &sweep_body[..sweep_body.find("\n}\n").expect("sweep_once body ends")];
        assert!(
            sweep_body.contains("repair_execution(state, *id, RepairOrigin::Sweep)"),
            "sweep_once must not re-hint its own repairs (RepairOrigin::Sweep)"
        );
        assert!(
            !sweep_body.contains("RepairOrigin::Operator"),
            "sweep_once must not use the operator's hint policy"
        );
    }

    /// noetl/ehdb#444 — a refused-as-oversize id is split out, never re-sent.
    #[test]
    fn unmirrorable_ids_are_split_out_of_the_repair_set() {
        let (u, m) = split_unmirrorable(&[5, 6, 7, 8], |id| id == 6 || id == 8);
        assert_eq!(u, vec![6, 8], "the oversize ids are named");
        assert_eq!(
            m,
            vec![5, 7],
            "only the rest is fetched and re-mirrored, in order"
        );
        let (u, m) = split_unmirrorable(&[1, 2], |_| false);
        assert!(u.is_empty());
        assert_eq!(m, vec![1, 2]);
    }

    /// noetl/ehdb#444 — the repair must not ride the live async queue: a
    /// retrying repair batch held every live execution's mirror behind it.
    #[test]
    fn the_repair_does_not_go_through_the_live_queue() {
        let code = src();
        assert!(code.len() > 2000, "repair slice too small");
        assert!(
            !code.contains("ehdb_eventlog_mirror::mirror_rows(state"),
            "the repair calls the queue-eligible live entry point again"
        );
        assert!(
            !code.contains("ehdb_eventlog_mirror_queue::"),
            "the repair must not submit to the live queue"
        );
    }

    /// noetl/server#651 — `missing_before` on the result is the REPAIRABLE
    /// count: known-unmirrorable ids are excluded, so an all-unmirrorable
    /// execution contributes no gap observation.
    #[test]
    fn the_repairable_count_excludes_unmirrorable_ids() {
        use crate::metrics::ehdb_mirror_repair_gap_increments as inc;
        let (_, m) = split_unmirrorable(&[5, 6, 7], |id| id == 6);
        assert_eq!(inc(m.len()), (1, 2), "two repairable of three missing");
        let (u, m) = split_unmirrorable(&[6, 8], |_| true);
        assert_eq!(u.len(), 2);
        assert_eq!(inc(m.len()), (0, 0), "all-unmirrorable adds nothing");
        let (_, m) = split_unmirrorable(&[], |_| false);
        assert_eq!(inc(m.len()), (0, 0));
    }

    /// Every return reports the same repairable count (or 0 before it exists),
    /// so the sweep cannot read a different `missing_before` depending on
    /// which return it took.
    #[test]
    fn every_return_reports_the_repairable_count() {
        let code = src();
        let start = code
            .find("pub async fn repair_execution(")
            .expect("repair_execution moved");
        let body = &code[start..];
        let body = &body[..body.find("\n}\n").expect("repair_execution body ends")];
        assert!(body.contains("let repairable_missing_before = missing.len();"));
        let constructed = body.matches("RepairResult::new(").count();
        assert_eq!(
            constructed, 5,
            "expected the five returns of repair_execution"
        );
        // One return (not_comparable) precedes the comparison and reports 0;
        // the other four report the repairable count.
        assert_eq!(
            body.matches("repairable_missing_before,").count(),
            4,
            "a return after the split does not report the repairable count"
        );
        // The endpoint ignores it.
        let ep = code
            .find("pub async fn repair_execution_endpoint")
            .expect("endpoint moved");
        let ep_body = &code[ep..];
        let ep_body = &ep_body[..ep_body.find("\n}\n").expect("endpoint body ends")];
        assert!(
            !ep_body.contains("record_"),
            "the operator endpoint must record no metrics"
        );
    }

    #[test]
    fn unrecoverable_ids_are_reported_not_subtracted() {
        let missing = vec![1_i64, 2, 3, 4];
        let fetched = vec![1_i64, 3];
        let gone = unrecoverable_ids(&missing, fetched.into_iter());
        assert_eq!(gone, vec![2, 4], "ids with no authoritative row are named");

        assert!(
            unrecoverable_ids(&missing, missing.clone().into_iter()).is_empty(),
            "nothing is unrecoverable when every row came back"
        );
        assert_eq!(
            unrecoverable_ids(&[], std::iter::empty()),
            Vec::<i64>::new()
        );
    }

    /// ⚠ `repaired` is keyed on what is still missing, not on what was delivered.
    #[test]
    fn the_outcome_is_keyed_on_the_after_count() {
        assert_eq!(repair_outcome(0), "repaired");
        assert_eq!(
            repair_outcome(1),
            "partial",
            "one still-absent event means the execution is not repaired, however \
             many records were delivered"
        );
        assert_eq!(repair_outcome(999), "partial");
    }

    /// ⚠ Idempotence is INHERITED, and the comment saying so must stay.
    ///
    /// A re-run re-mirrors the same ids; they land as dedupes because the tier now
    /// carries `event_id`. If that property were ever removed from the tier this
    /// endpoint would start duplicating, so the dependency is stated where the
    /// repair is, not left implicit.
    #[test]
    fn idempotence_is_documented_as_inherited_from_the_tier_dedupe() {
        assert!(
            src().contains("idempotent by") && src().contains("construction, not by bookkeeping"),
            "the repair must state that its idempotence comes from the tier dedupe"
        );
    }

    /// ⭐ **The repair must hydrate BEFORE it re-mirrors.**
    ///
    /// The live mirror sends the `EventRow` the writer holds in memory, whose
    /// `result` carries inlined content. This path re-reads the PERSISTED row,
    /// whose `result` carries a `reference` under
    /// `NOETL_PERMANENT_LOG_LEAN=true`. Without hydration a repair therefore
    /// closes the COUNT gap and opens a CONTENT gap — and repairing again
    /// cannot fix it, because it rewrites the same reference.
    ///
    /// Prod, 2026-09-12, on the two executions the noetl/ai-meta#342 sweep had
    /// repaired: every event still differing on `result` was in the re-mirrored
    /// set — 3 of 39 and 3 of 26, **zero outside it** — while a comparable
    /// execution that was never repaired showed none.
    #[test]
    fn the_repair_hydrates_before_it_remirrors() {
        let code: String = src()
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let h = code
            .find("hydrate_rows(state, execution_id, &mut rows)")
            .expect(
                "the repair no longer hydrates — a repaired record is NOT \
                 byte-identical to a first delivery, and the count gap closing \
                 will hide a content gap that repair cannot clear",
            );
        let m = code
            .find("mirror_rows_background(")
            .expect("the repair no longer re-mirrors");
        assert!(
            h < m,
            "hydration must run BEFORE the re-mirror; after it, the rows have \
             already gone to the tier carrying references"
        );
    }

    /// It must delegate to the ONE hydrator, not grow a second copy.
    ///
    /// This area accumulated FOUR copies of a single Postgres read, each fixed
    /// separately as it was discovered (noetl/server#425, #426, #427). A
    /// hand-rolled reference resolver here would be the fifth copy of that
    /// mistake in a different shape.
    #[test]
    fn the_repair_reuses_the_one_hydrator() {
        let code: String = src()
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            code.contains("events::hydrate_result_references("),
            "the repair does not call the shared hydrator"
        );
        assert!(
            !code.contains("parse_noetl_ref("),
            "the repair is resolving references itself instead of delegating — \
             that is a second implementation of the rule"
        );
        assert!(
            code.contains("&result_store, false)"),
            "the repair must hydrate with keep_refs=false so the row reads as \
             INLINE, which is the shape the live mirror delivers; keeping the \
             envelope reproduces the divergence this fixes"
        );
    }

    /// The count must be reported, not merely computed.
    ///
    /// A repair that closes `missing_after` while leaving content divergent
    /// reads identically to a clean one from the outcome alone — which is how
    /// this went unnoticed through an entire session of #342 follow-up.
    #[test]
    fn the_repair_reports_how_many_rows_it_hydrated() {
        let code: String = src()
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            code.contains("\"hydrated\": hydrated"),
            "the hydrated count is computed but not reported"
        );
    }
}
