//! **Durable mirror repair** — make a dropped batch recoverable instead of lost
//! (noetl/ai-meta#342).
//!
//! # The loss this closes
//!
//! The mirror retries a failed delivery seven times over ~63 s and then records
//! `dropped`, logs the `event_id`s, and **returns**. Nothing retries afterwards,
//! and the endpoint the log names (`POST /api/ehdb/repair/executions/{id}`) had
//! **no caller anywhere in the tree**. Measured on prod over 8 h: `mirrored 237
//! / recovered 256 / dropped 323` events — **39.6% of what the mirror was handed
//! was lost permanently**, against a relay backed by a *single* endpoint pod
//! whose restart outlasts the retry budget.
//!
//! # Why a sweep, and not a durable queue
//!
//! ⭐ **The gap is its own pending-work record.** Postgres is authoritative and
//! the tier is a mirror, so "which events are missing" is *derivable at any time*
//! by comparing the two. That makes a sweep durable in the way that matters:
//!
//! * it survives a server restart, which an in-memory queue does not;
//! * it survives the repair itself failing — the gap is still there next pass;
//! * it needs **no new storage**, so no schema decision and nothing to migrate.
//!
//! A durable queue would add a second source of truth about work that is already
//! implied by the data. The hint set below is a latency optimisation on top, not
//! the correctness mechanism: correctness does not depend on remembering.
//!
//! # Bounds
//!
//! Unbounded repair on a `primary`-serving tier is its own hazard. Every pass is
//! capped in executions examined and repairs attempted, and the whole thing is
//! behind [`SWEEP_ENV`], default **off** — so it deploys inert and arming is a
//! separate, reversible step.
//!
//! ⚠ This repairs the **tier only**. Postgres is authoritative and is never
//! written here; the repair reads it and re-mirrors through the same
//! `mirror_rows` chokepoint the live path uses.

use std::collections::BTreeSet;
use std::sync::Mutex;
use std::time::Duration;

use crate::handlers::ehdb_tier_repair::{self, RepairOrigin};
use crate::state::AppState;

/// Arm the background repair sweep. Default **off**.
pub const SWEEP_ENV: &str = "NOETL_EHDB_MIRROR_REPAIR_SWEEP";
/// Seconds between passes.
pub const INTERVAL_ENV: &str = "NOETL_EHDB_MIRROR_REPAIR_INTERVAL_SECS";
/// Maximum executions repaired per pass.
pub const MAX_PER_PASS_ENV: &str = "NOETL_EHDB_MIRROR_REPAIR_MAX_PER_PASS";
/// How far back the scan looks for executions to check.
pub const LOOKBACK_ENV: &str = "NOETL_EHDB_MIRROR_REPAIR_LOOKBACK_MINS";

const DEFAULT_INTERVAL_SECS: u64 = 120;
const DEFAULT_MAX_PER_PASS: usize = 25;
const DEFAULT_LOOKBACK_MINS: i64 = 180;
/// Hint-set ceiling. Bounded so a relay outage cannot grow it without limit;
/// anything evicted is still found by the scan, because the gap is the record.
const HINT_CAPACITY: usize = 4096;

/// Executions a drop was just observed for — a **latency hint**, not the
/// correctness mechanism.
///
/// ⚠ Deliberately in-memory and lossy. If the process dies, or the set
/// overflows, the scan still finds the gap. Making this durable would create a
/// second source of truth about work the data already implies.
static HINTS: Mutex<BTreeSet<i64>> = Mutex::new(BTreeSet::new());

/// Is the sweep armed, given the raw env value? **Pure**, so the default is
/// testable without touching process env.
///
/// ⚠ Extracted because the original test was a tautology: it asserted only that
/// the parse agreed with the env, which is satisfied by *any* parse — including
/// one armed by default. A mutation flipping the default survived it.
pub fn sweep_armed(raw: Option<&str>) -> bool {
    matches!(raw.map(str::trim), Some("true"))
}

pub fn sweep_enabled() -> bool {
    sweep_armed(std::env::var(SWEEP_ENV).ok().as_deref())
}

fn env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .filter(|v| *v > 0)
        .unwrap_or(default)
}

pub fn interval() -> Duration {
    Duration::from_secs(env_u64(INTERVAL_ENV, DEFAULT_INTERVAL_SECS))
}

pub fn max_per_pass() -> usize {
    env_u64(MAX_PER_PASS_ENV, DEFAULT_MAX_PER_PASS as u64) as usize
}

pub fn lookback_mins() -> i64 {
    env_u64(LOOKBACK_ENV, DEFAULT_LOOKBACK_MINS as u64) as i64
}

/// Record that an execution just lost (or may have lost) a mirror batch.
///
/// Called from the mirror's live terminal-drop and `unverified` paths, from an
/// operator-triggered repair's re-send that ends `unverified`, and
/// (pre-existing) from a background re-send that ends `dropped`, so the repair
/// happens in seconds rather than waiting for the next scan to notice. A
/// re-send from a repair `sweep_once` itself invoked does not hint on
/// `unverified` (noetl/server#651; see
/// [`crate::handlers::ehdb_eventlog_mirror::UnverifiedHint`]).
pub fn hint(execution_id: i64) {
    if let Ok(mut g) = HINTS.lock() {
        insert_hint(&mut g, execution_id);
        crate::metrics::set_ehdb_mirror_repair_pending(g.len() as u64);
    }
}

/// Insert a hint, respecting [`HINT_CAPACITY`].
///
/// Extracted so tests can exercise the same rules on a private set and not race
/// the process-global [`HINTS`].
fn insert_hint(set: &mut BTreeSet<i64>, execution_id: i64) {
    if set.len() >= HINT_CAPACITY {
        return;
    }
    set.insert(execution_id);
}

fn take_hints(limit: usize) -> Vec<i64> {
    let Ok(mut g) = HINTS.lock() else {
        return Vec::new();
    };
    let taken = take_hints_from(&mut g, limit);
    crate::metrics::set_ehdb_mirror_repair_pending(g.len() as u64);
    taken
}

/// Drain up to `limit` hinted ids (lowest first; the set is ordered).
fn take_hints_from(set: &mut BTreeSet<i64>, limit: usize) -> Vec<i64> {
    let taken: Vec<i64> = set.iter().copied().take(limit).collect();
    for id in &taken {
        set.remove(id);
    }
    taken
}

/// Current hint-set size — exposed for tests.
pub fn pending_hints() -> usize {
    HINTS.lock().map(|g| g.len()).unwrap_or(0)
}

/// Is this execution currently hinted — tests only.
#[cfg(test)]
pub fn is_hinted(execution_id: i64) -> bool {
    HINTS
        .lock()
        .map(|g| g.contains(&execution_id))
        .unwrap_or(false)
}

/// Clear the hint set — tests only.
#[cfg(test)]
pub fn clear_hints() {
    if let Ok(mut g) = HINTS.lock() {
        g.clear();
    }
}

/// Executions worth checking this pass: the hinted ones first, then a bounded
/// scan of recent executions.
///
/// ⚠ Hints first on purpose. They are the executions *known* to have lost
/// events; the scan is the backstop that makes forgetting survivable.
pub async fn candidates(state: &AppState, limit: usize) -> Vec<i64> {
    let mut out = take_hints(limit);
    if out.len() >= limit {
        return out;
    }
    let seen: BTreeSet<i64> = out.iter().copied().collect();
    let remaining = (limit - out.len()) as i64;
    let rows = sqlx::query_scalar::<_, i64>(
        r#"
        SELECT DISTINCT execution_id
        FROM noetl.event
        WHERE created_at > now() - ($1 || ' minutes')::interval
        ORDER BY execution_id DESC
        LIMIT $2
        "#,
    )
    .bind(lookback_mins().to_string())
    .bind(remaining)
    // ⚠ The scan runs on ONE pool. Prod runs single-pool (the boot log says
    // "falling back to single-pool mode"), so this covers everything today —
    // but under real sharding this scan sees one shard's rows. The hint path
    // is not shard-limited, and the repair itself uses `pool_for(execution_id)`,
    // so the gap is a scan-coverage limit, not a correctness one. Stated rather
    // than left for someone to discover.
    .fetch_all(state.pools.pool_for(0))
    .await
    .unwrap_or_default();
    for id in rows {
        if !seen.contains(&id) {
            out.push(id);
        }
    }
    out
}

/// One pass. Returns `(examined, repaired)`.
pub async fn sweep_once(state: &AppState) -> (usize, usize) {
    let limit = max_per_pass();
    let ids = candidates(state, limit).await;
    let mut repaired = 0usize;
    for id in &ids {
        // noetl/server#651 — `Sweep`: a re-send that ends `unverified` does not
        // hint, so this repair cannot re-queue itself ahead of the scan (see
        // the not-re-hinted note below; this repair's after-check decides).
        let result = ehdb_tier_repair::repair_execution(state, *id, RepairOrigin::Sweep).await;
        let outcome = result.outcome;
        crate::metrics::record_ehdb_mirror_repair(outcome);
        // noetl/server#651 — the gap the pre-repair check found, before the
        // repair touched it. Recorded HERE only, never by the operator
        // endpoint, and `candidates` already de-duplicates hinted vs scanned
        // ids within a pass, so each candidate is one observation per pass.
        crate::metrics::record_ehdb_mirror_repair_gap_observation(result.missing_before);
        if outcome == "repaired" {
            repaired += 1;
        }
        // ⚠ An execution that did NOT repair is deliberately not re-hinted here.
        // Re-hinting a permanently unrecoverable execution would spin the sweep
        // on it forever and crowd out real work; the scan will offer it again on
        // its own while it remains in the lookback window.
    }
    (ids.len(), repaired)
}

/// Spawn the background sweep. A no-op when the flag is not armed.
pub fn spawn(state: AppState) {
    if !sweep_enabled() {
        tracing::info!(
            target: "noetl_server::ehdb_mirror_repair",
            "mirror repair sweep NOT armed ({SWEEP_ENV} != true)"
        );
        return;
    }
    let every = interval();
    tracing::info!(
        target: "noetl_server::ehdb_mirror_repair",
        interval_secs = every.as_secs(),
        max_per_pass = max_per_pass(),
        lookback_mins = lookback_mins(),
        "mirror repair sweep ARMED"
    );
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(every);
        loop {
            ticker.tick().await;
            let (examined, repaired) = sweep_once(&state).await;
            if repaired > 0 {
                tracing::warn!(
                    target: "noetl_server::ehdb_mirror_repair",
                    examined, repaired,
                    "mirror repair sweep closed tier gaps"
                );
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// This module's source, without its own tests.
    ///
    /// ⚠ `include_str!` pulls the test module in too, so a needle written here
    /// becomes a match in the thing being asserted about.
    fn src() -> &'static str {
        const RAW: &str = include_str!("ehdb_mirror_repair_sweep.rs");
        // ⚠ Cut at the test MODULE, not at the first `#[cfg(test)]`. This file
        // also has a `#[cfg(test)] pub fn clear_hints()` about a third of the way
        // down, and cutting there truncated the slice before `sweep_once` — so
        // the positive assertions failed and the negative ones were vacuous.
        // The same shape as a `non_test()` helper that cut thousands of lines
        // early and reported green on zero bytes.
        let cut = RAW
            .find("\n#[cfg(test)]\nmod tests")
            .expect("exactly one test module, at the end");
        let head = &RAW[..cut];
        // Floor raised: the old 2000 was low enough that the truncated slice
        // still passed it. A guard that cannot detect its own bad extraction is
        // not a guard.
        assert!(
            head.len() > 5000,
            "implausibly short slice ({} bytes) — every assertion below would be \
             vacuous",
            head.len()
        );
        head
    }

    /// [`src`] with comment lines removed.
    ///
    /// ⚠ Needed because a doc comment naming a function reads as a call to it.
    /// `the_sweep_reuses_...` failed on its own module doc, which explains that
    /// the repair "re-mirrors through the same `mirror_rows` chokepoint" — prose
    /// about not calling something matched as calling it.
    fn code_only() -> String {
        src()
            .lines()
            .filter(|l| {
                let t = l.trim_start();
                !(t.starts_with("//") || t.starts_with("///") || t.starts_with("//!"))
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Arming is opt-in, so the fix deploys inert — and ONLY the exact string
    /// arms it.
    ///
    /// ⚠ Tests the pure parse, not the process env. The previous version
    /// asserted the parse "agreed with the env", which any parse satisfies; a
    /// mutation arming the sweep by default survived it.
    #[test]
    fn the_sweep_is_off_unless_explicitly_armed() {
        assert!(
            !sweep_armed(None),
            "an unset flag must NOT arm the sweep — the fix has to deploy inert"
        );
        assert!(sweep_armed(Some("true")), "the exact string must arm it");
        assert!(
            sweep_armed(Some("  true  ")),
            "surrounding space is trimmed"
        );
        for v in ["1", "yes", "TRUE", "True", "on", "", "false", "tier"] {
            assert!(
                !sweep_armed(Some(v)),
                "{v:?} must not arm the sweep — only the exact string \"true\""
            );
        }
    }

    /// Hints dedupe and are bounded.
    ///
    /// ⚠ Bounded on purpose: a relay outage hints once per dropped batch, and an
    /// unbounded set would grow with the outage. Overflow is safe precisely
    /// because the hint is not the correctness mechanism.
    ///
    /// This exercises [`insert_hint`] / [`take_hints_from`] on a *private* set.
    /// The previous version mutated the process-global [`HINTS`] and asserted
    /// `pending_hints() == 7` after inserting 10 and draining 3. Other tests
    /// (event-log drop paths) call [`hint`] in parallel, so the count was
    /// sometimes 8. Merging every `HINTS` assertion into one test was not
    /// enough: the drop-path tests live in another module.
    #[test]
    fn hints_dedupe_drain_and_respect_the_pass_limit() {
        let mut hints = BTreeSet::new();
        insert_hint(&mut hints, 11);
        insert_hint(&mut hints, 11);
        insert_hint(&mut hints, 22);
        assert_eq!(hints.len(), 2, "the same execution must hint once");

        let taken = take_hints_from(&mut hints, 10);
        assert_eq!(taken.len(), 2);
        assert!(hints.is_empty(), "taking must drain");

        // Two-sided: draining an empty set is not an error and yields nothing.
        assert!(take_hints_from(&mut hints, 10).is_empty());

        // The pass limit: one pass must not exceed its budget.
        for i in 0..10 {
            insert_hint(&mut hints, i);
        }
        let taken = take_hints_from(&mut hints, 3);
        assert_eq!(taken.len(), 3, "must not exceed the pass budget");
        assert_eq!(hints.len(), 7, "the rest stay for the next pass");

        // The ceiling. A relay outage hints once per dropped batch, so an
        // unbounded set would grow with the outage. Safe to bound precisely
        // because the hint is not the correctness mechanism — anything refused
        // here is still found by the scan.
        hints.clear();
        for i in 0..(HINT_CAPACITY as i64 + 50) {
            insert_hint(&mut hints, i);
        }
        assert_eq!(
            hints.len(),
            HINT_CAPACITY,
            "the hint set must stop at its ceiling — and must actually have \
             filled, or the bound is not what stopped it"
        );
    }

    /// ⚠⚠ The terminal drop must hint the sweep.
    ///
    /// This is the whole fix. Before it, the drop path recorded a counter, logged
    /// the event_ids, and returned — and the endpoint the log named had **no
    /// caller anywhere in the tree**, so the events were simply gone.
    #[test]
    fn the_terminal_drop_hints_the_sweep() {
        const MIRROR: &str = include_str!("ehdb_eventlog_mirror.rs");
        let code = MIRROR
            .split_once("\n#[cfg(test)]")
            .map(|(above, _)| above)
            .unwrap_or(MIRROR);
        assert!(code.len() > 5000, "mirror slice too small: {}", code.len());
        let at = code
            .find(r#"record_ehdb_eventlog_mirror("dropped", count)"#)
            .expect("the terminal drop site moved — extraction broke");
        let window: String = code[at..].chars().take(900).collect();
        assert!(
            window.contains("ehdb_mirror_repair_sweep::hint("),
            "the terminal drop does not hint the repair sweep — a dropped batch \
             would be permanently lost again (noetl/ai-meta#342)"
        );
    }

    /// One repair implementation, shared.
    ///
    /// A second repair path would be a second thing to keep true on the write
    /// path of a tier that serves reads.
    #[test]
    fn the_sweep_reuses_the_endpoints_repair_and_does_not_reimplement_it() {
        assert!(
            code_only().contains("ehdb_tier_repair::repair_execution("),
            "the sweep must call the shared repair"
        );
        assert!(
            !code_only().contains("mirror_rows("),
            "the sweep must not re-mirror directly — that would bypass the \
             scoped/non-inflating/honest guarantees the repair holds"
        );
        assert!(
            !code_only().contains("ParityRecording::Record"),
            "the sweep must never record parity outcomes — it would inflate the \
             counters it exists to repair (noetl/ai-meta#264)"
        );
    }

    /// noetl/server#651 — the sweep, and only the sweep, records the gap
    /// counters, from the repairable `missing_before` the repair returns.
    #[test]
    fn the_sweep_records_the_gap_observation_and_the_endpoint_does_not() {
        let code = code_only();
        let start = code
            .find("pub async fn sweep_once")
            .expect("sweep_once moved — extraction broke");
        let body = &code[start..];
        let body = &body[..body.find("\n}\n").expect("sweep_once body ends")];
        assert!(
            body.contains("record_ehdb_mirror_repair_gap_observation(result.missing_before)"),
            "sweep_once must record the pre-repair gap observation"
        );

        const REPAIR: &str = include_str!("ehdb_tier_repair.rs");
        let repair_code = REPAIR
            .split_once("\n#[cfg(test)]")
            .map(|(above, _)| above)
            .unwrap_or(REPAIR);
        assert!(repair_code.len() > 2000, "repair slice too small");
        assert!(
            repair_code.contains("pub async fn repair_execution_endpoint"),
            "the endpoint moved — the negative assertion below would be vacuous"
        );
        assert!(
            !repair_code.contains("record_ehdb_mirror_repair_gap_observation")
                && !repair_code.contains("ehdb_mirror_repair_gaps_detected_total")
                && !repair_code.contains("ehdb_mirror_repair_missing_events_detected_total"),
            "the repair/endpoint must not record the gap counters — an operator \
             re-running a repair would inflate the sweep's observations"
        );
    }

    /// The counting rule: nothing for a clean candidate, one gap and N events
    /// for a candidate with N repairable missing events.
    #[test]
    fn gap_increments_follow_the_repairable_count() {
        use crate::metrics::ehdb_mirror_repair_gap_increments as inc;
        assert_eq!(inc(0), (0, 0), "no missing event, no observation");
        assert_eq!(inc(1), (1, 1));
        assert_eq!(inc(3), (1, 3), "one gap, three missing events");
    }

    /// Recording moves the counters by exactly the increments (deltas, since
    /// the counters are process-global; only `sweep_once` records them and no
    /// test drives it, so nothing races these reads).
    #[test]
    #[serial_test::serial]
    fn recording_a_gap_observation_moves_both_counters() {
        let gaps = || crate::metrics::ehdb_mirror_repair_gaps_detected_total().get();
        let events = || crate::metrics::ehdb_mirror_repair_missing_events_detected_total().get();
        let (g0, e0) = (gaps(), events());
        crate::metrics::record_ehdb_mirror_repair_gap_observation(0);
        assert_eq!((gaps() - g0, events() - e0), (0, 0));
        crate::metrics::record_ehdb_mirror_repair_gap_observation(3);
        assert_eq!((gaps() - g0, events() - e0), (1, 3));
    }

    /// Both counters render before the first pass.
    #[test]
    fn the_gap_counters_are_pinned() {
        crate::metrics::pin_ehdb_mirror_repair_outcomes();
        let text = crate::metrics::gather_text().expect("metrics render");
        for name in [
            "noetl_ehdb_mirror_repair_gaps_detected_total",
            "noetl_ehdb_mirror_repair_missing_events_detected_total",
        ] {
            assert!(
                text.lines().any(|l| l.starts_with(name)),
                "{name} is not rendered before the first sweep pass"
            );
        }
    }

    /// Postgres is authoritative and is never written by the repair path.
    #[test]
    fn the_sweep_never_writes_postgres() {
        // ⚠ Match SQL SHAPES, not bare words. `"INSERT"` alone matched
        // `BTreeSet::insert` and failed this test on a data-structure call.
        let sql = code_only().to_uppercase();
        for forbidden in [
            "INSERT INTO",
            "UPDATE NOETL.",
            "DELETE FROM",
            "TRUNCATE",
            "INSERT_EVENT(",
        ] {
            assert!(
                !sql.contains(forbidden),
                "the sweep must never write the authoritative log; found {forbidden:?}"
            );
        }
        // Positive control: the one authoritative access IS present, so the
        // negatives above are not passing because the slice is empty.
        assert!(
            code_only().contains("SELECT DISTINCT execution_id"),
            "the candidate read is missing — the negative assertions above would \
             then be vacuous"
        );
    }

    /// The pinned label set must be exactly what the repair can return.
    ///
    /// ⚠ A pinned set that omits one value reintroduces the absent-series bug on
    /// that value alone, while the rest read 0 and look complete. The first draft
    /// of this set carried `incomplete`; the code returns **`partial`**.
    #[test]
    fn every_repair_outcome_is_pinned() {
        const REPAIR: &str = include_str!("ehdb_tier_repair.rs");
        let code = REPAIR
            .split_once("\n#[cfg(test)]")
            .map(|(above, _)| above)
            .unwrap_or(REPAIR);
        assert!(code.len() > 2000, "repair slice too small");
        for outcome in crate::metrics::EHDB_MIRROR_REPAIR_OUTCOMES {
            assert!(
                code.contains(&format!("\"{outcome}\"")),
                "pinned outcome {outcome:?} is never produced by the repair — the \
                 pinned set and the code have drifted"
            );
        }
        // The other direction: the two literals `repair_outcome` returns must
        // both be pinned, or a real outcome is invisible.
        for produced in ["repaired", "partial"] {
            assert!(
                crate::metrics::EHDB_MIRROR_REPAIR_OUTCOMES.contains(&produced),
                "{produced:?} is returned but not pinned"
            );
        }
    }
}
