//! Systemic non-convergence sweep (refs
//! [#227](https://github.com/noetl/ai-meta/issues/227) part B).
//!
//! ## What this is for, and why the orphan sweep is not enough
//!
//! [`crate::handlers::orphan_sweep`] (#171) terminates exactly one shape: a
//! command that was **claimed** by a worker which then died.  That is the
//! zombie it was built for, and it handles it correctly.  It is blind to every
//! other way an execution stops converging, for two structural reasons:
//!
//! 1. its predicate requires an outstanding `command.claimed`, and
//! 2. its candidate scan is bounded to a 48h lookback.
//!
//! A census of `shastaratech-noetl-prod` on 2026-08-04 found **3359**
//! executions with a start event and no terminal event, the oldest 160 days
//! old.  Sampling them turns up four unrelated causes, only one of which the
//! orphan sweep can even see:
//!
//! | shape | last event | orphan sweep sees it? |
//! | :-- | :-- | :-- |
//! | all branches evaluated false, no successor issued | `step.skipped` | no — no claim |
//! | command issued, never claimed | `command.issued` | no — no claim |
//! | already cancelled, mis-projected as RUNNING | `execution.cancelled` | no — and must not |
//! | history bulk-imported from another cluster | anything | no — and never will |
//!
//! That last row is the largest cohort: 1699 of the 3359 share a single
//! `ingest_time` to the microsecond (2026-05-18 04:31:47.130085), the
//! `noetl-demo-19700101` → `shastaratech-noetl-prod` migration loading 570,623
//! events in one transaction.  Those executions were already non-terminal in
//! the *source* cluster.  Importing an event log cannot resurrect an in-flight
//! execution — there is no command, no worker, no bus entry, only history — so
//! they are non-convergent by construction and no runtime repair will ever move
//! them.
//!
//! ## The predicate: progress, not shape
//!
//! Because the causes are unrelated, keying on any one of them would clear
//! almost none of the backlog.  This sweep keys on the one thing they share:
//! **the execution's watermark has stopped moving and nothing can move it.**
//!
//! An execution is eligible only when **all** of the following hold.  Each is a
//! separate `AND`; there is no scoring, no heuristic weighting, no "two out of
//! three".
//!
//! 1. **It has started and has no terminal event** — no `playbook.completed`,
//!    `playbook.failed`, `playbook.cancelled` (or their legacy `playbook_*`
//!    spellings).
//! 2. **Its watermark is stale** — the newest event of *any* type on the
//!    execution is older than `nonconvergence_grace_secs` (default 24h).  This
//!    is the forward-progress signal: an execution that emitted anything at all
//!    recently is, by definition, converging.
//! 3. **No live worker holds it** — if the execution has an outstanding
//!    `command.claimed` (no matching `command.completed` / `command.failed`)
//!    whose owner is in the live set, it is skipped unconditionally.  This is
//!    #171's "never fail live work" guard, reused verbatim and *not* relaxed.
//! 4. **It is not parked awaiting an external callback** — see §Callbacks.
//! 5. **It was not already cancelled** — an execution carrying
//!    `execution.cancelled` is left alone; it needs the status projection
//!    fixed, not a `playbook.failed` written over the top of a deliberate
//!    cancellation.
//! 6. **Its parent is not still progressing** — a child execution whose parent
//!    has emitted an event inside the grace period is left alone. 2919 of the
//!    3258 executions eligible on prod are children, so this is the common
//!    shape; a parent mid-flight may still drive the child it is waiting on,
//!    and terminating it would be failing work another live execution owns.
//!
//! ## Callbacks: the case that would otherwise be terminated wrongly
//!
//! The execution model explicitly allows a step to park indefinitely while an
//! external system works (`agents/rules/execution-model.md`, "Callback / hook
//! rule").  On that path the worker returns and frees its slot *without*
//! emitting `call.done`; the terminal arrives later from
//! `POST /api/internal/container-callback/…`.
//!
//! From the event log alone, a healthy execution parked on a 6-hour callback is
//! **indistinguishable** from one whose DAG ran out of successors: both have a
//! `command.completed`, no outstanding claim, and an arbitrarily old watermark.
//! Condition 3 does not save it, because there is no claim to check.  A naive
//! staleness predicate would terminate healthy work here — this is the sweep's
//! sharpest edge.
//!
//! So the worker now stamps `pending_callback: true` into the `command.completed`
//! it emits on that path (`repos/worker/src/executor/command.rs`): a positive
//! signal, not an inference.  Condition 4 is decided from it in two stages:
//!
//! 1. **Shortlist (SQL).**  The candidate query flags an execution that has
//!    *ever* parked, i.e. any `command.completed` carrying the marker.
//! 2. **Replay.**  For a flagged candidate only, the full event history is
//!    folded with the orchestrator's own `WorkflowState`, and the execution is
//!    excluded while any step still waits ([`step_awaits_callback`]).
//!
//! SQL alone cannot decide it.  A container callback names only its step, not
//! its command, so "a `call.done` followed the park" is also true when one loop
//! iteration was called back and its siblings still wait.  Which commands are
//! still outstanding depends on redeliveries, loop re-entry and, in a loop,
//! callbacks stored before their park, all of which the fold accounts for.
//!
//! The fold remembers an early callback only for loops.  A plain step whose
//! callback sorts before its park (by `event_id`) still reads as parked, so the
//! sweep keeps exempting it, consistent with the fold.
//!
//! Doubt means parked: if the history cannot be loaded or folded, or holds an
//! event newer than the grace cutoff (it moved after the candidate query), the
//! candidate is skipped this tick and looked at again on the next one.
//!
//! Executions that predate the marker cannot carry it.  That is acceptable
//! today and the reason is measurable, not hopeful: prod contains **zero**
//! events mentioning `pending_callback` and one mentioning a container job
//! handle, because `Tool::Container` is the only producer and it is effectively
//! unused (see [#186](https://github.com/noetl/ai-meta/issues/186)).  Should
//! that change, the marker is already in place for everything emitted from now
//! on.
//!
//! ## What this sweep deliberately does NOT do
//!
//! * It does not terminate an execution held by a live worker.  The user-facing
//!   ask was to distinguish "held by a live worker but provably stuck" from
//!   "held by a live worker and progressing".  **That is not provable today.**
//!   The only per-command progress signal that ever existed,
//!   `command.heartbeat`, was emitted by the retired Python worker; the newest
//!   one on prod is dated 2026-05-23 and the Rust worker emits none.  Worker
//!   liveness in `noetl.runtime` is pool-level, not command-level, so it cannot
//!   answer the question either.  Rather than approximate a proof with a
//!   timeout, the timeout is exposed as `nonconvergence_stuck_claim_secs`,
//!   **default 0 = off**, and documented as a timeout.  Reinstating a
//!   per-command progress signal is the honest prerequisite.
//! * It does not re-queue anything.  Like #171 it terminates, so no
//!   side-effecting step is ever re-executed.
//! * It does not delete or update a single row.  `noetl.event` is append-only;
//!   the sweep appends one `playbook.failed` and nothing else.
//!
//! ## Performance
//!
//! The hard requirement is **zero added synchronous cost on the hot path**.
//! Nothing here touches publish, append, claim, ack or dispatch: it is a
//! background task on its own interval (default 300s), exactly like #171.
//!
//! The candidate query is written candidate-first, the shape #62 established:
//! stage `starts` picks executions from the `event_type` index (~11k start
//! events, not the 966k-row table), the terminal-existence check rides
//! `idx_event_exec_type (execution_id, event_type, event_id DESC)`, and the
//! per-execution watermark / claim / callback lookups are `LATERAL` probes over
//! `idx_event_execution_id` on an already-bounded candidate set.  There is no
//! aggregate over the full table.
//!
//! Replay adds one full-history load and fold per owned candidate that ever
//! parked, on every tick it stays a candidate.  These run one after another,
//! before the tick's first termination; `nonconvergence_sweep_scan_limit` (per
//! shard) bounds how many.  Executions that never parked are not replayed.
//!
//! ## Safety posture
//!
//! Flag-gated, **default off** (`NOETL_NONCONVERGENCE_SWEEP_ENABLED`); the task
//! spawns, logs once and returns, so default behaviour is byte-identical.
//! Rate-limited per tick.  Affinity-filtered so only the owning replica acts.
//! Terminates through [`crate::handlers::event_write::emit_event`], so #103
//! sole-writer ordering and #118 idempotent-terminal dedup both hold and two
//! replicas racing the same execution collapse to one terminal.  No state is
//! carried between ticks, so rollback is flipping the flag.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use noetl_orchestrate_core::state::{StepInfo, StepState, WorkflowState};
use tracing::{info, warn};

use crate::db::models::Event;
use crate::db::{DbPool, DbPoolMap};
use crate::error::AppResult;
use crate::handlers::ehdb_projection_fold::{events_from_postgres, FoldRefusal};
use crate::state::AppState;

/// One execution whose watermark has stopped moving, with everything the
/// disposition decision needs.  Assembled by [`confirmed_candidates`]; judged by
/// [`plan_dispositions`], which is pure.
#[derive(Debug, Clone)]
pub(crate) struct StalledExecution {
    pub execution_id: i64,
    pub catalog_id: i64,
    /// Newest event on the execution — the causal parent of the terminal
    /// `playbook.failed`, so the chain stays intact.
    pub last_event_id: i64,
    /// Type of that newest event, purely for the operator-facing reason string.
    pub last_event_type: String,
    /// Age of that newest event in seconds at query time.
    pub stalled_secs: i64,
    /// Owner of an outstanding (unfinished) `command.claimed`, if any.
    pub claim_worker_id: Option<String>,
    /// Age of that outstanding claim in seconds, if any.
    pub claim_age_secs: Option<i64>,
    /// Some step has *ever* parked on a callback: the replay shortlist.
    pub ever_parked: bool,
    /// Parked by design, not stalled.  Starts out as `ever_parked`;
    /// [`confirm_awaiting_callback`] then clears it unless a step still waits,
    /// or that cannot be told.
    pub awaiting_callback: bool,
    /// This is a child execution whose **parent** has emitted an event inside
    /// the grace period — the parent is still moving and may yet drive it.
    pub parent_active: bool,
}

/// The grace period actually used, never below
/// [`crate::config::MIN_NONCONVERGENCE_GRACE_SECS`].
///
/// Applied at both the log site and the query site so the number an operator
/// reads in the startup line is the number the predicate uses.
fn effective_grace_secs(configured: u64) -> u64 {
    configured.max(crate::config::MIN_NONCONVERGENCE_GRACE_SECS)
}

/// Fate of one candidate this tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Disposition {
    /// Nothing can move it → emit `playbook.failed`.
    Terminate,
    /// An outstanding command is held by a live worker → in-flight work.
    SkippedLive,
    /// Parked on an external callback by design → not stalled.
    SkippedAwaitingCallback,
    /// A child whose parent is still progressing → the parent may still drive
    /// it, so this is not ours to terminate.
    SkippedParentActive,
    /// Eligible, but this tick's termination budget is spent.
    Capped,
}

impl Disposition {
    fn metric_label(self) -> &'static str {
        match self {
            Disposition::Terminate => "terminated",
            Disposition::SkippedLive => "skipped_live",
            Disposition::SkippedAwaitingCallback => "skipped_awaiting_callback",
            Disposition::SkippedParentActive => "skipped_parent_active",
            Disposition::Capped => "capped",
        }
    }
}

/// Spawn the background non-convergence sweep.  Safe to spawn unconditionally:
/// while the flag is off the task logs once and returns, scanning nothing.
pub fn spawn_nonconvergence_sweep(state: AppState) {
    tokio::spawn(async move {
        if !state.config.nonconvergence_sweep_enabled {
            info!(
                target: "noetl_server::nonconvergence_sweep",
                "non-convergence sweep: disabled (NOETL_NONCONVERGENCE_SWEEP_ENABLED=false) — not scanning"
            );
            return;
        }
        let interval =
            std::time::Duration::from_secs(state.config.nonconvergence_sweep_interval_secs.max(1));
        // Enforce the grace floor here rather than trusting the deployment.  A
        // grace shorter than the orchestrator's finalization tail terminates
        // executions that ran every step successfully and were merely waiting to
        // be finalized — measured, not theorised: see
        // `MIN_NONCONVERGENCE_GRACE_SECS`.
        let grace = effective_grace_secs(state.config.nonconvergence_grace_secs);
        if grace != state.config.nonconvergence_grace_secs {
            warn!(
                target: "noetl_server::nonconvergence_sweep",
                configured = state.config.nonconvergence_grace_secs,
                effective = grace,
                "non-convergence sweep: NOETL_NONCONVERGENCE_GRACE_SECS is below the safe floor and has been RAISED — a shorter grace terminates executions that are merely awaiting finalization"
            );
        }
        warn!(
            target: "noetl_server::nonconvergence_sweep",
            interval_secs = state.config.nonconvergence_sweep_interval_secs,
            grace_secs = grace,
            max_per_tick = state.config.nonconvergence_sweep_max_per_tick,
            stuck_claim_secs = state.config.nonconvergence_stuck_claim_secs,
            "non-convergence sweep: ENABLED — executions whose watermark has not moved for the grace period will be terminated append-only (playbook.failed)"
        );
        loop {
            tokio::time::sleep(interval).await;
            if let Err(e) = run_nonconvergence_sweep(&state).await {
                warn!(target: "noetl_server::nonconvergence_sweep", error = %e, "non-convergence sweep: tick failed");
                crate::metrics::record_nonconvergence_sweep("error");
            }
        }
    });
}

/// Run one sweep tick.
async fn run_nonconvergence_sweep(state: &AppState) -> AppResult<()> {
    let cfg = &state.config;
    let grace = effective_grace_secs(cfg.nonconvergence_grace_secs) as i64;
    let scan_limit = cfg.nonconvergence_sweep_scan_limit;
    let max_per_tick = cfg.nonconvergence_sweep_max_per_tick;
    let stuck_claim = cfg.nonconvergence_stuck_claim_secs as i64;

    // Live-worker set — the same `noetl.runtime` question the orphan sweep asks,
    // and the same answer, so the two sweeps can never disagree about whether a
    // worker is alive.
    let live: HashSet<String> = sqlx::query_as::<_, (String,)>(
        r#"
        SELECT name FROM noetl.runtime
        WHERE kind = 'worker_pool'
          AND heartbeat >= NOW() - INTERVAL '1 second' * $1
        "#,
    )
    .bind(cfg.orphan_worker_ttl_secs as i64)
    .fetch_all(state.pools.cluster())
    .await?
    .into_iter()
    .map(|(name,)| name)
    .collect();

    // Execution affinity (RFC #116): only the owner replica acts, so the
    // per-tick cap counts this replica's work and two replicas never double-plan
    // the same backlog.  Inert with a single replica / affinity off.
    let owns = |execution_id: i64| !state.affinity.active() || state.affinity.owns(execution_id);
    let candidates = confirmed_candidates(&state.pools, grace, scan_limit, owns).await?;

    let plan = plan_dispositions(&candidates, &live, max_per_tick, stuck_claim);
    let mut deferred = 0usize;
    for (cand, disp) in candidates.iter().zip(plan.iter()) {
        crate::metrics::record_nonconvergence_sweep("candidate");
        crate::metrics::record_nonconvergence_sweep(disp.metric_label());
        match disp {
            Disposition::SkippedLive
            | Disposition::SkippedAwaitingCallback
            | Disposition::SkippedParentActive => {}
            Disposition::Capped => deferred += 1,
            Disposition::Terminate => match emit_nonconvergent_failed(state, cand).await {
                Ok(()) => info!(
                    target: "noetl_server::nonconvergence_sweep",
                    execution_id = cand.execution_id,
                    stalled_secs = cand.stalled_secs,
                    last_event_type = %cand.last_event_type,
                    "non-convergence sweep: terminated permanently-stalled execution (playbook.failed)"
                ),
                Err(e) => {
                    warn!(
                        target: "noetl_server::nonconvergence_sweep",
                        execution_id = cand.execution_id,
                        error = %e,
                        "non-convergence sweep: emit playbook.failed failed"
                    );
                    crate::metrics::record_nonconvergence_sweep("error");
                }
            },
        }
    }

    if deferred > 0 {
        warn!(
            target: "noetl_server::nonconvergence_sweep",
            deferred,
            max_per_tick,
            "non-convergence sweep: per-tick cap hit; deferred to the next tick"
        );
    }
    Ok(())
}

/// The candidates this replica `owns`, longest-stalled first, with
/// `awaiting_callback` settled by replay.
async fn confirmed_candidates(
    pools: &DbPoolMap,
    grace_secs: i64,
    scan_limit: i64,
    owns: impl Fn(i64) -> bool,
) -> AppResult<Vec<StalledExecution>> {
    // Taken before the query, so it is never later than the query's own cutoff.
    let cutoff = Utc::now() - chrono::Duration::seconds(grace_secs);
    let per_shard = pools
        .for_each_shard(|_idx, pool| async move {
            query_nonconvergence_candidates(&pool, grace_secs, scan_limit).await
        })
        .await?;

    let mut candidates: Vec<StalledExecution> =
        per_shard.into_iter().flat_map(|(_, v)| v).collect();

    // Before the replay, so no history is loaded for another replica's work.
    candidates.retain(|c| owns(c.execution_id));
    // Longest-stalled first, so the per-tick cap always makes progress on the
    // oldest end of the backlog instead of oscillating.
    candidates.sort_by_key(|c| std::cmp::Reverse(c.stalled_secs));

    for cand in candidates.iter_mut().filter(|c| c.ever_parked) {
        let pool = pools.pool_for(cand.execution_id);
        cand.awaiting_callback = confirm_awaiting_callback(pool, cand.execution_id, cutoff).await;
    }
    Ok(candidates)
}

/// Is this shortlisted execution still parked?  Replays its history; `true`
/// (leave it alone) when that fails.
///
/// The raw reader is enough: result references only ever replace a step's
/// business payload, never the fields the parking logic folds
/// (`pending_callback`, `command_id`, `job_name`, the loop markers).
async fn confirm_awaiting_callback(
    pool: &DbPool,
    execution_id: i64,
    cutoff: DateTime<Utc>,
) -> bool {
    let decision = events_from_postgres(pool, execution_id)
        .await
        .and_then(|events| replay_awaits_callback(&events, cutoff));
    decision.unwrap_or_else(|refusal| {
        warn!(
            target: "noetl_server::nonconvergence_sweep",
            execution_id,
            error = ?refusal,
            "non-convergence sweep: cannot tell whether a callback is pending; treating the execution as parked"
        );
        crate::metrics::record_nonconvergence_sweep("error");
        true
    })
}

/// Does the execution with this full history, in `event_id` order, still wait
/// for a callback?  Also `true` when an event is newer than `cutoff`: the
/// execution moved after the candidate query, so it is not stalled.
fn replay_awaits_callback(events: &[Event], cutoff: DateTime<Utc>) -> Result<bool, FoldRefusal> {
    if events.is_empty() {
        return Err(FoldRefusal::NoEvents);
    }
    if events.iter().any(|e| e.created_at > cutoff) {
        return Ok(true);
    }
    let core: Vec<noetl_orchestrate_core::event::Event> = events.iter().map(Into::into).collect();
    let state = WorkflowState::from_events(&core).ok_or(FoldRefusal::FoldFailed)?;
    Ok(state.steps.values().any(step_awaits_callback))
}

/// Does this folded step still wait for an async callback?
///
/// A plain step waits on `pending_callback`, a loop on each unresumed entry of
/// `parked_commands`.  Neither is enough alone, because the fold leaves both set
/// when a parked command ends by another route than its callback:
///
/// * a step that is done waits for nothing, e.g. a parked completion delivered
///   again after the callback sets `pending_callback` on a completed step;
/// * a parked loop command that then completed or failed keeps its unresumed
///   entry, while its siblings keep the step running.
fn step_awaits_callback(step: &StepInfo) -> bool {
    if matches!(
        step.state,
        StepState::Completed | StepState::Failed | StepState::Skipped
    ) {
        return false;
    }
    step.pending_callback
        || step.parked_commands.iter().any(|(cid, resumed_by)| {
            resumed_by.is_none()
                && !step.iteration_command_ids.contains(cid)
                && !step.cursor_completed.contains(cid)
                && !step.failed_iteration_command_ids.contains(cid)
        })
}

/// `(execution_id, shortlisted, still parked)` of every candidate on `pool`.
/// Exposed for the Postgres regression test; the sweep gets its candidates from
/// the same [`confirmed_candidates`].
#[doc(hidden)]
pub async fn candidate_callback_states(
    pool: &DbPool,
    grace_secs: i64,
    scan_limit: i64,
) -> AppResult<Vec<(i64, bool, bool)>> {
    let pools = DbPoolMap::from_single_pool(pool.clone());
    let candidates = confirmed_candidates(&pools, grace_secs, scan_limit, |_| true).await?;
    Ok(candidates
        .into_iter()
        .map(|c| (c.execution_id, c.ever_parked, c.awaiting_callback))
        .collect())
}

/// Pure decision core — the safety-critical part, kept free of I/O so it can be
/// exhaustively tested.
///
/// Invariants, in precedence order:
///
/// 1. A candidate parked on an external callback is **always**
///    `SkippedAwaitingCallback`.  Checked first, because a parked execution
///    whose worker also happens to be dead is still parked, not stalled.
/// 2. A candidate whose outstanding claim is held by a **live** worker is
///    `SkippedLive`, unless `stuck_claim_secs > 0` (opt-in, default off) and the
///    claim is older than it.
/// 3. Otherwise the first `max_per_tick` candidates `Terminate`; the rest are
///    `Capped`.
///
/// Skipped candidates never consume the termination budget.
pub(crate) fn plan_dispositions(
    candidates: &[StalledExecution],
    live: &HashSet<String>,
    max_per_tick: usize,
    stuck_claim_secs: i64,
) -> Vec<Disposition> {
    let mut terminated = 0usize;
    candidates
        .iter()
        .map(|c| {
            if c.awaiting_callback {
                return Disposition::SkippedAwaitingCallback;
            }
            // A child of a parent that is still emitting events. 2919 of the
            // 3258 executions eligible on prod are children, so this is the
            // common shape, not an edge case — and a parent mid-flight may
            // still drive the child it is waiting on. Terminating it would be
            // failing work another live execution owns, which is the same
            // mistake the live-claim guard exists to prevent, one level up.
            if c.parent_active {
                return Disposition::SkippedParentActive;
            }
            let held_by_live = c.claim_worker_id.as_ref().is_some_and(|w| live.contains(w));
            if held_by_live {
                // Opt-in override: a live-held claim older than the configured
                // ceiling.  Default 0 disables this entirely — see the config
                // docs for why this is a timeout and not a proof.
                let overridden =
                    stuck_claim_secs > 0 && c.claim_age_secs.is_some_and(|a| a > stuck_claim_secs);
                if !overridden {
                    return Disposition::SkippedLive;
                }
            }
            if terminated < max_per_tick {
                terminated += 1;
                Disposition::Terminate
            } else {
                Disposition::Capped
            }
        })
        .collect()
}

/// Candidate query for one shard.
///
/// Candidate-first (the #62 shape), so nothing here aggregates over the full
/// event table:
///
/// * `starts` selects from the `event_type` index — ~11k start events on prod,
///   already narrowed by `created_at`, since an execution cannot have a
///   watermark older than `grace` unless it also *started* before then.  That
///   prefilter is necessary-but-not-sufficient and is only there to shrink the
///   scan; condition 2 is enforced for real on the watermark below.
/// * the terminal-existence check rides
///   `idx_event_exec_type (execution_id, event_type, event_id DESC)`.
/// * `watermark`, `claim` and `callback` are `LATERAL` probes over
///   `idx_event_execution_id`, evaluated only for the already-bounded candidate
///   set.
async fn query_nonconvergence_candidates(
    pool: &DbPool,
    grace_secs: i64,
    scan_limit: i64,
) -> AppResult<Vec<StalledExecution>> {
    type Row = (
        i64,
        i64,
        i64,
        String,
        i64,
        Option<String>,
        Option<i64>,
        bool,
        bool,
    );
    let rows = sqlx::query_as::<_, Row>(
        r#"
        WITH starts AS (
            SELECT s.execution_id, MIN(s.created_at) AS started_at
            FROM noetl.event s
            WHERE s.event_type IN ('playbook.initialized', 'playbook_started', 'playbook.started')
              AND s.created_at < NOW() - INTERVAL '1 second' * $1
            GROUP BY s.execution_id
        ),
        open AS (
            SELECT st.execution_id, st.started_at
            FROM starts st
            WHERE NOT EXISTS (
                SELECT 1 FROM noetl.event t
                WHERE t.execution_id = st.execution_id
                  AND t.event_type IN (
                      'playbook.completed', 'playbook_completed',
                      'playbook.failed',    'playbook_failed',
                      'playbook.cancelled', 'playbook_cancelled',
                      -- An execution cancelled through the API carries
                      -- `execution.cancelled`.  It is excluded here rather than
                      -- terminated: writing playbook.failed over a deliberate
                      -- cancellation would turn a clean CANCELLED into a
                      -- misleading FAILED.  The projection gap that leaves it
                      -- reading RUNNING is fixed in ExecutionService::list.
                      'execution.cancelled'
                  )
            )
            -- Match the status projection exactly.  `ExecutionService::list`
            -- reports an execution FAILED as soon as ANY of its events carries
            -- status='FAILED', even with no terminal event present — 78 prod
            -- executions are in that state.  Terminating one would append a
            -- redundant terminal to something operators already see as failed,
            -- so the sweep leaves them alone and the two views stay consistent.
            AND NOT EXISTS (
                SELECT 1 FROM noetl.event f
                WHERE f.execution_id = st.execution_id
                  AND f.status = 'FAILED'
            )
            ORDER BY st.started_at ASC
            LIMIT $2
        )
        SELECT
            o.execution_id,
            COALESCE(
                (SELECT e2.catalog_id FROM noetl.event e2
                  WHERE e2.execution_id = o.execution_id AND e2.catalog_id <> 0
                  ORDER BY e2.event_id ASC LIMIT 1),
                0
            ) AS catalog_id,
            w.event_id                                        AS last_event_id,
            w.event_type                                      AS last_event_type,
            FLOOR(EXTRACT(EPOCH FROM (NOW() - w.created_at)))::BIGINT AS stalled_secs,
            claim.worker_id                                   AS claim_worker_id,
            FLOOR(EXTRACT(EPOCH FROM (NOW() - claim.created_at)))::BIGINT AS claim_age_secs,
            (cb.execution_id IS NOT NULL)                     AS ever_parked,
            COALESCE(pa.active, false)                        AS parent_active
        FROM open o
        CROSS JOIN LATERAL (
            SELECT e.event_id, e.event_type, e.created_at
            FROM noetl.event e
            WHERE e.execution_id = o.execution_id
            ORDER BY e.created_at DESC, e.event_id DESC
            LIMIT 1
        ) w
        LEFT JOIN LATERAL (
            SELECT COALESCE(c.worker_id, c.meta->>'worker_id') AS worker_id, c.created_at
            FROM noetl.event c
            WHERE c.execution_id = o.execution_id
              AND c.event_type = 'command.claimed'
              AND COALESCE(c.worker_id, c.meta->>'worker_id') IS NOT NULL
              AND NOT EXISTS (
                  SELECT 1 FROM noetl.event t
                  WHERE t.execution_id = c.execution_id
                    AND t.node_name = c.node_name
                    AND t.event_type IN ('command.completed', 'command.failed')
                    AND t.created_at >= c.created_at
              )
            ORDER BY c.created_at DESC
            LIMIT 1
        ) claim ON TRUE
        LEFT JOIN LATERAL (
            -- Shortlist only: has this execution EVER parked on an external
            -- callback, i.e. does any `command.completed` carry the worker's
            -- `pending_callback` marker?  Whether it still waits is decided by
            -- replaying its history (`confirm_awaiting_callback`), because a
            -- later `call.done` on the step may belong to a sibling iteration.
            -- A positive signal — absence of the marker is never read as
            -- "parked".
            SELECT cc.execution_id
            FROM noetl.event cc
            WHERE cc.execution_id = o.execution_id
              AND cc.event_type = 'command.completed'
              -- Where the marker actually lands, verified against prod rows
              -- rather than assumed: the worker hands `emit_event_via` a
              -- `context` JSON which the control plane stores under
              -- **`result.context`** — the `context` column itself is NULL on
              -- every `command.completed` on prod.  The other two spellings are
              -- accepted so a future storage-path change cannot silently turn
              -- the exclusion off.
              --
              -- Text comparison rather than ::boolean on purpose: a cast would
              -- raise on any unexpected value and take the whole sweep tick
              -- down with it.  A malformed marker must read as "not parked
              -- (unknown)", never as a crash — and it is the *presence* of a
              -- literal true that grants the exclusion, so an unparseable value
              -- simply fails to match.
              AND (
                    cc.result->'context'->>'pending_callback' = 'true'
                 OR cc.context->>'pending_callback' = 'true'
                 OR cc.meta->>'pending_callback' = 'true'
                  )
            LIMIT 1
        ) cb ON TRUE
        LEFT JOIN LATERAL (
            -- Is this a child whose parent is still moving?  `parent_execution_id`
            -- is carried on the child's own events, so the parent id comes from
            -- there; "moving" is the same watermark test applied one level up.
            SELECT EXISTS (
                SELECT 1
                FROM noetl.event pe
                WHERE pe.execution_id = (
                        SELECT ce.parent_execution_id
                        FROM noetl.event ce
                        WHERE ce.execution_id = o.execution_id
                          AND ce.parent_execution_id IS NOT NULL
                          AND ce.parent_execution_id <> 0
                        ORDER BY ce.event_id ASC
                        LIMIT 1
                    )
                  AND pe.created_at >= NOW() - INTERVAL '1 second' * $1
            ) AS active
        ) pa ON TRUE
        WHERE w.created_at < NOW() - INTERVAL '1 second' * $1
        "#,
    )
    .bind(grace_secs)
    .bind(scan_limit)
    .fetch_all(pool)
    .await?;

    Ok(rows
        .into_iter()
        .map(
            |(
                execution_id,
                catalog_id,
                last_event_id,
                last_event_type,
                stalled_secs,
                claim_worker_id,
                claim_age_secs,
                ever_parked,
                parent_active,
            )| StalledExecution {
                execution_id,
                catalog_id,
                last_event_id,
                last_event_type,
                stalled_secs,
                claim_worker_id,
                claim_age_secs,
                ever_parked,
                awaiting_callback: ever_parked,
                parent_active,
            },
        )
        .collect())
}

/// Emit the terminal `playbook.failed`, append-only, through the emit
/// chokepoint (so #103 sole-writer + #118 idempotent-terminal hold).  Parented
/// on the execution's newest event so the causal chain stays intact.
///
/// The reason is machine-readable (`meta.reason`) as well as human-readable, so
/// an operator can tell these apart from orphan-sweep terminals and from real
/// application failures without parsing prose.
async fn emit_nonconvergent_failed(state: &AppState, cand: &StalledExecution) -> AppResult<()> {
    let event_id = state.snowflake.generate()?;
    let error = format!(
        "execution did not converge: no event has been emitted for {}s (newest event '{}'), \
         no live worker holds an outstanding command, and no callback is pending — \
         terminated by the non-convergence sweep",
        cand.stalled_secs, cand.last_event_type
    );
    let ev = crate::handlers::event_write::EventRow::new(
        event_id,
        cand.execution_id,
        cand.catalog_id,
        "playbook.failed",
        "FAILED",
        chrono::Utc::now(),
    )
    .with_node("playbook")
    .with_result(serde_json::json!({"status": "FAILED", "context": {"error": error}}))
    .with_meta(serde_json::json!({
        "emitted_by": "nonconvergence_sweep",
        "reason": "watermark_stalled_beyond_grace",
        "stalled_secs": cand.stalled_secs,
        "last_event_type": cand.last_event_type,
        "last_event_id": cand.last_event_id,
        "commands_generated": 0,
        "error": error,
    }))
    .with_parent_event_id(cand.last_event_id);
    crate::handlers::event_write::emit_event(state, state.pools.pool_for(cand.execution_id), ev)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every disposition label must appear in the pinned outcome list, or its
    /// series is absent from `/metrics` until the sweep first produces that
    /// disposition — which for a rare one may be never.
    ///
    /// This guard exists because the drift already happened: the doc comment on
    /// `nonconvergence_sweep_total` listed six outcomes and omitted
    /// `skipped_parent_active`, and pinning from that comment rather than from
    /// this enum would have shipped an incomplete set.  Adding a variant now
    /// fails here rather than silently leaving one outcome unreadable.
    #[test]
    fn every_disposition_label_is_pinned() {
        use crate::metrics::NONCONVERGENCE_SWEEP_OUTCOMES as PINNED;
        for d in [
            Disposition::Terminate,
            Disposition::SkippedLive,
            Disposition::SkippedAwaitingCallback,
            Disposition::SkippedParentActive,
            Disposition::Capped,
        ] {
            let label = d.metric_label();
            assert!(
                PINNED.contains(&label),
                "{label:?} is recorded but not pinned; add it to NONCONVERGENCE_SWEEP_OUTCOMES"
            );
        }
        // The two recorded directly at the call sites, not via Disposition.
        for label in ["candidate", "error"] {
            assert!(PINNED.contains(&label), "{label:?} must be pinned");
        }
    }

    fn stalled(execution_id: i64) -> StalledExecution {
        StalledExecution {
            execution_id,
            catalog_id: 42,
            last_event_id: execution_id + 1,
            last_event_type: "step.skipped".to_string(),
            stalled_secs: 3_456_000,
            claim_worker_id: None,
            claim_age_secs: None,
            ever_parked: false,
            awaiting_callback: false,
            parent_active: false,
        }
    }

    fn held_by(execution_id: i64, worker: &str, claim_age_secs: i64) -> StalledExecution {
        StalledExecution {
            claim_worker_id: Some(worker.to_string()),
            claim_age_secs: Some(claim_age_secs),
            last_event_type: "command.claimed".to_string(),
            ..stalled(execution_id)
        }
    }

    fn live_set(names: &[&str]) -> HashSet<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    /// The base case: an execution nothing holds, stalled far beyond grace.
    #[test]
    fn unheld_stalled_execution_is_terminated() {
        let c = vec![stalled(100)];
        let plan = plan_dispositions(&c, &live_set(&[]), 20, 0);
        assert_eq!(plan, vec![Disposition::Terminate]);
    }

    /// SAFETY: an outstanding claim held by a LIVE worker is never terminated,
    /// no matter how long it has been stalled or how large the cap.  This is
    /// #171's guard and it is not relaxed here.
    #[test]
    fn live_held_execution_is_never_terminated() {
        let c = vec![held_by(100, "noetl-worker-rust-abc-1", 999_999)];
        let plan = plan_dispositions(&c, &live_set(&["noetl-worker-rust-abc-1"]), 9999, 0);
        assert_eq!(plan, vec![Disposition::SkippedLive]);
    }

    /// A claim whose owner is gone is fair game — that is the orphan shape,
    /// reachable here when it is older than the orphan sweep's 48h lookback.
    #[test]
    fn dead_held_execution_is_terminated() {
        let c = vec![held_by(100, "noetl-worker-rust-dead-9", 999_999)];
        let plan = plan_dispositions(&c, &live_set(&["noetl-worker-rust-abc-1"]), 20, 0);
        assert_eq!(plan, vec![Disposition::Terminate]);
    }

    /// SAFETY: an execution parked on an external callback is never terminated,
    /// however old.  Time in the external system is free (execution-model
    /// "Callback / hook rule") and the watermark is meaningless there.
    #[test]
    fn callback_parked_execution_is_never_terminated() {
        let mut c = stalled(100);
        c.awaiting_callback = true;
        c.stalled_secs = 90 * 24 * 3600;
        let plan = plan_dispositions(&[c], &live_set(&[]), 9999, 0);
        assert_eq!(plan, vec![Disposition::SkippedAwaitingCallback]);
    }

    /// SAFETY: the callback check has precedence over every other rule — a
    /// parked execution whose worker also died is still parked.  The callback
    /// path frees the worker slot by design, so a rolled pod is expected there
    /// and must not turn a park into a termination.
    #[test]
    fn callback_check_outranks_dead_worker() {
        let mut c = held_by(100, "noetl-worker-rust-dead-9", 999_999);
        c.awaiting_callback = true;
        let plan = plan_dispositions(&[c], &live_set(&[]), 20, 0);
        assert_eq!(plan, vec![Disposition::SkippedAwaitingCallback]);
    }

    /// The opt-in live-held override stays inert at its default of 0 even when
    /// the claim is ancient.  Default-off has to mean off.
    #[test]
    fn stuck_claim_override_is_inert_at_zero() {
        let c = vec![held_by(100, "live-worker", i64::MAX / 2)];
        let plan = plan_dispositions(&c, &live_set(&["live-worker"]), 20, 0);
        assert_eq!(plan, vec![Disposition::SkippedLive]);
    }

    /// When an operator opts in, a live-held claim older than the ceiling is
    /// terminated — and one younger than it still is not.
    #[test]
    fn stuck_claim_override_respects_its_threshold() {
        let c = vec![
            held_by(100, "live-worker", 7200),
            held_by(200, "live-worker", 60),
        ];
        let plan = plan_dispositions(&c, &live_set(&["live-worker"]), 20, 3600);
        assert_eq!(plan, vec![Disposition::Terminate, Disposition::SkippedLive]);
    }

    /// Skipped candidates must not consume the termination budget, or one live
    /// worker holding many executions would starve the sweep.
    #[test]
    fn skipped_candidates_do_not_consume_the_budget() {
        let c = vec![
            held_by(1, "live-worker", 100),
            held_by(2, "live-worker", 100),
            held_by(3, "live-worker", 100),
            stalled(4),
            stalled(5),
        ];
        let plan = plan_dispositions(&c, &live_set(&["live-worker"]), 2, 0);
        assert_eq!(
            plan,
            vec![
                Disposition::SkippedLive,
                Disposition::SkippedLive,
                Disposition::SkippedLive,
                Disposition::Terminate,
                Disposition::Terminate,
            ]
        );
    }

    /// The per-tick cap bounds terminations and defers the rest.
    #[test]
    fn cap_bounds_terminations_per_tick() {
        let c: Vec<_> = (1..=5).map(stalled).collect();
        let plan = plan_dispositions(&c, &live_set(&[]), 2, 0);
        assert_eq!(
            plan,
            vec![
                Disposition::Terminate,
                Disposition::Terminate,
                Disposition::Capped,
                Disposition::Capped,
                Disposition::Capped,
            ]
        );
    }

    /// A zero cap terminates nothing — a usable kill switch that still lets the
    /// sweep report what it *would* have done.
    #[test]
    fn zero_cap_terminates_nothing() {
        let c: Vec<_> = (1..=3).map(stalled).collect();
        let plan = plan_dispositions(&c, &live_set(&[]), 0, 0);
        assert!(plan.iter().all(|d| *d == Disposition::Capped));
    }

    /// SAFETY: a child whose parent is still emitting events is never
    /// terminated. 2919 of the 3258 executions eligible on prod are children,
    /// so this is the common shape — and a parent mid-flight may still drive
    /// the child it is waiting on.
    #[test]
    fn child_of_an_active_parent_is_never_terminated() {
        let mut c = stalled(100);
        c.parent_active = true;
        c.stalled_secs = 90 * 24 * 3600;
        let plan = plan_dispositions(&[c], &live_set(&[]), 9999, 0);
        assert_eq!(plan, vec![Disposition::SkippedParentActive]);
    }

    /// A child whose parent has gone quiet too is fair game — otherwise a whole
    /// dead tree would be permanently unreachable, which is most of the prod
    /// backlog.
    #[test]
    fn child_of_a_quiet_parent_is_terminated() {
        let c = stalled(100);
        assert!(!c.parent_active);
        let plan = plan_dispositions(&[c], &live_set(&[]), 20, 0);
        assert_eq!(plan, vec![Disposition::Terminate]);
    }

    /// The callback exclusion still outranks the parent check — a parked child
    /// is parked whatever its parent is doing.
    #[test]
    fn callback_check_outranks_parent_active() {
        let mut c = stalled(100);
        c.awaiting_callback = true;
        c.parent_active = true;
        let plan = plan_dispositions(&[c], &live_set(&[]), 20, 0);
        assert_eq!(plan, vec![Disposition::SkippedAwaitingCallback]);
    }

    /// A skipped-for-parent candidate must not consume the termination budget
    /// either.
    #[test]
    fn parent_active_skips_do_not_consume_the_budget() {
        let mut a = stalled(1);
        a.parent_active = true;
        let c = vec![a, stalled(2), stalled(3)];
        let plan = plan_dispositions(&c, &live_set(&[]), 2, 0);
        assert_eq!(
            plan,
            vec![
                Disposition::SkippedParentActive,
                Disposition::Terminate,
                Disposition::Terminate,
            ]
        );
    }

    /// SAFETY: a grace below the floor is raised, not honoured.  A validation
    /// run at grace=120 terminated 30 executions that had run every step
    /// successfully and were still inside the finalization tail — which scales
    /// with drive-queue depth (p50 49s / max 138s at light load, p50 206s / max
    /// 393s behind a burst), so it cannot be tuned against a single
    /// measurement.  This is the guard that stops that configuration reaching
    /// production.
    #[test]
    fn grace_below_the_floor_is_raised() {
        use crate::config::MIN_NONCONVERGENCE_GRACE_SECS;
        assert_eq!(effective_grace_secs(0), MIN_NONCONVERGENCE_GRACE_SECS);
        assert_eq!(effective_grace_secs(120), MIN_NONCONVERGENCE_GRACE_SECS);
        assert_eq!(
            effective_grace_secs(MIN_NONCONVERGENCE_GRACE_SECS - 1),
            MIN_NONCONVERGENCE_GRACE_SECS
        );
    }

    /// A grace at or above the floor is passed through untouched — the floor is
    /// a floor, not an override.
    #[test]
    fn grace_at_or_above_the_floor_is_honoured() {
        use crate::config::MIN_NONCONVERGENCE_GRACE_SECS;
        assert_eq!(
            effective_grace_secs(MIN_NONCONVERGENCE_GRACE_SECS),
            MIN_NONCONVERGENCE_GRACE_SECS
        );
        assert_eq!(effective_grace_secs(86_400), 86_400);
    }

    /// The default must satisfy its own floor.
    #[test]
    fn default_grace_clears_the_floor() {
        let cfg = crate::config::AppConfig::default();
        assert!(cfg.nonconvergence_grace_secs >= crate::config::MIN_NONCONVERGENCE_GRACE_SECS);
    }

    /// Every disposition maps to a distinct metric label, so a dashboard can
    /// separate "we skipped live work" from "we ran out of budget".
    #[test]
    fn disposition_metric_labels_are_distinct() {
        let all = [
            Disposition::Terminate,
            Disposition::SkippedLive,
            Disposition::SkippedAwaitingCallback,
            Disposition::Capped,
        ];
        let labels: HashSet<&str> = all.iter().map(|d| d.metric_label()).collect();
        assert_eq!(labels.len(), all.len());
    }
}

/// The replay that decides whether a shortlisted execution still waits.
#[cfg(test)]
mod callback_replay_tests {
    use super::*;
    use serde_json::{json, Value};

    const CUTOFF_SECS: i64 = 1_000;

    fn at(secs: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(secs, 0).unwrap()
    }

    /// One event of step `s`, created `id` seconds after the epoch.
    fn ev(id: i64, event_type: &str, context: Value, meta: Value) -> Event {
        Event {
            id,
            execution_id: 1,
            catalog_id: 2,
            event_id: id,
            parent_event_id: None,
            parent_execution_id: None,
            event_type: event_type.to_string(),
            node_id: None,
            node_name: Some("s".to_string()),
            node_type: None,
            status: "COMPLETED".to_string(),
            context: None,
            meta: Some(meta),
            result: Some(json!({ "status": "COMPLETED", "context": context })),
            worker_id: None,
            attempt: None,
            created_at: at(id),
        }
    }

    fn enter_loop(id: i64, iterations: i64) -> Event {
        let context = json!({ "iterations_expected": iterations });
        ev(id, "step.enter", context, json!({}))
    }

    fn issued(id: i64, cid: &str) -> Event {
        let meta = json!({ "command_id": cid });
        ev(id, "command.issued", json!({}), meta)
    }

    fn parked(id: i64, cid: &str) -> Event {
        let context = json!({ "command_id": cid, "pending_callback": true });
        ev(id, "command.completed", context, json!({}))
    }

    fn completed(id: i64, cid: &str) -> Event {
        let context = json!({ "command_id": cid });
        ev(id, "command.completed", context, json!({}))
    }

    fn failed(id: i64, cid: &str) -> Event {
        let context = json!({ "command_id": cid, "error": "boom" });
        ev(id, "command.failed", context, json!({}))
    }

    /// An ordinary worker `call.done`: no resume marker.
    fn call_done(id: i64, cid: &str) -> Event {
        ev(id, "call.done", json!({ "command_id": cid }), json!({}))
    }

    /// A container callback, which names its Job but not its command.
    fn container_callback(id: i64, job: &str) -> Event {
        let context = json!({ "terminal_state": "succeeded", "job_name": job });
        let meta = json!({ "resumed_by": "container_callback" });
        ev(id, "call.done", context, meta)
    }

    /// An await-park resume, which names its command.
    fn await_park_callback(id: i64, cid: &str) -> Event {
        let context = json!({ "command_id": cid });
        let meta = json!({ "resumed_by": "await_park" });
        ev(id, "call.done", context, meta)
    }

    fn awaits(events: &[Event]) -> bool {
        replay_awaits_callback(events, at(CUTOFF_SECS)).unwrap()
    }

    fn with(mut events: Vec<Event>, more: impl IntoIterator<Item = Event>) -> Vec<Event> {
        events.extend(more);
        events
    }

    /// A loop with iterations `i0` and `i1` in flight.  Uses ids 1 to 3.
    fn two_issued() -> Vec<Event> {
        vec![enter_loop(1, 2), issued(2, "i0"), issued(3, "i1")]
    }

    /// The same loop with both iterations parked.  Uses ids 1 to 5.
    fn two_parked() -> Vec<Event> {
        with(two_issued(), [parked(4, "i0"), parked(5, "i1")])
    }

    /// The reported bug: one iteration's callback hid its waiting sibling, and
    /// the sweep failed a healthy execution.
    #[test]
    fn one_callback_leaves_the_sibling_iteration_parked() {
        assert!(awaits(&two_parked()));
        let one = with(two_parked(), [container_callback(6, "job-0")]);
        assert!(awaits(&one));
        let both = with(one, [container_callback(7, "job-1")]);
        assert!(!awaits(&both));
    }

    /// Counting parks against callbacks would find two of each here.
    #[test]
    fn a_surplus_callback_of_one_pass_does_not_resume_the_next() {
        let events = vec![
            enter_loop(1, 1),
            issued(2, "i0"),
            parked(3, "i0"),
            container_callback(4, "j1"),
            container_callback(5, "j1b"),
            enter_loop(6, 1),
            issued(7, "k0"),
            parked(8, "k0"),
        ];
        assert!(!awaits(&events[..5]), "pass 1 is over");
        assert!(awaits(&events));
        assert!(!awaits(&with(events, [container_callback(9, "j2")])));
    }

    #[test]
    fn a_callback_delivered_twice_resumes_one_iteration() {
        let twice = [
            container_callback(6, "job-0"),
            container_callback(7, "job-0"),
        ];
        assert!(awaits(&with(two_parked(), twice)));
    }

    #[test]
    fn an_await_park_callback_resumes_only_the_command_it_names() {
        let one = with(two_parked(), [await_park_callback(6, "i1")]);
        assert!(awaits(&one));
        assert!(!awaits(&with(one, [await_park_callback(7, "i0")])));
    }

    #[test]
    fn a_callback_stored_before_its_park_still_resumes_it() {
        for callback in [container_callback(4, "job-0"), await_park_callback(4, "i0")] {
            let events = with(two_issued(), [callback, parked(5, "i0")]);
            assert!(!awaits(&events), "i0 was called back, i1 never parked");
            assert!(awaits(&with(events, [parked(6, "i1")])));
        }
    }

    /// A parked command that ended without its callback must not exempt the
    /// execution forever: not while a sibling keeps the step running, and not
    /// once the step is done.
    #[test]
    fn a_parked_command_that_ended_otherwise_is_not_waiting() {
        for ended in [completed(5, "i0"), failed(5, "i0")] {
            let events = with(two_issued(), [parked(4, "i0"), ended]);
            assert!(!awaits(&events), "i1 is lost, not parked");
            assert!(awaits(&with(events.clone(), [parked(6, "i1")])));
            assert!(!awaits(&with(events, [completed(6, "i1")])));
        }
        for ended in [completed(3, "c"), failed(3, "c")] {
            assert!(!awaits(&[issued(1, "c"), parked(2, "c"), ended]));
        }
    }

    #[test]
    fn a_sequential_loop_parked_on_its_second_iteration_is_waiting() {
        let first = vec![
            enter_loop(1, 3),
            issued(2, "i0"),
            parked(3, "i0"),
            container_callback(4, "job-0"),
        ];
        assert!(!awaits(&first), "between iterations nothing is parked");
        let second = with(first, [issued(5, "i1"), parked(6, "i1")]);
        assert!(awaits(&second));
        assert!(!awaits(&with(second, [container_callback(7, "job-1")])));
    }

    #[test]
    fn a_plain_container_step_waits_until_its_callback() {
        let unnamed = |id| {
            let context = json!({ "pending_callback": true });
            ev(id, "command.completed", context, json!({}))
        };
        for (park, redelivered) in [(parked(2, "c"), parked(4, "c")), (unnamed(2), unnamed(4))] {
            let events = vec![issued(1, "c"), park];
            assert!(awaits(&events));
            let resumed = with(events, [container_callback(3, "job")]);
            assert!(!awaits(&resumed));
            assert!(!awaits(&with(resumed, [redelivered])));
        }
    }

    #[test]
    fn a_parked_cursor_body_waits_until_its_callback() {
        let cursor_issued = |id, cid: &str, phase: &str| {
            let meta = json!({ "command_id": cid, "cursor": { "phase": phase, "frame": 0 } });
            ev(id, "command.issued", json!({}), meta)
        };
        let events = vec![
            ev(1, "step.enter", json!({ "__cursor_loop": true }), json!({})),
            cursor_issued(2, "c0", "claim"),
            completed(3, "c0"),
            cursor_issued(4, "b0", "body"),
            cursor_issued(5, "b1", "body"),
            parked(6, "b0"),
            parked(7, "b1"),
            container_callback(8, "job-0"),
        ];
        assert!(awaits(&events));
        let both = with(events.clone(), [container_callback(9, "job-1")]);
        assert!(!awaits(&both));
        // The body still parked completes without its callback.
        assert!(!awaits(&with(events, [completed(9, "b1")])));
    }

    #[test]
    fn an_ordinary_call_done_is_not_a_callback() {
        // Never parked: the usual `call.done`, `command.completed` pair.
        assert!(!awaits(&[
            issued(1, "c"),
            call_done(2, "c"),
            completed(3, "c")
        ]));
        // A sibling's ordinary completion leaves the parked iteration parked.
        let sibling = [parked(4, "i0"), call_done(5, "i1"), completed(6, "i1")];
        assert!(awaits(&with(two_issued(), sibling)));
    }

    /// Nothing waits any more, but an event landed after the candidate query.
    #[test]
    fn an_event_newer_than_the_cutoff_skips_the_execution() {
        let history = |callback_at| {
            vec![
                issued(1, "c"),
                parked(2, "c"),
                container_callback(callback_at, "job"),
            ]
        };
        assert!(!awaits(&history(CUTOFF_SECS)));
        assert!(awaits(&history(CUTOFF_SECS + 1)));
    }

    #[test]
    fn an_empty_history_is_refused() {
        assert_eq!(
            replay_awaits_callback(&[], at(CUTOFF_SECS)),
            Err(FoldRefusal::NoEvents)
        );
    }

    /// A refusal reaches the plan as "parked".  Nothing listens on the port, so
    /// the load fails.
    #[tokio::test]
    async fn an_unreadable_history_is_treated_as_parked() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(200))
            .connect_lazy("postgres://nobody@127.0.0.1:1/none")
            .unwrap();
        assert!(confirm_awaiting_callback(&pool, 1, Utc::now()).await);
    }
}
