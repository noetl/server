//! Mirror the **complete** authoritative event set into the EHDB event-log tier.
//!
//! # Why this exists
//!
//! The event-log tier's mirror hook sits on the worker's emit chokepoint
//! (`ControlPlaneClient::emit_event`), and that placement caps what the tier can
//! ever hold. The server authors events itself — `playbook_started`,
//! `command.issued`, `step.enter`, `playbook.completed`, and `command.claimed`
//! inside the claim transaction — and not one of them passes through a worker.
//!
//! The cross-store comparator (`handlers::ehdb_parity`, noetl/server#343)
//! measured it rather than inferring it: one `tests/gate_fast_probe` execution
//! writes **13** authoritative events and the tier receives **6**. The comparator
//! reports the other 7 as `unmirrored_by_design`, and it is right to — they are
//! not divergence, they are absence by construction.
//!
//! But a tier holding 6 of 13 events cannot be the source of truth for replay.
//! Flipping the event-log tier to `primary` on that basis would serve an
//! incomplete log (noetl/ai-meta#257 §3.4, noetl/ai-meta#258). This module is the
//! closure.
//!
//! # The design decision: move the mirror, do not extend it
//!
//! The obvious shape is "keep the worker mirror and add server-authored events
//! beside it". That shape is wrong, and it fails on ordering.
//!
//! The comparator checks that the tier's records sit in the same relative order
//! as the authoritative log. With two independent producers appending — a worker
//! after its emit returns, the server after its own write — nothing orders their
//! appends against each other. The server can assign `event_id` 100 and the
//! worker's earlier `event_id` 99 can still land second. That is a real race with
//! no fix available from either side, and it would surface as an intermittent
//! `order` divergence indistinguishable from a genuine one.
//!
//! So the mirror **moves** instead. `handlers::event_write::emit_events` is
//! *almost* the one chokepoint every authoritative event passes through —
//! including the worker's own, because a worker event only reaches `noetl.event`
//! by way of `POST /api/events`, which lands in `handle_event` and calls this
//! same chokepoint. Mirroring there gives, in one place:
//!
//! * **completeness** — it is the code that produces the authoritative set, so
//!   the mirrored set is that set. 13 of 13, not 6 plus a patch.
//! * **ordering** — one producer, appending in the order the chain head already
//!   serialises per execution. No cross-producer race exists to lose.
//! * **identity** — the server assigns `event_id`, so the mirrored record
//!   carries it with nothing to reconcile. The worker's
//!   `NOETL_EHDB_AUTHORITATIVE_ID_STAMP` reconciliation stays for `worker` mode
//!   and is simply not needed here.
//! * **payload identity** — the mirrored projection is built from the very row
//!   about to become authoritative.
//!
//! # "Almost" — the two in-transaction writers (noetl/ai-meta#263)
//!
//! `emit_events` is where events go when the server has already decided to write
//! them *outside* a transaction. Two sites in `handlers::events` — the command
//! claim and the batch ingest — write `noetl.event` **inside** the same
//! transaction that claims the command, and reach `emit_events` only on the
//! branch where `should_publish` is true.
//!
//! `should_publish` is false for every **system-pool** execution by construction:
//! `system/*` playbooks drain the event stream, so they cannot also be fed by it.
//! That made the bypass exactly coextensive with the system pool. User-pool
//! executions took the publish branch and mirrored completely — `test/simple_loop`
//! at 29 of 29 — while every hourly `system/scheduled_cleanup` mirrored 11 of 13,
//! missing precisely its two `command.claimed` events. The comparator called all
//! 13 mirror-expected, which in server-mirror mode is correct, so it reported the
//! two as `missing_event` with `unmirrored_by_design = 0`. It was right; the tier
//! was incomplete, and `primary`.
//!
//! Both sites now call [`mirror_rows`] after their commit. That is three call
//! sites rather than one, which is worth being uncomfortable about — but the
//! ordering hazard that moved the mirror here does not apply: it was a race
//! between two independent *processes*, and these are the same process appending
//! before it answers the request that would let the next event exist.
//! `tests::every_in_tx_event_insert_is_mirrored` counts INSERT sites against
//! mirror sites so a fourth writer cannot be added silently.
//!
//! # The data-access boundary is not crossed
//!
//! Per `data-access-boundary.md` the server owns `noetl.event`, and per
//! noetl/ai-meta#257 §3.5 the server is the component that resolves through the
//! tier service when the event-log tier eventually goes primary. Mirroring from
//! the server is that boundary, not an exception to it.
//!
//! The control-plane guard is equally untouched: the server does **not** open
//! tier storage. It POSTs to the worker's tier surface — the same
//! `NOETL_EHDB_WORKER_QUERY_URL` hop it already makes to read, on the same route,
//! so the append resolves to whichever store the read resolves to. Writing where
//! the comparator reads is thereby true by construction rather than by two env
//! vars agreeing.
//!
//! # Failure posture
//!
//! Best-effort and isolated, exactly like the worker's mirror. This is an
//! auxiliary verification path; it must never be able to fail an event write the
//! platform has already committed to. Every failure is metered and logged and
//! then dropped. The consequence of a dropped append is a `missing_event` on the
//! comparator — loud, attributable, and exactly what the comparator is for.
//!
//! # A 2xx is not proof of an append (noetl/server#651)
//!
//! The worker relay's unbatched (one-record) append loop counted a tier-service
//! refusal ("tier service busy") as appended and answered
//! `200 {"outcome":"ok","appended":1,"serve_state":"append_refused"}`. This
//! module used to treat any 2xx as delivered without reading the body, so the
//! refused event was counted `mirrored`, never retried, never hinted, and found
//! only by the sweep's next scan. `classify_ack` now reads the receipt:
//!
//! * `serve_state == "append_refused"` (on the tier-service path, i.e.
//!   `tier_query_source` absent or `"service"`; on the worker's pod-local path
//!   `serve_state` is process-global and is ignored) → a negative receipt,
//!   counted per attempt as `attempt_total{outcome="append_refused"}` and, on
//!   the live path, retried: inline/sync delivery (and the queue drain when
//!   `NOETL_EHDB_EVENTLOG_MIRROR_RETRY_LANES=0`) uses up to the full budget
//!   (exhaustion → `dropped` + repair hint, as for any failure); with async
//!   retry lanes (the default, 4) the first refusal moves the batch to a lane,
//!   whose resumed attempt is ambiguous, so a second refusal there ends it as
//!   `unverified` + hint after one lane retry (see below);
//! * a short, over-count or non-integer `appended`, or an `outcome` other than
//!   `"ok"` → a degraded receipt, counted as `attempt_total{outcome="degraded"}`
//!   and retried the same way;
//! * anything else — missing fields, `{}`, an empty or non-JSON body, and the
//!   other `serve_state` labels (`served_primary`, `not_primary`,
//!   `no_durable_service`, `parity_diverged`, `unknown`) → delivered, so older
//!   workers and relays keep working.
//!
//! ⚠ **After an ambiguous attempt a negative receipt is not retried.** On
//! today's worker the recent-event-id dedupe reply answers a re-sent record
//! with `{"deduplicated":true}`, which lacks `appended:true`, so the worker
//! labels an already-present record `append_refused` too. (The store's own
//! dedupe replies `appended:true` + `deduplicated:true` and is labelled
//! correctly; only the recent-event-id dedupe reply is affected.) Once an
//! earlier attempt in the same delivery may have reached the tier (a transport
//! error or timeout, a 408/429/5xx, or a batch resumed on a retry lane),
//! "refused" and "already there" are indistinguishable from here. Retrying to
//! exhaustion would stall the sync event-write path ~63 s and record a false
//! `dropped`, so the batch stops as `mirror_total{outcome="unverified"}`, the
//! repair sweep is hinted (it settles the question against Postgres), and the
//! event ids are logged.
//!
//! The repair/background path ([`MirrorPath::Background`], via
//! `deliver_background`) is a re-send by definition, so it is ambiguous from
//! its first attempt: the FIRST negative 2xx receipt ends it as `unverified`
//! after exactly one request, never retried and never `dropped`. Otherwise
//! `sweep_once`, which handles candidates serially, would spend the whole retry
//! budget per stuck execution per pass on what may be dedupe replies. Transport
//! failures and 408/429/5xx there are retried as before. Whether that
//! `unverified` end hints the sweep depends on who asked for the repair
//! ([`UnverifiedHint`]): a re-send from a repair `sweep_once` invoked is NOT
//! hinted — the repair's after-check against Postgres decides that pass, and
//! `sweep_once` deliberately does not re-hint failed repairs (a self-hint would
//! re-queue the execution ahead of the scan every pass) — while an
//! operator-triggered repair (`POST /api/ehdb/repair/executions/{id}`) still
//! hints, since its execution may be outside the scan's lookback window. A
//! background retry exhaustion (`dropped`) still hints whatever the origin, as
//! before #651 (follow-up: the same self-hint reasoning applies there).
//!
//! ⚠ **Known risk — retry load under tier saturation (owner decision
//! pending).** Before #651 a shed refusal ("tier service busy") was an instant
//! 200 counted as delivered. On the inline/sync path (the queue off, or the
//! `queue_full_inline` fallback — which fires exactly when the drain has slowed,
//! i.e. when the tier is shedding) a refusal now costs up to the existing retry
//! budget: the default 7 retries (8 attempts) with ~63 s of exponential
//! backoff, plus up to `APPEND_TIMEOUT` (5 s) per request, blocking that event
//! writer while adding load to a tier that is asking for less — or the queue
//! drain itself when `NOETL_EHDB_EVENTLOG_MIRROR_RETRY_LANES=0`, where
//! `deliver_or_lane` runs the full budget inline and one shed batch blocks
//! every execution's mirror for up to ~63 s. The backoff has
//! **no jitter**, so batches shed at the same moment retry in lockstep (+0.5 s,
//! +1 s, +2 s, ...). The #651 change deliberately leaves the retry counts and
//! backoff unchanged. Follow-up options, each an owner decision:
//! (a) add jitter to the backoff; (b) a lower retry cap for `append_refused`
//! than for transport failures (e.g. 2–3), since the hint and the sweep cover
//! the rest; (c) no inline retry for a refusal at all — hint + sweep only. Until
//! then, [`MAX_RETRIES_ENV`] / [`RETRY_BACKOFF_MS_ENV`] are the operational
//! levers.
//!
//! The worker fix — decide `appended` from the serve result, not from transport
//! success, and give a dedupe hit a real ack — is still required; this is a
//! guard. `serve_state` is only the LAST record's label and is set to
//! `append_refused` only in primary mode with a reachable service, so no label
//! proves an append landed.
//!
//! # `NOETL_EHDB_TIER_MAX_INFLIGHT` is not a server setting
//!
//! noetl/server neither defines nor reads it. It is the worker tier service's
//! append-concurrency semaphore (the worker owns the name, the default, the
//! parse and the clamp to available parallelism, and its busy reply names it);
//! ops configures it (the prod cmdbus writer manifest sets 4, and the worker may
//! clamp that lower on a small cgroup). The server only controls the pressure it
//! puts on the relay: the mirror's queue/retry lanes, `APPEND_TIMEOUT`, and
//! the retry budget ([`MAX_RETRIES_ENV`], [`RETRY_BACKOFF_MS_ENV`]). Raising
//! the worker value is a capacity knob that makes refusals rarer; it is not the
//! #651 fix, which is that a refusal must never be counted as an append.
//!
//! Default-off behind `NOETL_EHDB_EVENTLOG_MIRROR_SOURCE=server`.

use std::time::{Duration, Instant};

use serde_json::json;
use tracing::{error, warn};

use crate::handlers::event_write::EventRow;
use crate::state::AppState;

/// `NOETL_EHDB_EVENTLOG_MIRROR_SOURCE` — read by the server AND the worker.
///
/// One variable rather than two so the halves cannot disagree about who is
/// mirroring. They still *can* disagree if only one component is rolled, and
/// that shows up as a doubled record count on the comparator rather than as
/// silence — the direction to be wrong in.
pub const MIRROR_SOURCE_ENV: &str = "NOETL_EHDB_EVENTLOG_MIRROR_SOURCE";

/// How long to wait on the relay before giving up on a batch.
///
/// Short on purpose. This sits inline on the event-write path, so the cost of a
/// hung worker is bounded latency on event emission, not an unbounded stall.
///
/// This, the retry budget and the queue lanes are the only tier-load knobs the
/// server owns. `NOETL_EHDB_TIER_MAX_INFLIGHT` belongs to the worker tier
/// service and is configured by ops; see the module note (noetl/server#651).
const APPEND_TIMEOUT: Duration = Duration::from_secs(5);

/// How many times a failed delivery is retried before the batch is declared
/// lost (noetl/ai-meta#320). Default 7, i.e. up to 8 attempts.
///
/// **7 is a measured value, not a guess.** At 4 retries / 250 ms prod still
/// dropped 11 events at realistic load — every one of them the worker's tier
/// append returning `502 ... "timed out after 2s"` while the durable writer was
/// slow. The window has to outlast that, not just a connection blip. At 7/500
/// the same load moved 1350 events with **zero** dropped.
///
/// Retrying is only safe because the tier deduplicates on `event_id`
/// (noetl/ehdb#352 + noetl/worker#309, shipped in worker v5.131.0): an
/// *ambiguous* failure — request applied, response lost — is the common
/// shape here, and before the dedupe a retry of one would have written the
/// record twice. `mirror_payload` emits `event_id` as a JSON number and the
/// worker's `event_id_from_payload` reads both spellings, so the key is
/// present on every record this path sends.
///
/// **`0` restores the pre-fix behaviour exactly** (one attempt, then the batch
/// is dropped) and is the no-redeploy rollback.
pub const MAX_RETRIES_ENV: &str = "NOETL_EHDB_EVENTLOG_MIRROR_MAX_RETRIES";

/// Base delay for the retry backoff, doubled each attempt. Default 500 ms.
///
/// Sized against the two measured outages, which differ by an order of
/// magnitude: a liveness kill of the single relay endpoint lasts ~1.5 s, but a
/// slow durable writer refuses appends for far longer. 500 ms doubling over 7
/// retries spans 0.5+1+2+4+8+16+32 = 63.5 s, and with the worker's own 2 s
/// append timeout on each attempt the total window is ~80 s.
///
/// These defaults match what prod runs. A default quietly worse than the
/// deployed value is the noetl/ai-meta#267 shape: a DR re-apply drops the
/// override and silently reinstates a window known to lose events.
pub const RETRY_BACKOFF_MS_ENV: &str = "NOETL_EHDB_EVENTLOG_MIRROR_RETRY_BACKOFF_MS";

fn max_retries() -> u32 {
    std::env::var(MAX_RETRIES_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(7)
        .min(10)
}

fn retry_backoff() -> Duration {
    let ms = std::env::var(RETRY_BACKOFF_MS_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(500);
    Duration::from_millis(ms.min(10_000))
}

/// What one delivery attempt concluded.
///
/// Split from the metric label on purpose: the label says what to *count*, this
/// says what to *do next*, and conflating them is how a 501 ends up retried 5
/// times against a worker that will refuse it every time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AttemptOutcome {
    Delivered,
    /// Worth another attempt: transport failure, a 5xx/429 from the relay, or
    /// (noetl/server#651) a 2xx whose receipt is negative — see [`classify_ack`].
    Retryable(&'static str),
    /// Retrying cannot help — the worker is not rolled, or is in `worker` mode.
    Fatal(&'static str),
}

/// Classify an HTTP status into a retry decision.
///
/// Pure so the decision is testable without a relay; the mutation that made
/// 501 retryable is caught by a gate rather than by an operator watching a
/// rollout spam five attempts per batch.
pub(crate) fn classify_status(status: u16) -> AttemptOutcome {
    match status {
        // Status only. `deliver_inner` reads a 2xx body and applies
        // `classify_ack` before believing it (noetl/server#651).
        200..=299 => AttemptOutcome::Delivered,
        // 501 — rolled, but still in `worker` mode. 405 — not rolled at all.
        // Both are a rollout state, not an outage, and both are permanent
        // until someone deploys. Retrying just multiplies the log noise.
        501 | 405 => AttemptOutcome::Fatal("unconfigured"),
        // 408/429 and every 5xx are the relay being transiently unable.
        408 | 429 | 500..=599 => AttemptOutcome::Retryable("degraded"),
        // Any other 4xx is a request this server will keep getting wrong.
        _ => AttemptOutcome::Fatal("degraded"),
    }
}

/// Classify a relay reply, body included (noetl/ehdb#444).
///
/// The status alone is not enough on today's relay: a record the writer can
/// never accept — over its 1 MiB request-frame cap — comes back as the same 502
/// a busy writer produces, so it was retried eight times per pass and then
/// handed to the repair sweep, which re-sent it every two minutes, for two days,
/// on prod. The relay now says 413 for it; this also recognises the older 502
/// spelling so a server rolled before the worker is not still stuck in the loop.
pub(crate) fn classify_reply(status: u16, body: &str) -> AttemptOutcome {
    if status == 413 || (status == 502 && reply_is_all_oversize(body)) {
        return AttemptOutcome::Fatal("oversize");
    }
    classify_status(status)
}

/// What a relay's **2xx** receipt says about the append (noetl/server#651).
///
/// A 2xx means the relay answered, not that the tier appended. See the module
/// note for why each verdict is what it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AckVerdict {
    /// No negative evidence in the receipt. Includes every legacy shape (no
    /// `serve_state`, no `appended`, `{}`, empty or non-JSON body).
    Delivered,
    /// `serve_state == "append_refused"`: the tier service refused (shed) the
    /// append and the relay still answered 2xx.
    Refused,
    /// A contradictory or negative receipt; the reason names which check it
    /// failed (`short_count`, `over_count`, `invalid_count`, `outcome_not_ok`).
    Degraded(&'static str),
}

/// The `serve_state` label the worker uses for a refused append.
pub(crate) const SERVE_STATE_APPEND_REFUSED: &str = "append_refused";

/// The worker relay's `tier_query_source` label for an append that went
/// through the writer-fronted tier service (the only path whose `serve_state`
/// is per-request; see [`classify_ack`]).
pub(crate) const TIER_QUERY_SOURCE_SERVICE: &str = "service";

/// Classify a 2xx relay body for a request that carried `requested` records.
///
/// Pure so the rules are table-testable. Rules, in order:
///
/// 1. a JSON object with `serve_state == "append_refused"` whose
///    `tier_query_source` is absent (or `null`) or is `"service"`
///    → [`AckVerdict::Refused`];
/// 2. a JSON object whose `outcome` is present and is not the string `"ok"`
///    → `Degraded("outcome_not_ok")`;
/// 3. a JSON object whose `appended` is present: an unsigned integer below
///    `requested` → `Degraded("short_count")`; above it → `Degraded("over_count")`;
///    not an unsigned integer → `Degraded("invalid_count")`;
/// 4. anything else → [`AckVerdict::Delivered`].
///
/// ⚠ Rule 1 is scoped to the tier-service path. The worker's `append_reply`
/// always sets `tier_query_source` to its resolution label: `"service"` when
/// the append went through the writer-fronted tier service (there
/// `serve_state` is this request's own serve decision), `"local"` or
/// `"downgraded_local"` on the pod-local store path, where `serve_state` is
/// `eventlog::current_serve_state()` — the process's LAST recorded serve
/// decision, not this request's. On that path an `append_refused` label says
/// nothing about this append, and `appended` (which counts store outcomes
/// there) is the accurate signal, so rules 2–3 still apply. An absent field is
/// treated as the service path so a relay that omits it is not let off.
///
/// ⚠ Rule 4 is a compatibility promise, not leniency. Older workers send `{}`
/// or omit `serve_state`/`appended`; `not_primary` is a normal successful
/// shadow-mode append and `parity_diverged` means the record landed. Only
/// explicit negative evidence turns a 2xx into a failure.
///
/// The relay's empty-records reply (`{"outcome":"ok","appended":0}`) would read
/// as `short_count` against `requested >= 1`, but this server never sends an
/// empty batch (`deliver_inner` returns before POSTing one).
pub(crate) fn classify_ack(body: &str, requested: usize) -> AckVerdict {
    let parsed = serde_json::from_str::<serde_json::Value>(body);
    let Ok(serde_json::Value::Object(obj)) = parsed else {
        return AckVerdict::Delivered;
    };
    // Only the tier-service path's `serve_state` describes THIS request; see
    // the rule-1 note above.
    let per_request_serve_state = match obj.get("tier_query_source") {
        None | Some(serde_json::Value::Null) => true,
        Some(v) => v.as_str() == Some(TIER_QUERY_SOURCE_SERVICE),
    };
    if per_request_serve_state
        && obj.get("serve_state").and_then(|v| v.as_str()) == Some(SERVE_STATE_APPEND_REFUSED)
    {
        return AckVerdict::Refused;
    }
    if let Some(outcome) = obj.get("outcome") {
        if outcome.as_str() != Some("ok") {
            return AckVerdict::Degraded("outcome_not_ok");
        }
    }
    if let Some(appended) = obj.get("appended") {
        return match appended.as_u64().map(|n| n.cmp(&(requested as u64))) {
            Some(std::cmp::Ordering::Less) => AckVerdict::Degraded("short_count"),
            Some(std::cmp::Ordering::Greater) => AckVerdict::Degraded("over_count"),
            Some(std::cmp::Ordering::Equal) => AckVerdict::Delivered,
            None => AckVerdict::Degraded("invalid_count"),
        };
    }
    AckVerdict::Delivered
}

/// True when a relay reply's `errors` are all frame-cap refusals.
fn reply_is_all_oversize(body: &str) -> bool {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
        return false;
    };
    if v.get("outcome").and_then(|o| o.as_str()) == Some("refused_oversize") {
        return true;
    }
    match v.get("errors").and_then(|e| e.as_array()) {
        Some(errs) if !errs.is_empty() => errs.iter().all(|e| {
            e.as_str()
                .is_some_and(|m| m.contains("refusing to write") || m.contains("exceeds the"))
        }),
        _ => false,
    }
}

// ---- in-flight registry (noetl/ehdb#444) ----------------------------------
//
// The cross-store comparator used to decide "pending vs missing" by the clock
// alone: anything older than NOETL_EHDB_CROSSSTORE_PARITY_LAG_TOLERANCE_SECS was
// compared, whether or not it was still sitting in the mirror queue or inside a
// retry. With one batch retrying for ~63 s every two minutes, prod's queue age
// ran past the 30 s window and healthy executions were scored `missing_event`.
//
// The registry is the mirror telling the comparator what it is still holding.
// Bounded both ways so it can never blind the comparator: an entry older than
// [`INFLIGHT_MAX_AGE`] is ignored (a batch stuck that long is a real gap and
// must surface), and the map has a hard size cap.

/// How long an in-flight registration may hold an event back. Ten minutes is
/// well past the longest legitimate delivery (8 attempts ≈ 80 s, plus queue).
pub(crate) const INFLIGHT_MAX_AGE: Duration = Duration::from_secs(600);
const INFLIGHT_MAX_EXECUTIONS: usize = 50_000;

type Inflight = std::collections::HashMap<i64, std::collections::BTreeMap<i64, Instant>>;

fn inflight() -> &'static std::sync::Mutex<Inflight> {
    static M: std::sync::OnceLock<std::sync::Mutex<Inflight>> = std::sync::OnceLock::new();
    M.get_or_init(|| std::sync::Mutex::new(Inflight::new()))
}

/// Register a batch's events as handed to the mirror and not yet settled.
///
/// Keyed by `event_id`, so a batch the drain later coalesces with others
/// settles exactly the ids it carries.
pub(crate) fn register_inflight(batch: &MirrorBatch) {
    let ids = batch_event_ids(&batch.records);
    if ids.is_empty() {
        return;
    }
    if let Ok(mut g) = inflight().lock() {
        if g.len() >= INFLIGHT_MAX_EXECUTIONS && !g.contains_key(&batch.execution_id) {
            return;
        }
        let e = g.entry(batch.execution_id).or_default();
        for id in ids {
            e.insert(id, batch.enqueued_at);
        }
    }
}

/// Settle a batch: delivered, refused, or dropped — no longer in flight.
pub(crate) fn settle_inflight(batch: &MirrorBatch) {
    let ids = batch_event_ids(&batch.records);
    if let Ok(mut g) = inflight().lock() {
        if let Some(e) = g.get_mut(&batch.execution_id) {
            for id in ids {
                e.remove(&id);
            }
            if e.is_empty() {
                g.remove(&batch.execution_id);
            }
        }
    }
}

/// The smallest `event_id` the mirror still holds for an execution, if any —
/// the comparator holds back everything from it on. Registrations older than
/// [`INFLIGHT_MAX_AGE`] are ignored so a stuck batch still surfaces.
pub fn inflight_floor(execution_id: i64) -> Option<i64> {
    let g = inflight().lock().ok()?;
    g.get(&execution_id)?
        .iter()
        .find(|(_, at)| at.elapsed() < INFLIGHT_MAX_AGE)
        .map(|(id, _)| *id)
}

// ---- unmirrorable events (noetl/ehdb#444) ----------------------------------
//
// An event the relay refused as over the frame cap can never be mirrored by
// re-sending it. Remembered (bounded) so the repair sweep reports it instead of
// re-sending it forever.

const UNMIRRORABLE_CAP: usize = 10_000;

fn unmirrorable() -> &'static std::sync::Mutex<std::collections::BTreeSet<i64>> {
    static M: std::sync::OnceLock<std::sync::Mutex<std::collections::BTreeSet<i64>>> =
        std::sync::OnceLock::new();
    M.get_or_init(|| std::sync::Mutex::new(std::collections::BTreeSet::new()))
}

fn note_unmirrorable(ids: &[i64]) {
    if let Ok(mut g) = unmirrorable().lock() {
        for id in ids {
            if g.len() >= UNMIRRORABLE_CAP {
                break;
            }
            g.insert(*id);
        }
    }
}

/// Whether an event is known to be refused by the tier for its size.
pub fn is_unmirrorable(event_id: i64) -> bool {
    unmirrorable()
        .lock()
        .map(|g| g.contains(&event_id))
        .unwrap_or(false)
}

/// The `event_id`s in a batch, for the drop log.
///
/// A dropped batch is repairable only if someone can find out *which* events
/// went missing. Before noetl/ai-meta#320 the warn logged the count and not the
/// ids, so the only way to discover a loss was to diff both stores afterwards.
pub(crate) fn batch_event_ids(records: &[String]) -> Vec<i64> {
    records
        .iter()
        .filter_map(|r| {
            serde_json::from_str::<serde_json::Value>(r)
                .ok()?
                .get("event_id")?
                .as_i64()
        })
        .collect()
}

/// Which component mirrors into the event-log tier. Mirror of the worker's
/// `ehdb::mirror_source::MirrorSource`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirrorSource {
    Worker,
    Server,
}

impl MirrorSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Worker => "worker",
            Self::Server => "server",
        }
    }

    /// Anything unrecognised is `Worker` — the pre-change behaviour. A typo must
    /// leave the old mirror running, never disarm both halves and leave the tier
    /// silently empty while `NOETL_EHDB_EVENTLOG` still reads `shadow`.
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("server") => Self::Server,
            _ => Self::Worker,
        }
    }

    pub fn from_process_env() -> Self {
        Self::parse(std::env::var(MIRROR_SOURCE_ENV).ok().as_deref())
    }
}

/// Is the server the mirror producer for this process?
pub fn server_mirrors() -> bool {
    MirrorSource::from_process_env() == MirrorSource::Server
}

/// Key naming the payload contract a tier record was written under.
pub const MIRROR_PAYLOAD_VERSION_KEY: &str = "mirror_payload_version";

/// The payload contract this build writes.
///
/// **v1 (the absent value) omitted `context`.** That was invisible while the
/// tier was only ever compared on an identifying projection — `event_id`,
/// `event_type`, `step`, `status` — none of which touch it. It stops being
/// invisible the moment anything *folds* a tier record, because
/// `WorkflowState::apply_event` reads `context` (it is where `workload`,
/// `path` and `version` come from on the start event, and several branches
/// fall back to it), so a v1 record folds into a **different state** than the
/// same event read from `noetl.event`.
///
/// v2 carries `context`. The version is written explicitly rather than being
/// inferred from "is `context` present?", because a genuinely null `context`
/// and a record written before v2 are indistinguishable by that test — and
/// they must not be: one is foldable, the other is not. Inferring it would
/// reintroduce exactly the dead-default failure noetl/ai-meta#243 records,
/// where one value laundered three different causes.
pub const MIRROR_PAYLOAD_VERSION: i64 = 2;

/// The tier record for one authoritative row.
///
/// Two constraints meet here.
///
/// The comparator parses a mirrored record's identity out of `event_id`,
/// `event_type`, `step` and `status` — the field names an `ExecutorEvent`
/// serialises to, because until now every mirrored record was one. A
/// server-authored record has to answer to the same names or the comparator
/// cannot identify it, so `step` is emitted alongside `node_name` carrying the
/// same value.
///
/// The tier is also meant to *become* the log, so a record that carried only
/// those four fields would be a record you could verify and not one you could
/// serve from. The full row shape goes in as well.
pub fn mirror_payload(row: &EventRow) -> serde_json::Value {
    json!({
        // --- the comparator's identifying projection -------------------------
        "event_id": row.event_id,
        "event_type": row.event_type,
        // Same value under both names: `step` is what the worker's ExecutorEvent
        // calls it and what the comparator reads; `node_name` is what the
        // authoritative column is called.
        "step": row.node_name,
        "status": row.status,
        // --- the rest of the authoritative row -------------------------------
        "execution_id": row.execution_id,
        "catalog_id": row.catalog_id,
        "node_id": row.node_id,
        "node_name": row.node_name,
        "node_type": row.node_type,
        "parent_event_id": row.parent_event_id,
        "prev_event_id": row.prev_event_id,
        "parent_execution_id": row.parent_execution_id,
        "result": row.result,
        "meta": row.meta,
        "error": row.error,
        "worker_id": row.worker_id,
        "created_at": row.created_at,
        // Load-bearing for any reader that FOLDS this record rather than merely
        // identifying it. See MIRROR_PAYLOAD_VERSION for why its absence in v1
        // was invisible, and why the version is written rather than inferred.
        "context": row.context,
        // Provenance. A record in the tier should say which mirror wrote it —
        // without this, "the server mirror was rolled but the worker was not"
        // and "both mirrored" are the same evidence after the fact.
        "mirror_source": MirrorSource::Server.as_str(),
        // Lets a folding reader refuse a pre-v2 record as *too old to fold*
        // rather than folding it and reporting the missing `context` as a
        // digest divergence. Those are different facts and want different
        // operator responses.
        MIRROR_PAYLOAD_VERSION_KEY: MIRROR_PAYLOAD_VERSION,
    })
}

/// One HTTP client for the relay, shared across calls.
///
/// **Idle connections are not reused for long, and that is the point**
/// ([noetl/ai-meta#320](https://github.com/noetl/ai-meta/issues/320)).
/// `reqwest::Client::new()` keeps idle keep-alive connections for 90 s. The
/// relay target is a ClusterIP Service in front of a **single** pod that is
/// killed by its liveness probe several times a day
/// ([noetl/ai-meta#322](https://github.com/noetl/ai-meta/issues/322)), and
/// mirror traffic is bursty — executions arrive minutes apart. So the pooled
/// connection from the last burst is very often a socket to a pod that no
/// longer exists, and *every* retry draws another dead one from the same pool:
/// five attempts fail identically inside four seconds against a peer that is
/// perfectly healthy.
///
/// That is the shape of the losses retrying alone could not explain — the
/// 2026-09-03 muno drops happened at light load with **no** pod churn in the
/// window, and one drop recurred post-deploy at 13:21:35Z with the system pool
/// up and Ready for 100 minutes.
///
/// A 15 s idle timeout means a bursty producer opens a fresh connection almost
/// every time. One extra handshake per batch is nothing on a background mirror;
/// a silently-dead socket costs the tier an event it can never recover.
fn relay_client() -> &'static reqwest::Client {
    static C: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    C.get_or_init(|| {
        reqwest::Client::builder()
            .pool_idle_timeout(Duration::from_secs(15))
            .tcp_keepalive(Duration::from_secs(15))
            .build()
            // A builder failure would mean no TLS backend; falling back keeps the
            // mirror working rather than panicking the server at startup.
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

/// One relay-ready mirror request: the records for one execution, in order.
///
/// Carries the relay base URL rather than re-reading it at delivery time so a
/// batch enqueued under one configuration cannot be delivered under another —
/// and carries `enqueued_at` because the lag it reports is the whole point of
/// the async path being auditable.
#[derive(Debug, Clone)]
pub struct MirrorBatch {
    pub base: String,
    pub execution_id: i64,
    pub records: Vec<String>,
    pub enqueued_at: Instant,
}

/// Env var gating the projector-sink mirror (noetl/ai-meta#307).
pub const SINK_MIRROR_ENV: &str = "NOETL_EHDB_SINK_MIRROR";

/// Whether `/api/internal/events/project` mirrors what it writes.
///
/// **Default OFF, and that is a retreat, not a design.**
///
/// Mirroring this sink closes the #307 missing-event class: the projector wrote
/// 5,088 events on prod that never reached the tier, and an affected execution
/// reads n=30 in Postgres against n=29 in the tier. Enabling it did fix that —
/// post-deploy executions showed matching event counts.
///
/// It also introduced the opposite defect, which is why this flag exists.
/// Measured on prod 2026-08-31, execution 352823243654045696:
///
/// ```text
/// authoritative (mirror-expected) = 30
/// ehdb (tier)                     = 45
/// matched                         = 41   <- 41 tier records for 30 rows
/// extra_event                     = 4    <- tier records with NO authoritative row
///                                           [352824940644278272, 352824958205829120,
///                                            352824960726605824, 352824961766793216]
/// ```
///
/// So the tier gained **11 duplicates of matched rows plus 4 orphans**. The
/// duplicates and the orphans are probably two different faults, and neither
/// mechanism is pinned. Ruled out so far: the worker does not double-mirror
/// (all pools run `MIRROR_SOURCE=server`); the emit-path INSERT carries no
/// `ON CONFLICT`, so a retry aborts rather than silently re-mirroring; and the
/// sink mirrors only rows the INSERT's `RETURNING` reported as accepted, so it
/// cannot be mirroring rows Postgres rejected.
///
/// Turning it off returns the tier to the behaviour that measured
/// `extra_event = 0` over 6,951 compared events, at the cost of reopening the
/// missing-event class. That trade is deliberate: a tier holding MORE than the
/// system of record is the worse failure, because nothing downstream is looking
/// for it, and `extra_event` feeds the parity alert.
///
/// ⚠ Do not flip this on without first reproducing the duplicate mechanism in a
/// test. "It looked fine in a burst" is what produced this flag — the first
/// verification passed only because the comparator had not sampled those
/// executions yet (`compared` was 0 at the same moment `extra_event` was 0).
pub fn sink_mirror_enabled() -> bool {
    std::env::var(SINK_MIRROR_ENV)
        .ok()
        .map(|v| {
            let v = v.trim().to_ascii_lowercase();
            v == "1" || v == "true" || v == "on" || v == "enabled"
        })
        .unwrap_or(false)
}

/// Mirror a batch of authoritative rows into the event-log tier.
///
/// Called from the `emit_events` chokepoint with the rows that are about to
/// become authoritative — after terminal dedup and after chain stamping, so the
/// mirrored set is exactly the set that lands in `noetl.event` and no row is
/// mirrored that gets suppressed.
///
/// With `NOETL_EHDB_EVENTLOG_MIRROR_ASYNC` off this delivers inline, exactly as
/// it always has. With it on the batch is handed to
/// [`super::ehdb_eventlog_mirror_queue`] and this returns in microseconds; the
/// delivery, its metrics and its failure posture are unchanged, they just happen
/// on the drain task. One nuance (noetl/server#651): a negative 2xx receipt on
/// a resumed async retry lane ends the batch as `unverified` after one lane
/// retry, whereas inline delivery can exhaust its budget into `dropped`; the
/// repair/background path starts out ambiguous and hints only for
/// operator-triggered repairs. See the module section "A 2xx is not proof of an
/// append".
///
/// Never returns an error. See the module note on failure posture.
pub async fn mirror_rows(state: &AppState, rows: &[EventRow]) {
    mirror_rows_via(state, rows, MirrorPath::Live).await
}

/// The one mirror chokepoint; [`mirror_rows`] and [`mirror_rows_background`]
/// differ only in whether the live queue may carry the batch. An `unverified`
/// end hints the repair sweep ([`UnverifiedHint::Emit`]).
pub async fn mirror_rows_via(state: &AppState, rows: &[EventRow], path: MirrorPath) {
    mirror_rows_inner(state, rows, path, UnverifiedHint::Emit).await
}

/// [`mirror_rows_via`] with an explicit [`UnverifiedHint`] policy. Only the
/// background path consults it; the live path always hints.
async fn mirror_rows_inner(
    state: &AppState,
    rows: &[EventRow],
    path: MirrorPath,
    hint: UnverifiedHint,
) {
    if rows.is_empty() || !server_mirrors() {
        return;
    }
    let Some(base) = std::env::var(crate::handlers::ehdb::WORKER_QUERY_URL_ENV)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    else {
        // Asked to mirror server-side with nowhere to mirror to. This is a
        // misconfiguration, not a quiet no-op: without it the tier stays empty
        // while the worker's mirror is also disarmed, and the comparator would
        // report a missing_execution whose cause is two hops away.
        crate::metrics::record_ehdb_eventlog_mirror("unconfigured", rows.len());
        warn!(
            target: "noetl_server::ehdb_eventlog_mirror",
            "{MIRROR_SOURCE_ENV}=server but {} is unset — {} authoritative event(s) were not \
             mirrored into the event-log tier",
            crate::handlers::ehdb::WORKER_QUERY_URL_ENV,
            rows.len()
        );
        return;
    };
    let _ = state; // reserved: per-execution routing when the tier shards.

    // One request per batch, records in the order the chokepoint wrote them.
    // N concurrent single-record requests would not preserve that order, and
    // order is one of the properties the comparator checks.
    let batch = MirrorBatch {
        base,
        execution_id: rows[0].execution_id,
        records: rows.iter().map(|r| mirror_payload(r).to_string()).collect(),
        enqueued_at: Instant::now(),
    };
    register_inflight(&batch);

    if matches!(path, MirrorPath::Live) && super::ehdb_eventlog_mirror_queue::enabled() {
        // The queue settles the registration when the batch completes.
        super::ehdb_eventlog_mirror_queue::submit(batch).await;
    } else {
        match path {
            MirrorPath::Live => {
                deliver(&batch).await;
            }
            // noetl/server#651 — a background delivery is always a re-send, so
            // a negative 2xx receipt may be the worker's recent-event-id dedupe
            // reply: it ends `unverified` on the first one, never retried,
            // and hints the sweep only when `hint` says so (not for a repair
            // `sweep_once` itself invoked).
            MirrorPath::Background => {
                deliver_background(&batch, hint).await;
            }
        }
        settle_inflight(&batch);
    }
}

/// Which caller a [`mirror_rows_via`] call is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirrorPath {
    /// The event-write chokepoint: queued when the async mirror is armed.
    Live,
    /// A background re-mirror (the repair). Always delivered in the caller's
    /// task, never through the live queue (noetl/ehdb#444): a repair batch that
    /// retries for ~63 s must not hold every live execution's mirror behind it,
    /// and the repair's own after-check is only meaningful once delivery has
    /// actually happened.
    Background,
}

/// noetl/server#651 — whether a background re-send that ends `unverified`
/// hints the repair sweep.
///
/// A repair that `sweep_once` itself invoked must not: its after-check against
/// Postgres already decides that pass, `sweep_once` deliberately does not
/// re-hint a failed repair, and a hint inserted after `candidates` has drained
/// the set re-queues the execution ahead of the scan on every later pass (with
/// `max_per_pass` such executions the scan backstop never runs). An
/// operator-triggered repair keeps the hint: the execution may be outside the
/// scan's lookback window, and the hint is its follow-up.
///
/// ⚠ Scoped to the `unverified` terminal. A background retry exhaustion
/// (`dropped`) still hints whatever the origin, as it did before #651.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnverifiedHint {
    /// Hint the repair sweep (live delivery, operator-triggered repairs).
    Emit,
    /// Do not hint (a repair invoked by `sweep_once`).
    Suppress,
}

/// [`mirror_rows`] for a background caller — same payload, same delivery,
/// never queued. See [`MirrorPath::Background`]. `hint` decides whether an
/// `unverified` end hints the repair sweep; see [`UnverifiedHint`].
pub async fn mirror_rows_background(state: &AppState, rows: &[EventRow], hint: UnverifiedHint) {
    mirror_rows_inner(state, rows, MirrorPath::Background, hint).await
}

/// POST one batch to the tier relay and meter the result.
///
/// The delivery half of [`mirror_rows`], split out so the queue's drain task
/// runs **the same code** the inline path runs. Two deliverers would be two
/// failure postures, two metric spellings, and one of them would drift.
/// Which kind of transport failure this is, as a low-cardinality metric label.
///
/// ⚠ Order matters. `is_request()` is true for a great many errors including
/// timeouts, so the specific predicates have to be asked first or everything
/// collapses into `request` and the metric answers nothing — the same shape as
/// the coarse `unavailable` label it exists to refine.
///
/// Kept total (an `other` arm rather than an `Option`) so a reqwest version
/// that adds a category degrades to a countable bucket instead of vanishing.
pub(crate) fn send_error_kind(e: &reqwest::Error) -> &'static str {
    if e.is_timeout() {
        "timeout"
    } else if e.is_connect() {
        "connect"
    } else if e.is_body() {
        "body"
    } else if e.is_decode() {
        "decode"
    } else if e.is_redirect() {
        "redirect"
    } else if e.is_request() {
        "request"
    } else {
        "other"
    }
}

/// The error and every `source()` under it, joined.
///
/// `reqwest::Error`'s own `Display` for a timeout is
/// `error sending request for url (…)` — the URL and nothing about the cause.
/// The cause is in the source chain (`hyper` → `io`), which is where the
/// distinction between "timed out", "connection refused" and "connection reset
/// by peer" actually lives. Logging only the top frame is why #343's transport
/// failure had to stay a hypothesis.
pub(crate) fn error_chain(e: &reqwest::Error) -> String {
    let mut parts = vec![e.to_string()];
    let mut src: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(e);
    // Bounded: a cyclic chain would otherwise hang the write path.
    for _ in 0..8 {
        match src {
            Some(s) => {
                parts.push(s.to_string());
                src = s.source();
            }
            None => break,
        }
    }
    parts.join(" <- ")
}

/// How one batch's delivery ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeliveryResult {
    /// Durable in the tier. `attempts` is how many it took.
    Delivered { attempts: u32 },
    /// Refused in a way no retry can change (rollout state, a 4xx, an over-cap
    /// payload). Already counted under its terminal label.
    Refused(&'static str),
    /// Retries exhausted. Counted as `dropped` and hinted to the repair sweep.
    Dropped,
    /// Only returned by [`deliver_first_attempt`]: the first attempt failed in
    /// a retryable way and the batch still needs [`deliver_from`] at attempt 1.
    NeedsRetry,
    /// noetl/server#651 — a negative 2xx receipt after an ambiguous attempt,
    /// or the FIRST negative receipt on a background re-send
    /// ([`deliver_background`]). The records may already be in the tier (the
    /// worker's recent-event-id dedupe reply reads as `append_refused`), so the
    /// batch is not retried: counted as `unverified` (not `dropped`) and
    /// hinted to the repair sweep — except for a re-send from a repair that
    /// `sweep_once` invoked ([`UnverifiedHint::Suppress`]), where the repair's
    /// after-check against Postgres decides that pass. An operator-triggered
    /// repair's re-send still hints.
    Unverified,
}

/// POST one batch with the full retry budget. The inline path (and the queue
/// drain when `NOETL_EHDB_EVENTLOG_MIRROR_RETRY_LANES=0`) uses this; the repair
/// uses [`deliver_background`]; the async drain with retry lanes uses
/// [`deliver_first_attempt`] + a retry lane.
pub(crate) async fn deliver(batch: &MirrorBatch) -> DeliveryResult {
    deliver_from(batch, 0).await
}

/// [`deliver`] for [`MirrorPath::Background`] (the repair re-mirror).
///
/// noetl/server#651 — everything the repair path sends is a **re-send** of an
/// event that may already be in the tier, so the delivery starts out
/// *ambiguous*: the FIRST negative 2xx receipt (which on today's worker may be
/// the recent-event-id dedupe reply for a record that is already there) ends
/// it as `unverified` after exactly one request — never retried and never
/// counted as `dropped`. Without this, `sweep_once` (which handles candidates
/// serially) would spend the full retry budget (~63 s) per stuck execution per
/// pass and end in a false `dropped`. The repair's own after-check against
/// Postgres is authoritative there. Transport failures and 408/429/5xx are
/// still retried through the normal budget, as before.
///
/// `hint` decides whether that `unverified` end hints the repair sweep: an
/// operator-triggered repair passes [`UnverifiedHint::Emit`] and hints; a
/// re-send from a repair that `sweep_once` invoked passes
/// [`UnverifiedHint::Suppress`] and is NOT hinted — the after-check decides
/// that pass, and `sweep_once` deliberately does not re-hint failed repairs.
pub(crate) async fn deliver_background(
    batch: &MirrorBatch,
    hint: UnverifiedHint,
) -> DeliveryResult {
    deliver_inner(batch, 0, true, true, hint == UnverifiedHint::Emit).await
}

/// Make ONLY the first attempt. A retryable failure is returned as
/// [`DeliveryResult::NeedsRetry`] instead of being retried in place, so the
/// async drain can move the batch to a per-execution retry lane and keep every
/// other execution's mirror flowing (noetl/ehdb#444).
pub(crate) async fn deliver_first_attempt(batch: &MirrorBatch) -> DeliveryResult {
    deliver_inner(batch, 0, false, false, true).await
}

/// Continue a delivery from `start_attempt` (0 = fresh) to its terminal result.
///
/// `start_attempt > 0` means an earlier attempt already failed retryably, and
/// that attempt is treated as *ambiguous* (noetl/server#651): a negative 2xx
/// receipt on the resumed delivery ends it as `unverified` rather than being
/// retried. That is conservative — the earlier failure may itself have been a
/// 2xx refusal — but it keeps the signature unchanged and errs toward the
/// repair sweep rather than a ~63 s retry that may end in a false `dropped`.
pub(crate) async fn deliver_from(batch: &MirrorBatch, start_attempt: u32) -> DeliveryResult {
    deliver_inner(batch, start_attempt, true, false, true).await
}

/// `resend` (noetl/server#651): the whole delivery is a re-send of records that
/// may already be in the tier ([`MirrorPath::Background`]), so it starts out
/// ambiguous and the first negative 2xx receipt is terminal `unverified`. The
/// live path passes `false`.
///
/// `hint_unverified`: whether an `unverified` end hints the repair sweep. Only
/// a re-send from a repair `sweep_once` invoked passes `false` (see
/// [`UnverifiedHint`]); every other caller passes `true`. It does not affect
/// counters or the `dropped` hint.
async fn deliver_inner(
    batch: &MirrorBatch,
    start_attempt: u32,
    retry: bool,
    resend: bool,
    hint_unverified: bool,
) -> DeliveryResult {
    let execution_id = batch.execution_id;
    let count = batch.records.len();
    if count == 0 {
        return DeliveryResult::Delivered { attempts: 0 };
    }

    let url = format!("{}/ehdb/tiers/eventlog", batch.base.trim_end_matches('/'));
    let body = json!({ "execution_id": execution_id.to_string(), "records": batch.records });

    let retries = max_retries();
    // The backoff a fresh delivery would have reached by `start_attempt`, so a
    // batch resumed on a retry lane waits exactly what it would have waited in
    // place: 500 ms, 1 s, 2 s, ...
    let mut backoff = retry_backoff();
    for _ in 1..start_attempt {
        backoff = backoff.saturating_mul(2);
    }
    let mut last_detail = String::new();
    let start = start_attempt.min(retries);
    if start > 0 {
        // Resuming on a retry lane: wait the backoff that preceded `start`.
        tokio::time::sleep(backoff).await;
        backoff = backoff.saturating_mul(2);
    }

    // noetl/server#651 — may an EARLIER attempt of this delivery have reached
    // the tier? True after a transport error/timeout or a 408/429/5xx, and for
    // a resumed retry lane (`start > 0`, whose first failure we cannot see),
    // and from the start for a background re-send (`resend`), which is a
    // re-send by definition. Once it is true, a negative 2xx receipt is no
    // longer evidence the records are absent: the worker's recent-event-id
    // dedupe reply for an already-present record also reads `append_refused`.
    // See the module note.
    let mut prior_ambiguous = resend || start > 0;

    for attempt in start..=retries {
        // Whether THIS attempt, having failed retryably, may still have
        // reached the tier. A 2xx with a negative receipt is an explicit
        // answer, so it does not set this.
        let mut ambiguous = false;
        // This attempt got a 2xx whose receipt is negative (`classify_ack`).
        let mut negative_receipt = false;
        let outcome = match relay_client()
            .post(&url)
            .json(&body)
            .timeout(APPEND_TIMEOUT)
            .send()
            .await
        {
            Err(e) => {
                // noetl/ai-meta#343 — say WHAT the failure was.
                //
                // `attempt_total{outcome="unavailable"}` counts a timeout, a
                // refused connection and a mid-body reset identically, and
                // `e.to_string()` for a timeout is the bare
                // `error sending request for url (…)` with no source chain. So
                // the #343 investigation could not separate "the 5 s
                // APPEND_TIMEOUT is too short for a ~1.17 MB payload" from "the
                // relay dropped the connection", and both remedies are wrong
                // for the other cause.
                let kind = send_error_kind(&e);
                crate::metrics::record_ehdb_eventlog_mirror_send_error(kind);
                last_detail = format!("{kind}: {}", error_chain(&e));
                ambiguous = true;
                AttemptOutcome::Retryable("unavailable")
            }
            Ok(r) => {
                let status = r.status().as_u16();
                if (200..=299).contains(&status) {
                    // noetl/server#651 — a 2xx is not proof of an append; read
                    // the receipt.
                    match r.text().await {
                        Ok(receipt) => {
                            // (attempt label, reason for the log)
                            let negative = match classify_ack(&receipt, count) {
                                AckVerdict::Delivered => None,
                                AckVerdict::Refused => {
                                    Some(("append_refused", SERVE_STATE_APPEND_REFUSED))
                                }
                                AckVerdict::Degraded(why) => Some(("degraded", why)),
                            };
                            match negative {
                                None => AttemptOutcome::Delivered,
                                Some((label, why)) => {
                                    negative_receipt = true;
                                    last_detail = format!(
                                        "status {status} with a negative receipt ({why}): {}",
                                        receipt.chars().take(400).collect::<String>()
                                    );
                                    AttemptOutcome::Retryable(label)
                                }
                            }
                        }
                        // ⚠ A 2xx whose body could not be read (e.g. reset
                        // mid-body) stays Delivered, as before #651. The relay
                        // decided success before it started writing; treating
                        // the lost body as a failure would re-send a batch that
                        // most likely landed, and a wrong guess here is still
                        // caught by the repair sweep's scan. Logged so it is
                        // not silent.
                        Err(e) => {
                            warn!(
                                target: "noetl_server::ehdb_eventlog_mirror",
                                execution_id, events = count, status,
                                error = %error_chain(&e),
                                "event-log tier relay answered 2xx but its receipt could not be \
                                 read — counted as delivered"
                            );
                            AttemptOutcome::Delivered
                        }
                    }
                } else {
                    let detail = r.text().await.unwrap_or_default();
                    let decided = classify_reply(status, &detail);
                    // 408/429/5xx: the relay may have applied the request
                    // before failing to confirm it.
                    ambiguous = matches!(decided, AttemptOutcome::Retryable(_));
                    last_detail = format!(
                        "status {status}: {}",
                        detail.chars().take(400).collect::<String>()
                    );
                    decided
                }
            }
        };

        if negative_receipt && prior_ambiguous {
            // noetl/server#651 — a negative receipt AFTER an ambiguous attempt
            // (or on a background re-send, which is ambiguous from the start).
            // The records may well be in the tier already (the worker's
            // recent-event-id dedupe reply reads `append_refused`), so retrying
            // to exhaustion would stall the event-write path (or the serial
            // repair sweep) ~63 s and record a false `dropped`.
            // Stop, hand it to the repair sweep — which compares against
            // Postgres and either closes the gap or reports `already_complete`
            // — and count it under its own terminal label.
            //
            // ⚠ Not hinted for a re-send from a repair `sweep_once` invoked
            // (`hint_unverified == false`): that repair's after-check decides
            // this pass, and a hint inserted now would re-queue the execution
            // ahead of the scan on every later pass. See `UnverifiedHint`.
            crate::metrics::record_ehdb_eventlog_mirror("unverified", count);
            if hint_unverified {
                crate::handlers::ehdb_mirror_repair_sweep::hint(execution_id);
            }
            warn!(
                target: "noetl_server::ehdb_eventlog_mirror",
                execution_id,
                events = count,
                attempts = attempt + 1,
                resend,
                repair_hinted = hint_unverified,
                event_ids = ?batch_event_ids(&batch.records),
                detail = %last_detail,
                "event-log tier relay returned a negative 2xx receipt after an ambiguous attempt \
                 or on a background re-send — the events may or may not be in the tier; not \
                 retried (repair_hinted says whether the repair sweep was hinted; \
                 noetl/server#651)"
            );
            return DeliveryResult::Unverified;
        }

        match outcome {
            AttemptOutcome::Delivered => {
                // `recovered` rather than `mirrored` when it took more than one
                // attempt, so a pool that flaps and a pool that is healthy do
                // not read identically. Suppressing that would hide the very
                // instability the retry exists to survive.
                crate::metrics::record_ehdb_eventlog_mirror(
                    if attempt == 0 {
                        "mirrored"
                    } else {
                        "recovered"
                    },
                    count,
                );
                if attempt > 0 {
                    warn!(
                        target: "noetl_server::ehdb_eventlog_mirror",
                        execution_id, events = count, attempts = attempt + 1,
                        "event-log tier mirror recovered on retry"
                    );
                }
                return DeliveryResult::Delivered {
                    attempts: attempt + 1,
                };
            }
            AttemptOutcome::Fatal(label) => {
                crate::metrics::record_ehdb_eventlog_mirror(label, count);
                if label == "oversize" {
                    // noetl/ehdb#444 — terminal for these payloads. NOT hinted
                    // to the repair sweep: re-sending a payload the tier can
                    // never accept is the loop that held prod's alerts open.
                    let ids = batch_event_ids(&batch.records);
                    note_unmirrorable(&ids);
                    error!(
                        target: "noetl_server::ehdb_eventlog_mirror",
                        execution_id, events = count, event_ids = ?ids, detail = %last_detail,
                        "event-log tier REFUSED these events as over its frame cap — terminal, \
                         not retried and not re-sent by the repair sweep (noetl/ehdb#444)"
                    );
                } else {
                    warn!(
                        target: "noetl_server::ehdb_eventlog_mirror",
                        execution_id, events = count, detail = %last_detail,
                        "event-log tier mirror refused permanently — is the worker rolled, and is \
                         {MIRROR_SOURCE_ENV}=server set on it?"
                    );
                }
                return DeliveryResult::Refused(label);
            }
            AttemptOutcome::Retryable(label) => {
                if attempt == retries {
                    // Terminal. This is the loss, and it gets its own counter and
                    // its own level, because noetl/ai-meta#320 ran for days while
                    // every queue metric read healthy and this path filed its
                    // discards under `unavailable`, which no alert watched.
                    crate::metrics::record_ehdb_eventlog_mirror("dropped", count);
                    // noetl/ai-meta#342 — the drop is no longer terminal. Hint
                    // the repair sweep so the gap closes in seconds rather than
                    // waiting for the next scan. ⚠ This is a latency hint only:
                    // the sweep re-derives the gap by comparing the tier against
                    // Postgres, so losing this hint (restart, overflow) delays
                    // the repair, it does not lose it.
                    crate::handlers::ehdb_mirror_repair_sweep::hint(execution_id);
                    error!(
                        target: "noetl_server::ehdb_eventlog_mirror",
                        execution_id,
                        events = count,
                        attempts = attempt + 1,
                        event_ids = ?batch_event_ids(&batch.records),
                        detail = %last_detail,
                        "event-log tier mirror DROPPED events after exhausting retries — these \
                         event_ids are absent from the tier and need POST \
                         /api/ehdb/repair/executions/{execution_id}"
                    );
                    return DeliveryResult::Dropped;
                }
                // A failed attempt that will be retried is counted separately, so
                // the terminal counter keeps meaning "one per batch".
                crate::metrics::record_ehdb_eventlog_mirror_attempt(label, count);
                prior_ambiguous |= ambiguous;
                if !retry {
                    return DeliveryResult::NeedsRetry;
                }
                tokio::time::sleep(backoff).await;
                backoff = backoff.saturating_mul(2);
            }
        }
    }
    // Unreachable: the loop returns on its last attempt. Kept total.
    DeliveryResult::Dropped
}

#[cfg(test)]
mod tests {

    // ---- noetl/ai-meta#320: the mirror must not lose events silently -------
    //
    // These drive the REAL `deliver` against a controllable relay, because the
    // defect being fixed was never in a pure function: `deliver` POSTed once and
    // returned `()`, so no test of a decision helper could have seen it. The
    // assertions are on the terminal metric and on the number of requests the
    // relay actually received.

    use super::{
        batch_event_ids, classify_reply, classify_status, deliver, deliver_first_attempt,
        deliver_from, inflight_floor, is_unmirrorable, max_retries, register_inflight,
        settle_inflight, AttemptOutcome, DeliveryResult, MirrorBatch, INFLIGHT_MAX_AGE,
        MAX_RETRIES_ENV, RETRY_BACKOFF_MS_ENV,
    };
    use std::time::Duration;

    /// A relay that answers every request with `code` and `body`.
    async fn fixed_relay(code: u16, body: &'static str) -> (String, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let h = h.clone();
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = vec![0u8; 65536];
                    let _ = sock.read(&mut buf).await;
                    h.fetch_add(1, Ordering::SeqCst);
                    let resp = format!(
                        "HTTP/1.1 {code} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.flush().await;
                });
            }
        });
        (format!("http://{addr}"), hits)
    }

    fn batch_for(base: &str, execution_id: i64, ids: &[i64]) -> MirrorBatch {
        MirrorBatch {
            execution_id,
            ..batch(base, ids)
        }
    }

    // ---- noetl/ehdb#444 ---------------------------------------------------

    /// The prod reply for the over-cap record, verbatim in shape: a 502 whose
    /// every error is the writer's frame-cap refusal.
    const PROD_OVERSIZE_502: &str = r#"{"status":"error","outcome":"unavailable","errors":["eventlog: did not land in full: appended=0 requested=1: write: refusing to write a 1259070-byte request frame; the reader cap is 1048576 bytes"]}"#;

    #[test]
    fn an_over_cap_reply_is_terminal_not_retryable() {
        assert_eq!(classify_reply(413, ""), AttemptOutcome::Fatal("oversize"));
        assert_eq!(
            classify_reply(502, PROD_OVERSIZE_502),
            AttemptOutcome::Fatal("oversize"),
            "the 502 today's relay sends for an over-cap record must stop the retry loop"
        );
        assert_eq!(
            classify_reply(502, r#"{"outcome":"refused_oversize"}"#),
            AttemptOutcome::Fatal("oversize")
        );
        // Teeth: a 502 that is NOT all-oversize stays retryable.
        assert!(matches!(
            classify_reply(
                502,
                r#"{"errors":["write: refusing to write a 2000000-byte request frame","connect: refused"]}"#
            ),
            AttemptOutcome::Retryable(_)
        ));
        assert!(matches!(
            classify_reply(502, "{}"),
            AttemptOutcome::Retryable(_)
        ));
        assert!(matches!(
            classify_reply(502, "not json"),
            AttemptOutcome::Retryable(_)
        ));
        assert_eq!(classify_reply(503, ""), classify_status(503));
    }

    /// ⭐ The loop that held prod's alerts open for two days: an over-cap
    /// record is sent ONCE, counted `oversize`, remembered as unmirrorable,
    /// and NOT hinted back to the repair sweep.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_oversize_refusal_is_sent_once_and_not_hinted_for_repair() {
        std::env::set_var(MAX_RETRIES_ENV, "7");
        std::env::set_var(RETRY_BACKOFF_MS_ENV, "1");
        let (base, hits) = fixed_relay(502, PROD_OVERSIZE_502).await;
        let exec = 444_001;
        let before_over = outcome_count("oversize");
        let before_drop = outcome_count("dropped");

        let r = deliver(&batch_for(&base, exec, &[444_111])).await;

        assert_eq!(r, DeliveryResult::Refused("oversize"));
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "no retries for a payload that can never fit"
        );
        assert_eq!(outcome_count("oversize") - before_over, 1);
        assert_eq!(outcome_count("dropped") - before_drop, 0, "not a drop");
        assert!(
            is_unmirrorable(444_111),
            "the repair must be able to skip it"
        );
        assert!(
            !crate::handlers::ehdb_mirror_repair_sweep::is_hinted(exec),
            "hinting it would re-send it every sweep — the #444 loop"
        );
        std::env::remove_var(MAX_RETRIES_ENV);
        std::env::remove_var(RETRY_BACKOFF_MS_ENV);
    }

    /// The first-attempt split the retry lanes are built on: one request, and
    /// a retryable failure handed back instead of retried in place.
    #[tokio::test]
    #[serial_test::serial]
    async fn the_first_attempt_hands_back_a_retryable_failure() {
        std::env::set_var(MAX_RETRIES_ENV, "7");
        std::env::set_var(RETRY_BACKOFF_MS_ENV, "1");
        let (base, hits) = fake_relay(usize::MAX, 503).await;
        let r = deliver_first_attempt(&batch_for(&base, 444_002, &[1])).await;
        assert_eq!(r, DeliveryResult::NeedsRetry);
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // A resumed delivery makes exactly the REMAINING attempts (7 of 8).
        let before_drop = outcome_count("dropped");
        let r = deliver_from(&batch_for(&base, 444_002, &[1]), 1).await;
        assert_eq!(r, DeliveryResult::Dropped);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            8,
            "1 first + 7 resumed = the old budget of 8"
        );
        assert_eq!(outcome_count("dropped") - before_drop, 1);

        // And a resumed success is `recovered`, not `mirrored`.
        let (base, _) = fake_relay(0, 503).await;
        let before = outcome_count("recovered");
        let r = deliver_from(&batch_for(&base, 444_002, &[1]), 1).await;
        assert_eq!(r, DeliveryResult::Delivered { attempts: 2 });
        assert_eq!(outcome_count("recovered") - before, 1);
        std::env::remove_var(MAX_RETRIES_ENV);
        std::env::remove_var(RETRY_BACKOFF_MS_ENV);
    }

    /// The comparator's in-flight floor: registered ids hold back, settled ids
    /// release, and coalesced batches settle exactly what they carry.
    #[test]
    fn the_inflight_floor_tracks_registered_and_settled_ids() {
        let exec = 444_003;
        assert_eq!(inflight_floor(exec), None);
        let a = batch_for("http://x", exec, &[30, 31]);
        let b = batch_for("http://x", exec, &[40]);
        register_inflight(&a);
        register_inflight(&b);
        assert_eq!(inflight_floor(exec), Some(30));
        settle_inflight(&a);
        assert_eq!(inflight_floor(exec), Some(40));
        // A coalesced batch (the drain merges per execution) settles its ids.
        let mut merged = batch_for("http://x", exec, &[40]);
        merged
            .records
            .extend(batch_for("http://x", exec, &[41]).records);
        register_inflight(&batch_for("http://x", exec, &[41]));
        settle_inflight(&merged);
        assert_eq!(
            inflight_floor(exec),
            None,
            "fully settled executions hold nothing back"
        );
    }

    /// The floor can never blind the comparator: a stuck registration ages out.
    #[test]
    fn a_stuck_inflight_registration_ages_out() {
        let exec = 444_004;
        let mut stuck = batch_for("http://x", exec, &[7]);
        stuck.enqueued_at = Instant::now()
            .checked_sub(INFLIGHT_MAX_AGE + Duration::from_secs(1))
            .expect("monotonic clock far enough from boot");
        register_inflight(&stuck);
        assert_eq!(
            inflight_floor(exec),
            None,
            "a batch stuck past INFLIGHT_MAX_AGE must surface as missing, not stay pending"
        );
        settle_inflight(&stuck);
    }
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Instant;

    fn outcome_count(outcome: &str) -> u64 {
        crate::metrics::ehdb_eventlog_mirror_total()
            .with_label_values(&[outcome])
            .get()
    }
    fn attempt_count(outcome: &str) -> u64 {
        crate::metrics::ehdb_eventlog_mirror_attempt_total()
            .with_label_values(&[outcome])
            .get()
    }

    /// A relay that answers the first `fail_times` requests with `code`, then 200.
    /// Returns (base_url, hits).
    async fn fake_relay(fail_times: usize, code: u16) -> (String, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let h = h.clone();
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = vec![0u8; 65536];
                    let _ = sock.read(&mut buf).await;
                    let n = h.fetch_add(1, Ordering::SeqCst);
                    let status = if n < fail_times { code } else { 200 };
                    let body = b"{}";
                    let resp = format!(
                        "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.write_all(body).await;
                    let _ = sock.flush().await;
                });
            }
        });
        (format!("http://{addr}"), hits)
    }

    fn batch(base: &str, ids: &[i64]) -> MirrorBatch {
        MirrorBatch {
            base: base.to_string(),
            execution_id: 4242,
            records: ids
                .iter()
                .map(|i| format!(r#"{{"event_id":{i},"event_type":"t"}}"#))
                .collect(),
            enqueued_at: Instant::now(),
        }
    }

    /// **The gate the whole fix exists for.** A batch the relay never accepts
    /// must land on `dropped` — never on nothing, and never only on a label no
    /// alert watches.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_undeliverable_batch_is_counted_as_dropped_not_silently_discarded() {
        std::env::set_var(MAX_RETRIES_ENV, "2");
        std::env::set_var(RETRY_BACKOFF_MS_ENV, "1");
        let (base, hits) = fake_relay(usize::MAX, 503).await;

        let before_dropped = outcome_count("dropped");
        let before_attempt = attempt_count("degraded");
        deliver(&batch(&base, &[11, 22, 33])).await;

        assert_eq!(
            outcome_count("dropped") - before_dropped,
            3,
            "a batch that was never accepted must increment the `dropped` counter by its event \
             count — this is the only signal that authoritative events will never reach the tier"
        );
        assert_eq!(
            attempt_count("degraded") - before_attempt,
            6,
            "the two retried attempts must be counted per-attempt (2 attempts x 3 events)"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            3,
            "max_retries=2 means 3 attempts total"
        );
        std::env::remove_var(MAX_RETRIES_ENV);
        std::env::remove_var(RETRY_BACKOFF_MS_ENV);
    }

    /// Retrying has to actually recover, or the fix is only better logging.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_transient_failure_is_retried_and_recovers() {
        std::env::set_var(MAX_RETRIES_ENV, "4");
        std::env::set_var(RETRY_BACKOFF_MS_ENV, "1");
        let (base, hits) = fake_relay(2, 503).await;

        let before_rec = outcome_count("recovered");
        let before_drop = outcome_count("dropped");
        deliver(&batch(&base, &[7, 8])).await;

        assert_eq!(
            outcome_count("recovered") - before_rec,
            2,
            "a delivery that succeeded on attempt 3 must be counted as `recovered`, so a flapping \
             relay is still visible"
        );
        assert_eq!(
            outcome_count("dropped") - before_drop,
            0,
            "nothing was lost, so `dropped` must not move"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 3, "two failures then success");
        std::env::remove_var(MAX_RETRIES_ENV);
        std::env::remove_var(RETRY_BACKOFF_MS_ENV);
    }

    /// `max_retries=0` must reproduce the pre-fix behaviour exactly — that is the
    /// no-redeploy rollback, and a rollback that changes the request count is not
    /// a rollback.
    #[tokio::test]
    #[serial_test::serial]
    async fn zero_retries_is_one_attempt_and_still_reports_the_loss() {
        std::env::set_var(MAX_RETRIES_ENV, "0");
        let (base, hits) = fake_relay(usize::MAX, 503).await;

        let before = outcome_count("dropped");
        deliver(&batch(&base, &[1])).await;

        assert_eq!(hits.load(Ordering::SeqCst), 1, "no retries means one POST");
        assert_eq!(
            outcome_count("dropped") - before,
            1,
            "even with retries disabled the loss must be counted — the pre-fix behaviour was to \
             file it under `unavailable`, which is why it went unnoticed"
        );
        std::env::remove_var(MAX_RETRIES_ENV);
    }

    /// A rollout state must not be retried: 501/405 mean "deploy something",
    /// and five attempts per batch against them is pure noise.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_rollout_state_is_not_retried() {
        std::env::set_var(MAX_RETRIES_ENV, "4");
        std::env::set_var(RETRY_BACKOFF_MS_ENV, "1");
        let (base, hits) = fake_relay(usize::MAX, 501).await;

        let before_unconf = outcome_count("unconfigured");
        let before_drop = outcome_count("dropped");
        deliver(&batch(&base, &[5])).await;

        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "501 is permanent until a deploy; retrying it multiplies log noise without a chance \
             of succeeding"
        );
        assert_eq!(outcome_count("unconfigured") - before_unconf, 1);
        assert_eq!(
            outcome_count("dropped") - before_drop,
            0,
            "`unconfigured` is a rollout state, not data loss; conflating them would make the \
             loss counter unreadable during any rollout"
        );
        std::env::remove_var(MAX_RETRIES_ENV);
        std::env::remove_var(RETRY_BACKOFF_MS_ENV);
    }

    #[test]
    fn status_classification_separates_retryable_from_permanent() {
        assert_eq!(classify_status(200), AttemptOutcome::Delivered);
        assert_eq!(classify_status(501), AttemptOutcome::Fatal("unconfigured"));
        assert_eq!(classify_status(405), AttemptOutcome::Fatal("unconfigured"));
        assert_eq!(classify_status(503), AttemptOutcome::Retryable("degraded"));
        assert_eq!(classify_status(500), AttemptOutcome::Retryable("degraded"));
        assert_eq!(classify_status(429), AttemptOutcome::Retryable("degraded"));
        assert_eq!(
            classify_status(400),
            AttemptOutcome::Fatal("degraded"),
            "a malformed request will be malformed on every retry"
        );
    }

    /// The drop log is the only thing that makes a loss repairable without
    /// diffing both stores, so the ids have to actually come out.
    #[test]
    fn the_drop_log_can_name_the_lost_events() {
        let b = batch("http://x", &[900, 901]);
        assert_eq!(batch_event_ids(&b.records), vec![900, 901]);
        assert!(
            batch_event_ids(&["not json".to_string()]).is_empty(),
            "an unparseable record must not panic the drop path"
        );
    }

    #[test]
    #[serial_test::serial]
    fn retry_count_defaults_and_is_bounded() {
        std::env::remove_var(MAX_RETRIES_ENV);
        assert_eq!(
            max_retries(),
            7,
            "default — the value proven on prod, not the original 4"
        );
        std::env::set_var(MAX_RETRIES_ENV, "0");
        assert_eq!(max_retries(), 0, "0 is honoured — it is the rollback");
        std::env::set_var(MAX_RETRIES_ENV, "banana");
        assert_eq!(max_retries(), 7, "junk falls back to the default");
        std::env::set_var(MAX_RETRIES_ENV, "9999");
        assert_eq!(max_retries(), 10, "clamped");
        std::env::remove_var(MAX_RETRIES_ENV);
    }

    /// `dropped` must be in the pinned label set, or a server that has never
    /// dropped and a server built before the counter existed look identical.
    /// The relay client must not hand back 90-second-old idle sockets.
    ///
    /// Asserted on the source because `reqwest::Client` exposes none of its pool
    /// configuration for inspection. Needles are assembled rather than written
    /// out, because `include_str!` includes this test: a literal spelling would
    /// match itself and the guard would pass on its own text.
    #[test]
    fn the_relay_client_bounds_idle_connection_reuse() {
        let me = include_str!("ehdb_eventlog_mirror.rs");
        assert!(
            me.len() > 20_000,
            "the guard extracted an implausibly small source — it is not measuring this file"
        );
        let init_at = me
            .find("fn relay_client()")
            .expect("the relay client constructor must still exist");
        let body = &me[init_at..init_at + 1200];
        let idle = format!("pool_idle{}_timeout(", "");
        assert!(
            body.contains(&idle),
            "relay_client must bound idle connection reuse — the default 90s pool hands dead \
             sockets to every retry when the single-pod relay target restarts, which is exactly \
             the loss this fix exists to stop"
        );
        let bare = format!("get_or_init(reqwest::Client{}::new)", "");
        assert!(
            !body.contains(&bare),
            "relay_client fell back to the default-pooled client"
        );
    }

    #[test]
    fn the_loss_label_is_pinned_so_absent_is_not_zero() {
        assert!(
            crate::metrics::EHDB_EVENTLOG_MIRROR_OUTCOMES.contains(&"dropped"),
            "the loss counter must be pinned at 0 like every other closed label set"
        );
        assert!(crate::metrics::EHDB_EVENTLOG_MIRROR_OUTCOMES.contains(&"recovered"));
    }

    /// The fold reads `context`; the payload must therefore carry it.
    ///
    /// Guarding the *field* and not just the version, because a version bump
    /// with the field still missing is the failure this whole change exists to
    /// end — and it would advertise itself as fixed.
    #[test]
    fn a_mirrored_record_carries_the_context_the_fold_reads() {
        let row = crate::handlers::event_write::EventRow::new(
            7,
            42,
            1,
            "execution.start",
            "STARTED",
            chrono::Utc::now(),
        )
        .with_context(serde_json::json!({"workload": {"k": "v"}, "path": "p", "version": "1"}));
        let p = mirror_payload(&row);

        assert_eq!(
            p.get("context")
                .and_then(|c| c.get("path"))
                .and_then(|v| v.as_str()),
            Some("p"),
            "context is absent from the mirrored record — a fold of it cannot equal a fold of \
             noetl.event, and the difference shows up as a digest divergence"
        );
        assert_eq!(
            p.get(MIRROR_PAYLOAD_VERSION_KEY).and_then(|v| v.as_i64()),
            Some(MIRROR_PAYLOAD_VERSION)
        );
    }

    /// A null `context` still produces the key, and the version still says v2.
    ///
    /// This is the case that makes the explicit version load-bearing: a record
    /// whose context is genuinely null is byte-identical, on the `context` key
    /// alone, to a v1 record written before the field existed. One is foldable
    /// and one is not, so the reader cannot be left to infer which it has.
    #[test]
    fn a_null_context_is_still_v2_and_therefore_still_foldable() {
        let row = crate::handlers::event_write::EventRow::new(
            8,
            42,
            1,
            "step.enter",
            "RUNNING",
            chrono::Utc::now(),
        );
        let p = mirror_payload(&row);
        assert!(p.get("context").is_some_and(|c| c.is_null()));
        assert_eq!(
            p.get(MIRROR_PAYLOAD_VERSION_KEY).and_then(|v| v.as_i64()),
            Some(MIRROR_PAYLOAD_VERSION),
            "a genuinely-null context must not be mistakable for a pre-v2 record"
        );
    }

    /// The identifying projection the comparator reads is untouched by v2.
    #[test]
    fn v2_does_not_disturb_the_comparators_identifying_fields() {
        let row = crate::handlers::event_write::EventRow::new(
            9,
            42,
            1,
            "step.exit",
            "COMPLETED",
            chrono::Utc::now(),
        )
        .with_node("fetch");
        let p = mirror_payload(&row);
        assert_eq!(p.get("event_id").and_then(|v| v.as_i64()), Some(9));
        assert_eq!(
            p.get("event_type").and_then(|v| v.as_str()),
            Some("step.exit")
        );
        assert_eq!(p.get("step").and_then(|v| v.as_str()), Some("fetch"));
        assert_eq!(p.get("status").and_then(|v| v.as_str()), Some("COMPLETED"));
    }
    use super::*;
    use chrono::{DateTime, Utc};

    fn row() -> EventRow {
        EventRow::new(
            991,
            7,
            3,
            "command.completed",
            "success",
            DateTime::parse_from_rfc3339("2026-08-11T12:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
        )
        .with_node("step1")
    }

    #[test]
    fn unrecognised_source_stays_on_the_worker_mirror() {
        assert_eq!(MirrorSource::parse(None), MirrorSource::Worker);
        assert_eq!(MirrorSource::parse(Some("")), MirrorSource::Worker);
        assert_eq!(MirrorSource::parse(Some("srever")), MirrorSource::Worker);
        assert_eq!(MirrorSource::parse(Some("worker")), MirrorSource::Worker);
    }

    #[test]
    fn server_is_recognised_case_and_space_insensitively() {
        for v in ["server", "SERVER", " Server "] {
            assert_eq!(MirrorSource::parse(Some(v)), MirrorSource::Server, "{v:?}");
        }
    }

    #[test]
    fn the_payload_answers_to_the_comparators_field_names() {
        // The comparator reads `event_id`, `event_type`, `step`, `status` — the
        // ExecutorEvent names. A server-authored record that omitted `step`
        // would be reported as a payload divergence on every event, so this is
        // the contract between the two halves, asserted on the value the wire
        // carries rather than on the code that builds it.
        let p = mirror_payload(&row());
        assert_eq!(p["event_id"], 991);
        assert_eq!(p["event_type"], "command.completed");
        assert_eq!(p["step"], "step1");
        assert_eq!(p["status"], "success");
        // and the full row is there too, so the tier could serve from it.
        assert_eq!(p["node_name"], "step1");
        assert_eq!(p["execution_id"], 7);
        assert_eq!(p["mirror_source"], "server");
    }

    #[test]
    fn step_and_node_name_never_disagree() {
        // They carry one value under two names; if a later edit sourced them
        // separately the comparator would see a payload divergence the row
        // itself does not have.
        let p = mirror_payload(&row());
        assert_eq!(p["step"], p["node_name"]);
    }

    /// Every place the server writes `noetl.event` outside the chokepoint must
    /// also mirror — the guard for noetl/ai-meta#263.
    ///
    /// The mirror lives in `event_write::emit_events`, described there as "the
    /// one chokepoint every authoritative event passes through". It is not: two
    /// sites in `handlers::events` write the table directly, in-transaction, on
    /// the branch `should_publish` takes when it returns false. That branch is
    /// the ONLY branch a **system-pool** execution can take (`is_system_execution`
    /// is one of `should_publish`'s three false conditions), so `system/*`
    /// playbooks mirrored every event except the ones written there — 11 of 13 on
    /// every hourly `system/scheduled_cleanup`, on a tier that is `primary`.
    ///
    /// Counting `INSERT INTO noetl.event` rather than naming the two known sites:
    /// a third one added later is the failure this is here to catch, and a test
    /// that lists the sites it already knows about cannot catch it.
    /// Every mirrored INSERT must PERSIST the columns it MIRRORS.
    ///
    /// The sibling guard below counts INSERT sites against mirror sites, so a new
    /// writer cannot bypass the mirror. It never asked whether a writer that *does*
    /// mirror stores what it sent — and `handlers::events::handle_batch_events` did
    /// not: it serialised the full 17-column `EventRow` to the tier and persisted
    /// **12**, silently dropping `parent_execution_id`, `parent_event_id`,
    /// `node_type`, `context` and `error` from the system of record
    /// (noetl/ai-meta#326).
    ///
    /// That asymmetry is invisible from either side alone. The tier looks complete
    /// because it is; Postgres looks complete because nothing compared it to
    /// anything. It surfaced only when the cross-store comparator was widened to
    /// read content (noetl/ai-meta#325) — and then it read as the *tier* having
    /// extra data rather than as the log having lost it.
    ///
    /// The mirrored column set is taken by CALLING `mirror_payload` on a fully
    /// populated row, not by pattern-matching its source: a regex over the producer
    /// drifts from the producer, which is the failure class this file exists for.
    /// Column order and bind order must correspond, one for one.
    ///
    /// Widening an INSERT is the moment this breaks: five columns and five binds
    /// appended in different orders compiles, runs, and writes `context` into
    /// `error` for every event thereafter. There is no type error to catch it —
    /// both are `Option<Value>` / `Option<String>` shaped enough to swap — and no
    /// row would look wrong in isolation.
    ///
    /// Checks the count, which is what actually goes wrong; the order is asserted
    /// on the tail the noetl/ai-meta#326 fix appended, where the risk is.
    /// The embedded shadow must cover **every** site the mirror covers.
    ///
    /// ⚠ Both exist for the same reason: `emit_events` is NOT the only writer of
    /// `noetl.event`. Two sites in `handlers::events` write the table directly,
    /// in-transaction, on the branch `should_publish` takes when it returns false
    /// -- the only branch a system-pool execution can take (noetl/ai-meta#263).
    ///
    /// Measured on prod 2026-09-09 before the fix: the embedded engine held 12 of
    /// 14 events for an hourly `system/scheduled_cleanup`, missing exactly the
    /// rows written at those sites. The write path could not see it -- every
    /// append it made succeeded, so `append_failed` stayed 0. It surfaced only
    /// when the READ comparison was built (noetl/ai-meta#332).
    ///
    /// Counting both, rather than naming the sites: a guard that names them
    /// drifts the moment a third bypass is added, which is the failure class this
    /// file already exists for.
    #[test]
    fn the_embedded_shadow_covers_every_site_the_mirror_covers() {
        let src = include_str!("events.rs");
        let code = src.split("#[cfg(test)]").next().unwrap();
        assert!(
            code.contains("pub async fn handle_event"),
            "non-test slice lost handle_event -- the extraction broke and a guard \
             measuring nothing passes"
        );
        let mirrors = code.matches("ehdb_eventlog_mirror::mirror_rows(").count();
        let shadows = code.matches("ehdb_embedded::shadow_append(").count();
        assert!(
            mirrors >= 2,
            "expected >=2 mirror sites in events.rs, found {mirrors} -- the slice \
             is wrong or the bypass moved"
        );
        assert_eq!(
            mirrors, shadows,
            "events.rs mirrors {mirrors} direct-write site(s) but shadows {shadows}. \
             Every site that writes noetl.event outside the emit chokepoint must \
             append to the embedded engine too, or the engine silently holds an \
             incomplete log for exactly the system-pool executions that take that \
             branch -- invisible from the write side, because those appends never \
             happen at all."
        );
    }

    #[test]
    fn insert_column_and_bind_counts_agree() {
        let src = include_str!("events.rs");
        // The TABLE is `noetl.event`, so the match must end at a table-name
        // boundary.  A bare prefix also matches `noetl.event_dead_letter` — a
        // different table whose shape is deliberately different, because it exists
        // to accept a row the constrained one rejected — and these guards then
        // report it as a truncating `noetl.event` writer.  This is precision, not
        // leniency: every real `noetl.event` INSERT still matches.
        let needle = format!("INSERT INTO noetl.event{}", "");
        let same_table = |src: &str, i: usize| -> bool {
            !matches!(
                src[i + needle.len()..].chars().next(),
                Some(c) if c == '_' || c.is_alphanumeric()
            )
        };
        let mut checked = 0;
        for (i, _) in src.match_indices(&needle) {
            if !same_table(src, i) {
                continue; // a different table that merely shares the prefix
            }
            let rest = &src[i..];
            let open = rest.find('(').expect("column list opens");
            let close = rest.find(')').expect("column list closes");
            let cols: Vec<String> = rest[open + 1..close]
                .lines()
                .map(|l| l.split("--").next().unwrap_or(""))
                .collect::<Vec<_>>()
                .join(" ")
                .replace('\\', " ")
                .split(',')
                .map(|c| c.split_whitespace().collect::<String>())
                .filter(|c| !c.is_empty())
                .collect();

            // The bind sequence is whatever `.bind(`/`.push_bind(` calls follow,
            // up to the statement's execution.
            let after = &rest[close..];
            let end = after
                .find(".execute(")
                .or_else(|| after.find("});"))
                .unwrap_or(after.len());
            let body = &after[..end];
            let binds = body.matches(".bind(").count() + body.matches(".push_bind(").count();

            assert_eq!(
                cols.len(),
                binds,
                "an INSERT lists {} columns but binds {} values — a widened column \
                 list with a mismatched bind list writes every subsequent column \
                 into the wrong field, and nothing type-checks it. Columns: {cols:?}",
                cols.len(),
                binds
            );
            // The tail appended by noetl/ai-meta#326, in the order it must keep.
            let tail = [
                "node_type",
                "parent_event_id",
                "parent_execution_id",
                "context",
                "error",
            ];
            if cols.len() >= tail.len() {
                let got: Vec<&str> = cols[cols.len() - tail.len()..]
                    .iter()
                    .map(|s| s.as_str())
                    .collect();
                if got.contains(&"parent_execution_id") {
                    assert_eq!(
                        got, tail,
                        "the noetl/ai-meta#326 tail must stay in bind order"
                    );
                }
            }
            checked += 1;
        }
        assert!(
            checked >= 2,
            "expected both INSERT sites, checked {checked}"
        );
    }

    /// **No INSERT into `noetl.event` may persist fewer columns than the row
    /// carries** — whether or not it mirrors (noetl/ai-meta#327).
    ///
    /// The sibling guard below asserts it only for writers that *mirror*, and that
    /// invariant is too narrow: it is stated in terms of a behaviour the writer
    /// happens to have rather than the property that matters. On an EHDB bus
    /// `emit_events` PUBLISHES instead of inserting, so the live Postgres writer is
    /// `services::internal::project_events` — which does not mirror, sat outside
    /// the narrow invariant, and dropped `parent_execution_id` for every child
    /// execution on prod (noetl/ai-meta#326).
    ///
    /// ⚠ Which writer is REACHABLE is a question about configuration, not about
    /// code. That is why this guard covers every site rather than the ones a reader
    /// guesses are live: the previous fix was aimed at two real defects that simply
    /// were not on the path prod takes.
    ///
    /// Sites that legitimately store a subset are listed explicitly, so an
    /// exclusion is a decision someone wrote down rather than an absence nobody
    /// noticed — and the list is asserted to be exactly what is expected, so a NEW
    /// truncating writer fails here instead of joining it silently.
    #[test]
    fn no_event_insert_persists_fewer_columns_than_the_row_carries() {
        use crate::handlers::event_write::EventRow;

        let row = EventRow::new(1, 2, 3, "call.done", "COMPLETED", chrono::Utc::now())
            .with_nodes("n1", "step-a")
            .with_node_type("task")
            .with_parent_event_id(4)
            .with_prev_event_id(Some(5))
            .with_parent_execution_id(Some(6))
            .with_context(serde_json::json!({"k": "v"}))
            .with_result(serde_json::json!({"r": 1}))
            .with_meta(serde_json::json!({"m": 1}))
            .with_error(Some("boom".to_string()))
            .with_worker_id(Some("w-1".to_string()));
        let payload = mirror_payload(&row);
        let not_columns = ["step", "mirror_source", MIRROR_PAYLOAD_VERSION_KEY];
        let row_columns: Vec<&str> = payload
            .as_object()
            .expect("payload is an object")
            .keys()
            .map(|k| k.as_str())
            .filter(|k| !not_columns.contains(k))
            .collect();
        assert!(
            row_columns.len() >= 15,
            "only {} row-backed columns — the extraction broke and a guard \
             measuring nothing passes",
            row_columns.len()
        );

        // Documented exclusions. Each needs a reason, not just an entry.
        //
        //   handlers/internal.rs :: events_materialize — a 10-column sink that is
        //   NOT live (`noetl_events_materialized_total` reads 0 on prod). Left
        //   truncating deliberately rather than changed as a side effect of this
        //   guard; tracked on noetl/ai-meta#327. If anything ever routes to it,
        //   it reintroduces exactly the #326 loss.
        //
        // ⚠ `db/queries/event.rs :: insert_event` WAS on this list and has been
        // removed, because it no longer truncates (noetl/ai-meta#327): it now
        // takes and binds `prev_event_id` and `error`. The honesty assertion
        // below is what forced the removal — leaving a stale entry here is how an
        // exclusion list comes to excuse a site nobody re-examined.
        //
        // Its callers are all methods on `EventService`, which is **never
        // constructed** anywhere in the binary (`ExecutionService::new` at
        // main.rs is the working control for that search idiom). So the path is
        // latent like the one above; the fix is a landmine removal, not a live
        // repair, and it is deliberately NOT claimed as live-validated.
        let known_truncating = ["handlers/internal.rs"];

        // The TABLE is `noetl.event`, so the match must end at a table-name
        // boundary.  A bare prefix also matches `noetl.event_dead_letter` — a
        // different table whose shape is deliberately different, because it exists
        // to accept a row the constrained one rejected — and these guards then
        // report it as a truncating `noetl.event` writer.  This is precision, not
        // leniency: every real `noetl.event` INSERT still matches.
        let needle = format!("INSERT INTO noetl.event{}", "");
        let same_table = |src: &str, i: usize| -> bool {
            !matches!(
                src[i + needle.len()..].chars().next(),
                Some(c) if c == '_' || c.is_alphanumeric()
            )
        };
        let mut offenders: Vec<String> = Vec::new();
        let mut scanned = 0;
        for (file, src) in [
            ("handlers/events.rs", include_str!("events.rs")),
            ("handlers/event_write.rs", include_str!("event_write.rs")),
            ("handlers/internal.rs", include_str!("internal.rs")),
            (
                "services/internal.rs",
                include_str!("../services/internal.rs"),
            ),
            (
                "db/queries/event.rs",
                include_str!("../db/queries/event.rs"),
            ),
        ] {
            for (i, _) in src.match_indices(&needle) {
                if !same_table(src, i) {
                    continue; // a different table that merely shares the prefix
                }
                // Strip `--` comments BEFORE locating the parens, not after: a
                // comment containing a `)` — e.g. "(emit_events publishes rather
                // than inserting)" — otherwise closes the column list early and the
                // guard reports columns missing that are listed just below it.
                // Observed while writing the noetl/ai-meta#327 fix this verifies.
                let window: String = src[i..]
                    .lines()
                    .take(40)
                    .map(|l| l.split("--").next().unwrap_or(""))
                    .collect::<Vec<_>>()
                    .join("\n");
                let open = window.find('(').expect("column list opens");
                let close = window[open..]
                    .find(')')
                    .map(|c| open + c)
                    .expect("column list closes");
                let cols: String = window[open + 1..close]
                    .replace('\\', " ")
                    .split_whitespace()
                    .collect();
                scanned += 1;
                let missing: Vec<&str> = row_columns
                    .iter()
                    .copied()
                    .filter(|c| !cols.split(',').any(|listed| listed == *c))
                    .collect();
                if !missing.is_empty() {
                    offenders.push(format!("{file} drops {missing:?}"));
                }
            }
        }
        assert!(
            scanned >= 5,
            "only {scanned} INSERT sites scanned — a writer moved and this guard \
             is measuring less than it thinks"
        );

        let unexpected: Vec<&String> = offenders
            .iter()
            .filter(|o| !known_truncating.iter().any(|k| o.starts_with(k)))
            .collect();
        assert!(
            unexpected.is_empty(),
            "an INSERT into noetl.event persists fewer columns than the EventRow \
             carries: {unexpected:?}. On an EHDB bus the live writer is whichever \
             one the CONFIGURATION reaches, so a truncating writer anywhere is a \
             latent noetl/ai-meta#326."
        );
        // The exclusion list must stay honest: every excluded file must still be
        // truncating, or the entry is stale and hiding a site that is now clean.
        for k in known_truncating {
            assert!(
                offenders.iter().any(|o| o.starts_with(k)),
                "{k} is on the known-truncating list but no longer truncates — \
                 remove the exclusion rather than leaving it to excuse a future one"
            );
        }
    }

    #[test]
    fn every_mirrored_insert_persists_what_it_mirrors() {
        use crate::handlers::event_write::EventRow;

        // Every optional field populated, so the payload carries its full key set.
        // A field left None here would silently shrink the expectation.
        let row = EventRow::new(1, 2, 3, "call.done", "COMPLETED", chrono::Utc::now())
            .with_nodes("n1", "step-a")
            .with_node_type("task")
            .with_parent_event_id(4)
            .with_prev_event_id(Some(5))
            .with_parent_execution_id(Some(6))
            .with_context(serde_json::json!({"k": "v"}))
            .with_result(serde_json::json!({"r": 1}))
            .with_meta(serde_json::json!({"m": 1}))
            .with_error(Some("boom".to_string()))
            .with_worker_id(Some("w-1".to_string()));
        let payload = mirror_payload(&row);
        let obj = payload.as_object().expect("payload is an object");

        // Keys the mirror sends that are NOT `noetl.event` columns:
        //   `step`          — the worker's spelling of node_name
        //   `mirror_source` — provenance the tier records about the copy
        //   the version key — the payload's own schema version
        let not_columns = ["step", "mirror_source", MIRROR_PAYLOAD_VERSION_KEY];
        let mirrored_columns: Vec<&str> = obj
            .keys()
            .map(|k| k.as_str())
            .filter(|k| !not_columns.contains(k))
            .collect();
        assert!(
            mirrored_columns.len() >= 15,
            "only {} mirrored columns found — the payload shrank or the extraction \
             broke, and a guard measuring nothing passes",
            mirrored_columns.len()
        );
        assert!(
            mirrored_columns.contains(&"parent_execution_id"),
            "the column noetl/ai-meta#326 is about must be in the expectation"
        );

        // Assembled so `include_str!` cannot match this test against itself.
        // The TABLE is `noetl.event`, so the match must end at a table-name
        // boundary.  A bare prefix also matches `noetl.event_dead_letter` — a
        // different table whose shape is deliberately different, because it exists
        // to accept a row the constrained one rejected — and these guards then
        // report it as a truncating `noetl.event` writer.  This is precision, not
        // leniency: every real `noetl.event` INSERT still matches.
        let needle = format!("INSERT INTO noetl.event{}", "");
        let same_table = |src: &str, i: usize| -> bool {
            !matches!(
                src[i + needle.len()..].chars().next(),
                Some(c) if c == '_' || c.is_alphanumeric()
            )
        };
        for (file, src) in [
            ("handlers/events.rs", include_str!("events.rs")),
            ("handlers/event_write.rs", include_str!("event_write.rs")),
        ] {
            if !src.contains("ehdb_eventlog_mirror::mirror_rows") {
                continue;
            }
            let mut sites = 0;
            for (i, _) in src.match_indices(&needle) {
                if !same_table(src, i) {
                    continue; // a different table that merely shares the prefix
                }
                let rest = &src[i..];
                let open = rest.find('(').expect("column list opens");
                let close = rest.find(')').expect("column list closes");
                assert!(close > open, "{file}: malformed column list");
                // Strip SQL line comments before collapsing whitespace: a `--`
                // comment inside the column list would otherwise glue itself to the
                // next identifier and the guard would report that column missing.
                // Observed while writing the fix this guard exists to verify.
                // Two things must be stripped before collapsing whitespace, both
                // observed while writing the fix this guard verifies:
                //   `--` SQL comments — otherwise a comment glues to the next
                //        identifier and that column reads as missing;
                //   `\`  Rust string line-continuations — same failure, e.g.
                //        `event_type, \` + newline + `node_id` collapses to
                //        `event_type,\node_id`.
                let raw = &rest[open + 1..close];
                let cols: String = raw
                    .lines()
                    .map(|l| l.split("--").next().unwrap_or(""))
                    .collect::<Vec<_>>()
                    .join(" ")
                    .replace('\\', " ")
                    .split_whitespace()
                    .collect();
                sites += 1;
                let missing: Vec<&str> = mirrored_columns
                    .iter()
                    .copied()
                    .filter(|c| !cols.split(',').any(|listed| listed == *c))
                    .collect();
                assert!(
                    missing.is_empty(),
                    "{file}: an INSERT that MIRRORS drops {missing:?} from the \
                     authoritative row. The tier would hold those values and \
                     `noetl.event` would not — noetl/ai-meta#326. Listed: {cols}"
                );
            }
            assert!(
                sites > 0,
                "{file}: no INSERT sites found — guard is not measuring"
            );
        }
    }

    #[test]
    fn every_in_tx_event_insert_is_mirrored() {
        let events_rs = include_str!("events.rs");
        let inserts = events_rs.matches("INSERT INTO noetl.event").count();
        let mirrors = events_rs
            .matches("ehdb_eventlog_mirror::mirror_rows")
            .count();
        assert_eq!(
            inserts, mirrors,
            "handlers/events.rs has {inserts} direct `noetl.event` INSERT site(s) but \
             {mirrors} mirror call(s). Every in-tx INSERT bypasses \
             `event_write::emit_events` and therefore bypasses the mirror on it; \
             each one owes the event-log tier a post-commit `mirror_rows` or the \
             tier serves an incomplete log (noetl/ai-meta#263)."
        );
        assert!(
            inserts >= 2,
            "expected the claim + batch in-tx INSERT sites to still exist; if they \
             were routed through `emit_events` instead, delete this test and say so"
        );
    }

    /// The chokepoint still mirrors, and mirrors before the publish/insert fork.
    ///
    /// The #263 fix adds mirror call sites; it must not have moved or removed the
    /// one that covers everything else.
    ///
    /// # This guard was broken, and nothing said so
    ///
    /// It matched the literal `if should_publish(state, rows[0].catalog_id)`.
    /// noetl/ai-meta#155's phase-attribution change (server#352) hoisted that
    /// call into `let __should_publish = should_publish(…).await;` so it could be
    /// timed — a correct edit that left the guard unable to find its landmark.
    /// The guard has been `panic!`-ing ever since, and **no `cargo test` runs in
    /// CI on any Rust repo** ([ai-meta#232](https://github.com/noetl/ai-meta/issues/232)),
    /// so a red guard and a green one are the same observable.
    ///
    /// Rewritten to anchor on `should_publish(` — the call, which cannot be
    /// hoisted away without ceasing to exist — rather than on one spelling of
    /// the statement around it.
    #[test]
    fn the_chokepoint_mirrors_before_it_forks() {
        let ew = include_str!("event_write.rs");
        let mirror_at = ew
            .find("ehdb_eventlog_mirror::mirror_rows")
            .expect("event_write::emit_events must still mirror");
        let fork_at = ew
            .find("should_publish(state, rows[0].catalog_id)")
            .expect("the publish/insert fork must still be here");
        assert!(
            mirror_at < fork_at,
            "the mirror must sit BEFORE the publish/insert fork so one call site \
             covers both branches"
        );
    }

    /// The async path and the inline path must deliver through the SAME code.
    ///
    /// `deliver` carries the whole failure posture — the 501/405 discrimination,
    /// the four outcome labels, the timeout. A drain task with its own copy would
    /// be a second posture that drifts, and the drift would only ever be visible
    /// on the async configuration, i.e. the one with less operational history.
    #[test]
    fn there_is_exactly_one_deliverer() {
        let me = include_str!("ehdb_eventlog_mirror.rs");
        let queue = include_str!("ehdb_eventlog_mirror_queue.rs");
        // Whitespace-insensitive on purpose. The first spelling of this guard
        // pinned the exact indentation (`relay_client()\n` + eight spaces +
        // `.post(`), so moving the POST inside the noetl/ai-meta#320 retry loop
        // made it report ZERO call sites — a guard against a second deliverer
        // that would have passed if the only deliverer were deleted. It must
        // count the code, not one layout of it.
        let squashed: String = me.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            squashed.len() > 20_000,
            "the guard extracted an implausibly small source — it is not measuring this file"
        );
        // Assembled rather than written out, because `include_str!` includes THIS
        // line: the literal spelling of the needle would match itself and the
        // guard would report 2 call sites in a file that has 1.
        let needle = format!("relay_client(){} .post(", "");
        assert_eq!(
            squashed.matches(&needle).count(),
            1,
            "the relay POST must exist exactly once, in `deliver` — 0 means this guard stopped \
             measuring, >1 means a second failure posture was added"
        );
        assert!(
            !queue.contains(".post("),
            "the queue module must not POST — it calls `deliver`, or the two paths \
             will report differently for the same failure"
        );
        assert!(
            queue.contains("ehdb_eventlog_mirror::deliver"),
            "the drain task must call the shared deliverer"
        );
    }

    /// Enqueueing must not be able to become a drop.
    ///
    /// Counted rather than named: the hazard is a *new* early return added later
    /// that skips both the queue and the inline path, and a test that lists the
    /// returns it already knows about cannot catch that. Every early exit from
    /// `mirror_rows` that is not a delivery has to be one of the two accounted
    /// ones — "nothing to mirror" and "not the mirror source" — or this fails.
    #[test]
    fn mirror_rows_has_no_unaccounted_early_return() {
        let me = include_str!("ehdb_eventlog_mirror.rs");
        let body_start = me
            .find("pub async fn mirror_rows")
            .expect("mirror_rows must exist");
        let body_end = me[body_start..]
            .find("pub(crate) async fn deliver")
            .expect("deliver must follow mirror_rows")
            + body_start;
        let body = &me[body_start..body_end];
        // `return;` in the guard clause, in the unconfigured branch. Two.
        assert_eq!(
            body.matches("return;").count(),
            2,
            "mirror_rows grew an early return. Every path out of it either delivers \
             the events or is one of the two accounted no-ops (empty batch / not the \
             mirror source); a third would silently drop authoritative events on a \
             `primary`-serving tier (noetl/ai-meta#155)."
        );
    }

    /// Every `noetl.event` INSERT in the crate either mirrors, or is registered
    /// here as deliberately unmirrored with a written reason.
    ///
    /// # Why the previous guard could not see the defect it was written for
    ///
    /// `every_in_tx_event_insert_is_mirrored` counts inserts in `events.rs` and
    /// only `events.rs`. That was the file #263 was about, so the guard passed
    /// while **three other files** wrote the same table without mirroring —
    /// including `services::internal::project_events`, which had written
    /// **5,088** events into `noetl.event` on production by 2026-08-31, none of
    /// them reaching the event-log tier. That is the missing-event class in
    /// noetl/ai-meta#307: an affected execution has n=30 in Postgres and n=29 in
    /// the tier, leaving a loop step at `command_started` with 2 of 3
    /// iterations.
    ///
    /// A guard scoped to one file cannot establish a property of a codebase.
    /// This one walks `src/**/*.rs` at test time — so a NEW file with a new
    /// insert is caught too, which `include_str!` of a known list can never do.
    ///
    /// # The two dispositions
    ///
    /// A site either mirrors, or it is `UNMIRRORED_BY_DESIGN` with a reason a
    /// human wrote. There is no third option and no default: an unregistered
    /// site fails the test rather than being assumed benign, because "nobody
    /// listed it" is exactly how the 5,088 happened.
    #[test]
    fn every_event_insert_in_the_crate_mirrors_or_is_registered() {
        use std::collections::BTreeMap;

        /// Sites that write `noetl.event` and DO mirror.
        const MIRRORS: &[&str] = &["handlers/events.rs", "handlers/event_write.rs"];

        /// Sites that write `noetl.event` and deliberately do not mirror.
        /// The reason is the point: an entry without one is not a decision.
        const UNMIRRORED_BY_DESIGN: &[(&str, &str)] = &[
            // ⚠ NONE. All three of the following are UNDER INVESTIGATION as the
            // #307 missing-event cause and are registered as *known-unmirrored*,
            // not as *by design*. Moving one into a by-design entry requires
            // saying why the tier is allowed to lack those events.
        ];

        /// Sites that do not mirror and are NOT yet justified. This list may
        /// only ever SHRINK. Adding to it is the failure mode this test exists
        /// to make loud.
        /// Sites whose INSERT is mirrored by their CALLER, in another file.
        /// The caller is named and checked — a cross-file claim that nothing
        /// verifies is how a registry rots into decoration.
        const MIRRORED_BY_CALLER: &[(&str, &str)] = &[(
            // POST /api/internal/events/project — the projector sink. Its
            // handler mirrors exactly the rows the INSERT's RETURNING reports
            // as accepted (noetl/ai-meta#307).
            "services/internal.rs",
            "handlers/internal.rs",
        )];

        const KNOWN_UNMIRRORED_PENDING_FIX: &[(&str, &str)] = &[
            (
                "db/queries/event.rs",
                "generic insert helper; callers vary, so the mirror belongs at a \
                 caller or here — undecided (noetl/ai-meta#307)",
            ),
            (
                "handlers/internal.rs",
                "POST /api/internal/events/materialize — a sink writer. \
                 noetl_events_materialized_total was 0 on prod 2026-08-31, so it \
                 contributes no divergence today, but it is the same shape as \
                 project_events (noetl/ai-meta#307)",
            ),
        ];

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut found: BTreeMap<String, (usize, usize)> = BTreeMap::new();

        fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            let Ok(rd) = std::fs::read_dir(dir) else {
                return;
            };
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, out);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    out.push(p);
                }
            }
        }
        let mut files = Vec::new();
        walk(&root, &mut files);
        assert!(
            files.len() > 50,
            "the walk found only {} .rs files — it is not reaching the tree, and \
             a guard that scans nothing passes for the wrong reason",
            files.len()
        );

        for f in &files {
            let Ok(src) = std::fs::read_to_string(f) else {
                continue;
            };
            // Strip the test module and line comments: this file discusses the
            // needle in its own prose, and a guard that counts its own comments
            // measures itself rather than the code.
            let code = src.split("#[cfg(test)]").next().unwrap_or("");
            let code: String = code
                .lines()
                .filter(|l| !l.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n");

            let inserts = code.matches("INSERT INTO noetl.event").count();
            if inserts == 0 {
                continue;
            }
            let mirrors = code.matches("mirror_rows").count();
            let rel = f
                .strip_prefix(&root)
                .unwrap_or(f)
                .to_string_lossy()
                .replace('\\', "/");
            found.insert(rel, (inserts, mirrors));
        }

        let mut problems = Vec::new();
        for (file, (inserts, mirrors)) in &found {
            let mirrors_registered = MIRRORS.contains(&file.as_str());
            let by_design = UNMIRRORED_BY_DESIGN.iter().any(|(f, _)| f == file);
            let pending = KNOWN_UNMIRRORED_PENDING_FIX.iter().any(|(f, _)| f == file);
            let by_caller = MIRRORED_BY_CALLER.iter().any(|(f, _)| f == file);

            if !mirrors_registered && !by_design && !pending && !by_caller {
                problems.push(format!(
                    "{file}: {inserts} INSERT INTO noetl.event site(s), {mirrors} mirror \
                     call(s), and NOT REGISTERED. Either call `mirror_rows` after the \
                     commit, or add it to UNMIRRORED_BY_DESIGN with the reason the \
                     event-log tier may lack these events."
                ));
            }
            if mirrors_registered && *mirrors < *inserts {
                problems.push(format!(
                    "{file}: registered as mirroring but has {inserts} insert site(s) \
                     and only {mirrors} mirror call(s)"
                ));
            }
        }
        for (file, caller) in MIRRORED_BY_CALLER {
            let caller_path = root.join(caller);
            let caller_src = std::fs::read_to_string(&caller_path).unwrap_or_default();
            let caller_code = caller_src
                .split("#[cfg(test)]")
                .next()
                .unwrap_or("")
                .lines()
                .filter(|l| !l.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n");
            if !caller_code.contains("mirror_rows") {
                problems.push(format!(
                    "{file} is registered as mirrored-by-caller {caller}, but {caller} \
                     contains no `mirror_rows` call — the claim is not true"
                ));
            }
        }
        for (file, reason) in UNMIRRORED_BY_DESIGN {
            assert!(
                !reason.trim().is_empty(),
                "{file} is registered unmirrored-by-design with an empty reason; \
                 an entry without a reason is not a decision"
            );
        }
        for (file, _) in KNOWN_UNMIRRORED_PENDING_FIX {
            if !found.contains_key(*file) {
                problems.push(format!(
                    "{file} is listed as a known-unmirrored insert site but no longer \
                     contains one — if it was fixed, REMOVE it from the list so the \
                     list keeps meaning something"
                ));
            }
        }

        assert!(
            problems.is_empty(),
            "{} `noetl.event` insert-site problem(s):\n  {}\n\nsites found: {:?}",
            problems.len(),
            problems.join("\n  "),
            found
        );

        assert_eq!(
            found.len(),
            5,
            "expected exactly the 5 known `noetl.event` insert-site files; found {:?}. \
             A new file writing this table must be registered above.",
            found.keys().collect::<Vec<_>>()
        );
    }

    /// ⚠ The truncation these guards rely on must hide no PRODUCTION code.
    ///
    /// Several guards here extract `src.split("#[cfg(test)]").next()` before
    /// counting. That is deliberate and **load-bearing**: this file contains 7
    /// `INSERT INTO noetl.event` strings inside its own tests, and counting them
    /// would make `every_event_insert_in_the_crate_mirrors_or_is_registered`
    /// flag this file as an unregistered writer. So the truncation must stay.
    ///
    /// But it also means **everything below that point is invisible**. In
    /// `handlers/events.rs` the invisible region is roughly two thirds of the
    /// file — and both noetl/ai-meta#263 and #332 were new direct-write sites in
    /// exactly that file. A third one landing below its test module would be
    /// unseen, `mirrors == shadows` would still hold over the visible pair, and
    /// `the_embedded_shadow_covers_every_site_the_mirror_covers` would **pass**.
    /// Same shape for the crate walk: a hidden INSERT leaves `found.len()` at 5
    /// and the per-file `mirrors < inserts` comparison blind.
    ///
    /// Two of these guards fail SAFE under truncation and are fine:
    /// `gating_the_sink_mirror_did_not_break_the_insert_registry` and the
    /// `MIRRORED_BY_CALLER` leg both assert `contains(...)`, so a hidden needle
    /// causes a false ALARM, not a missed defect. The two that COMPARE COUNTS
    /// within the slice are the ones this protects.
    ///
    /// Rather than rewrite the extraction (brace-matching a test module is its
    /// own source of bugs), this asserts the extraction's PRECONDITION: no
    /// production needle sits below the cut. If one ever does, this fails with
    /// instructions instead of a guard quietly going blind.
    ///
    /// Verified at the time of writing: all five production files have zero
    /// needles below their cut; this file has all 7 below it, which is correct.
    #[test]
    fn the_guards_truncation_point_hides_no_production_code() {
        // (file, needles whose presence below the cut would blind a guard)
        let scanned: &[(&str, &[&str])] = &[
            (
                "handlers/events.rs",
                &[
                    "INSERT INTO noetl.event",
                    "ehdb_eventlog_mirror::mirror_rows(",
                    "ehdb_embedded::shadow_append(",
                ],
            ),
            ("handlers/event_write.rs", &["INSERT INTO noetl.event"]),
            ("handlers/internal.rs", &["INSERT INTO noetl.event"]),
            ("db/queries/event.rs", &["INSERT INTO noetl.event"]),
            ("services/internal.rs", &["INSERT INTO noetl.event"]),
            // NOT this file: its 7 occurrences are test prose and belong below
            // the cut. That is exactly what the truncation is for.
        ];

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut problems = Vec::new();
        let mut checked = 0usize;

        for (rel, needles) in scanned {
            let src = std::fs::read_to_string(root.join(rel))
                .unwrap_or_else(|e| panic!("{rel} must be readable: {e}"));
            let Some(cut) = src.find("#[cfg(test)]") else {
                // No test module: nothing is truncated away, nothing to check.
                continue;
            };
            checked += 1;
            for needle in *needles {
                let Some(last) = src.rfind(needle) else {
                    continue;
                };
                if last > cut {
                    let line = src[..last].lines().count();
                    let cut_line = src[..cut].lines().count();
                    problems.push(format!(
                        "{rel}: `{needle}` occurs at line ~{line}, BELOW the first \
                         `#[cfg(test)]` at line ~{cut_line}. The guards in \
                         ehdb_eventlog_mirror truncate there, so that occurrence is \
                         invisible to them and a count comparison over the visible \
                         sites can still pass. Move the site above the test module, \
                         or change those guards to exclude test modules properly."
                    ));
                }
            }
        }

        // Anti-vacuity: if nothing was checked, the premise moved.
        assert_eq!(
            checked,
            scanned.len(),
            "expected to check all {} scanned files; only {checked} had a \
             `#[cfg(test)]` to truncate at. If a file lost its test module the \
             list above is stale — fix it rather than letting this pass.",
            scanned.len()
        );
        assert!(
            problems.is_empty(),
            "{} truncation-blindness problem(s):\n  {}",
            problems.len(),
            problems.join("\n  ")
        );
    }

    /// The projector-sink mirror must be OFF unless explicitly enabled.
    ///
    /// It shipped ON in server v3.99.0 and drove `extra_event` from 0 to 6 on
    /// production within ten minutes. Default-off is the safe state until the
    /// duplicate mechanism is reproduced.
    #[test]
    fn sink_mirror_is_off_by_default_and_needs_an_explicit_opt_in() {
        // Cannot mutate process env safely here (tests share it and cargo does
        // NOT serialise them), so exercise the parse rule directly.
        fn parses_as_enabled(v: &str) -> bool {
            let v = v.trim().to_ascii_lowercase();
            v == "1" || v == "true" || v == "on" || v == "enabled"
        }

        for off in [
            "", " ", "0", "false", "no", "off", "disabled", "yes", "maybe",
        ] {
            assert!(
                !parses_as_enabled(off),
                "{off:?} must NOT enable the sink mirror — anything but an \
                 explicit opt-in leaves the tier in the state that measured \
                 extra_event = 0"
            );
        }
        for on in ["1", "true", "TRUE", " on ", "enabled"] {
            assert!(parses_as_enabled(on), "{on:?} must enable it");
        }

        // The unset case is the one that matters, and it is what the deployed
        // manifests express: no NOETL_EHDB_SINK_MIRROR anywhere.
        assert!(
            !sink_mirror_enabled() || std::env::var(SINK_MIRROR_ENV).is_ok(),
            "sink_mirror_enabled() returned true with {SINK_MIRROR_ENV} unset"
        );
    }

    /// The guard from #263 must still account for every insert site.
    ///
    /// Gating the mirror changes which files contain a `mirror_rows` call, and a
    /// registry that silently stopped matching would hide the next bypass.
    #[test]
    fn gating_the_sink_mirror_did_not_break_the_insert_registry() {
        let internal = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/handlers/internal.rs"),
        )
        .expect("handlers/internal.rs readable");
        let code = internal.split("#[cfg(test)]").next().unwrap_or("");
        assert!(
            code.contains("mirror_rows"),
            "handlers/internal.rs must still CONTAIN the mirror call — the #263 \
             registry lists it as the caller that mirrors services/internal.rs, \
             and that claim is checked by file content"
        );
        assert!(
            code.contains("sink_mirror_enabled()"),
            "the call must be gated, not unconditional"
        );
    }

    // ---------------------------------------------------------------------
    // noetl/ai-meta#343 — make the transport error SAY WHAT IT IS.
    // ---------------------------------------------------------------------

    fn send_error_count(kind: &str) -> u64 {
        crate::metrics::ehdb_eventlog_mirror_send_error_total()
            .with_label_values(&[kind])
            .get()
    }

    /// A relay that accepts the connection and then never replies.
    ///
    /// This is the shape the #343 hypothesis is about — the writer is *up* and
    /// the socket *connects*, it is the reply that does not arrive inside
    /// `APPEND_TIMEOUT`. A test that used a refused port would exercise the
    /// wrong branch and pass for the wrong reason.
    async fn black_hole_relay() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                // Hold the socket open, answer nothing.
                held.push(sock);
            }
        });
        format!("http://{addr}")
    }

    /// ⭐ **The discriminator.** A relay that accepts and never answers must be
    /// counted as `timeout`, not as the coarse `unavailable`.
    ///
    /// This is the measurement the #343 investigation lacked: with only
    /// `attempt_total{outcome="unavailable"}`, a 5 s `APPEND_TIMEOUT` against a
    /// ~1.17 MB payload and a relay dropping connections are the same number.
    /// They need opposite fixes, so the metric has to tell them apart BEFORE
    /// anybody changes a timeout value.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_relay_that_never_answers_is_counted_as_a_timeout() {
        std::env::set_var(MAX_RETRIES_ENV, "0");
        std::env::set_var(RETRY_BACKOFF_MS_ENV, "1");
        let base = black_hole_relay().await;

        let before_timeout = send_error_count("timeout");
        let before_connect = send_error_count("connect");
        deliver(&batch(&base, &[1, 2])).await;

        assert_eq!(
            send_error_count("timeout") - before_timeout,
            1,
            "a relay that accepts and never replies must be recorded as \
             `timeout` — this is the whole point of the label"
        );
        // Negative control: it must not ALSO land in a second bucket, or the
        // metric cannot be used to attribute a cause.
        assert_eq!(
            send_error_count("connect") - before_connect,
            0,
            "a timeout was also counted as a connect failure — the classifier \
             is not exclusive and the attribution is worthless"
        );
        std::env::remove_var(MAX_RETRIES_ENV);
        std::env::remove_var(RETRY_BACKOFF_MS_ENV);
    }

    /// The other side of the discriminator: nothing listening at all.
    ///
    /// Without this, `a_relay_that_never_answers_is_counted_as_a_timeout` would
    /// pass just as well if the classifier returned `"timeout"` for everything.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_refused_connection_is_counted_as_connect_not_timeout() {
        std::env::set_var(MAX_RETRIES_ENV, "0");
        std::env::set_var(RETRY_BACKOFF_MS_ENV, "1");
        // Bind then drop, so the port is known-closed rather than guessed.
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        drop(l);
        let base = format!("http://{addr}");

        let before_connect = send_error_count("connect");
        let before_timeout = send_error_count("timeout");
        deliver(&batch(&base, &[3])).await;

        assert_eq!(
            send_error_count("connect") - before_connect,
            1,
            "a refused connection must be recorded as `connect`"
        );
        assert_eq!(
            send_error_count("timeout") - before_timeout,
            0,
            "a refused connection was counted as a timeout — raising \
             APPEND_TIMEOUT would then be the obvious and entirely wrong fix"
        );
        std::env::remove_var(MAX_RETRIES_ENV);
        std::env::remove_var(RETRY_BACKOFF_MS_ENV);
    }

    /// `is_request()` is true for most reqwest errors, timeouts included, so
    /// asking it before the specific predicates collapses every cause into
    /// `request` — a metric with seven labels that only ever reports one.
    #[test]
    fn the_classifier_asks_the_specific_predicates_first() {
        let src = include_str!("ehdb_eventlog_mirror.rs");
        let code = src.split("\n#[cfg(test)]").next().unwrap_or(src);
        let start = code
            .find("pub(crate) fn send_error_kind")
            .expect("send_error_kind not found — extraction broke");
        let body = &code[start..];
        let end = body.find("\n}\n").map(|i| i + 3).unwrap_or(body.len());
        let body = &body[..end];
        let t = body.find("is_timeout()").expect("no is_timeout check");
        let c = body.find("is_connect()").expect("no is_connect check");
        let r = body.find("is_request()").expect("no is_request check");
        assert!(
            t < r && c < r,
            "is_request() is checked before is_timeout()/is_connect(); it \
             matches both, so every cause would report as `request`"
        );
    }

    /// The drop path must record the cause, not merely compute it.
    #[test]
    fn the_send_failure_path_records_the_kind() {
        let src = include_str!("ehdb_eventlog_mirror.rs");
        let code = src.split("\n#[cfg(test)]").next().unwrap_or(src);
        // noetl/ehdb#444 split `deliver` into thin entry points over
        // `deliver_inner`, which is where the send path now lives.
        let start = code
            .find("async fn deliver_inner")
            .expect("deliver_inner not found — extraction broke");
        let body = &code[start..];
        let end = body.find("\n}\n").map(|i| i + 3).unwrap_or(body.len());
        let body = &body[..end];
        assert!(
            body.len() > 2000,
            "deliver extracted as {} bytes",
            body.len()
        );
        let code_only: String = body
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            code_only.contains("record_ehdb_eventlog_mirror_send_error("),
            "deliver classifies the error but never records it — a \
             discriminator nobody can read is not a discriminator"
        );
        assert!(
            code_only.contains("error_chain(&e)"),
            "the log detail must carry the source chain; reqwest's own Display \
             for a timeout names only the URL, which is what left #343 unable \
             to tell a timeout from a reset"
        );
    }

    /// Absence and zero must not read alike.
    ///
    /// `Registry::gather` prunes empty families, so an un-pinned labelled
    /// metric does not appear on /metrics until it first fires — and
    /// "`timeout` is missing" then looks exactly like "`timeout` is 0". The
    /// whole point of this counter is to be readable on a HEALTHY prod, where
    /// most kinds legitimately never fire.
    #[test]
    fn every_send_error_kind_is_pinned_at_zero() {
        crate::metrics::init_ehdb_eventlog_mirror_series();
        // Read the RENDERED surface, not the registry object — /metrics is what
        // an operator and an alert actually see, and it is the rendering step
        // that prunes empty families.
        let text = crate::metrics::gather_text().expect("metrics render");
        assert!(
            text.contains("noetl_ehdb_eventlog_mirror_send_error_total"),
            "the send-error family is absent from the rendered /metrics — it is \
             pruned until pinned, which is the defect this test exists for"
        );
        for kind in crate::metrics::EHDB_EVENTLOG_MIRROR_SEND_ERROR_KINDS {
            let needle = format!("noetl_ehdb_eventlog_mirror_send_error_total{{kind=\"{kind}\"}}");
            assert!(
                text.contains(&needle),
                "kind `{kind}` is not pinned; it will be absent from /metrics \
                 until it first fires, and absence reads as zero"
            );
        }
        // Negative control: a kind that does NOT exist must be absent, or the
        // assertions above would pass against any text at all.
        assert!(
            !text.contains("noetl_ehdb_eventlog_mirror_send_error_total{kind=\"nonsense\"}"),
            "a kind nobody defined is present — this check cannot distinguish \
             pinned from unpinned"
        );
    }

    // ---------------------------------------------------------------------
    // noetl/server#651 — a 2xx is not proof of an append.
    // ---------------------------------------------------------------------

    /// The worker relay's reply for a singleton the tier service shed, verbatim
    /// in shape: HTTP 200, `outcome:"ok"`, `appended:1` — and the refusal only
    /// in `serve_state`.
    const REFUSED_200: &str = r#"{"action":"ehdb.tier.append","outcome":"ok","tier_query_source":"service","appended":1,"serve_state":"append_refused"}"#;
    /// The same reply for an append that landed.
    const HEALTHY_200: &str = r#"{"action":"ehdb.tier.append","outcome":"ok","tier_query_source":"service","appended":1,"serve_state":"served_primary"}"#;

    #[test]
    fn classify_ack_flags_only_explicit_negative_receipts() {
        use AckVerdict::{Degraded, Delivered, Refused};

        // The #651 reply; a bare refusal; and a refusal that wins even when the
        // count claims success.
        let refused_bare = r#"{"serve_state":"append_refused"}"#;
        let refused_3 = r#"{"outcome":"ok","appended":3,"serve_state":"append_refused"}"#;
        assert_eq!(classify_ack(REFUSED_200, 1), Refused);
        assert_eq!(classify_ack(refused_bare, 1), Refused);
        assert_eq!(classify_ack(refused_3, 3), Refused);

        // Healthy current receipts (every non-refusal serve label) and legacy
        // receipts with fields missing entirely: all must stay successful. A
        // non-string serve_state is not a refusal label.
        for body in [
            HEALTHY_200,
            r#"{"outcome":"ok","appended":1,"serve_state":"not_primary"}"#,
            r#"{"outcome":"ok","appended":1,"serve_state":"no_durable_service"}"#,
            r#"{"outcome":"ok","appended":1,"serve_state":"parity_diverged"}"#,
            r#"{"outcome":"ok","appended":1,"serve_state":"unknown"}"#,
            r#"{"outcome":"ok","appended":1}"#,
            r#"{"outcome":"ok"}"#,
            r#"{"appended":1}"#,
            r#"{"serve_state":"served_primary"}"#,
            r#"{"serve_state":7}"#,
            "{}",
            "",
            "not json",
            "[1,2]",
            "\"ok\"",
            "null",
        ] {
            assert_eq!(classify_ack(body, 1), Delivered, "{body:?}");
        }
        let full_2 = r#"{"outcome":"ok","appended":2,"serve_state":"served_primary"}"#;
        assert_eq!(classify_ack(full_2, 2), Delivered);

        // Short, over and invalid counts; outcome present and not "ok".
        let short = Degraded("short_count");
        let over = Degraded("over_count");
        let invalid = Degraded("invalid_count");
        let not_ok = Degraded("outcome_not_ok");
        for (body, requested, want) in [
            (r#"{"outcome":"ok","appended":0}"#, 1, short),
            (r#"{"outcome":"ok","appended":1}"#, 2, short),
            (r#"{"outcome":"ok","appended":3}"#, 2, over),
            (r#"{"outcome":"ok","appended":-1}"#, 1, invalid),
            (r#"{"outcome":"ok","appended":1.0}"#, 1, invalid),
            (r#"{"outcome":"ok","appended":"1"}"#, 1, invalid),
            (r#"{"outcome":"ok","appended":null}"#, 1, invalid),
            (r#"{"outcome":"degraded","appended":1}"#, 1, not_ok),
            (r#"{"outcome":"unavailable"}"#, 1, not_ok),
            (r#"{"outcome":null}"#, 1, not_ok),
            (r#"{"outcome":1}"#, 1, not_ok),
        ] {
            assert_eq!(classify_ack(body, requested), want, "{body:?}");
        }
    }

    /// One step of a scripted relay.
    #[derive(Clone, Copy)]
    enum Step {
        /// Answer with this status and body.
        Reply(u16, &'static str),
        /// Read the request, then close the socket without answering — an
        /// ambiguous transport failure (the request may have been applied).
        Hangup,
        /// Answer with this status and a `Content-Length` longer than the body
        /// actually written, then close: the status arrives, the body read
        /// fails.
        Truncated(u16),
    }

    /// A relay that answers request `n` with `script[n]`, repeating the last
    /// step once the script runs out.
    async fn scripted_relay(script: Vec<Step>) -> (String, Arc<AtomicUsize>) {
        assert!(!script.is_empty());
        let script = Arc::new(script);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let h = h.clone();
                let script = script.clone();
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = vec![0u8; 65536];
                    let _ = sock.read(&mut buf).await;
                    let n = h.fetch_add(1, Ordering::SeqCst);
                    match script[n.min(script.len() - 1)] {
                        Step::Hangup => drop(sock),
                        Step::Truncated(code) => {
                            let resp = format!(
                                "HTTP/1.1 {code} X\r\nContent-Length: 4096\r\nConnection: close\r\n\r\n{{\"outcome\""
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                            let _ = sock.flush().await;
                            drop(sock);
                        }
                        Step::Reply(code, body) => {
                            let resp = format!(
                                "HTTP/1.1 {code} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                            let _ = sock.flush().await;
                        }
                    }
                });
            }
        });
        (format!("http://{addr}"), hits)
    }

    /// A 200 with this body.
    fn ok(body: &'static str) -> Step {
        Step::Reply(200, body)
    }

    fn set_fast_retries(n: &str) {
        std::env::set_var(MAX_RETRIES_ENV, n);
        std::env::set_var(RETRY_BACKOFF_MS_ENV, "1");
    }
    fn clear_retry_env() {
        std::env::remove_var(MAX_RETRIES_ENV);
        std::env::remove_var(RETRY_BACKOFF_MS_ENV);
    }

    /// ⭐ **The #651 defect.** A 200 `append_refused` must not be `mirrored`:
    /// it is retried, the retry lands, and the batch is `recovered`.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_2xx_append_refused_is_retried_not_counted_as_mirrored() {
        set_fast_retries("7");
        let script = vec![ok(REFUSED_200), ok(HEALTHY_200)];
        let (base, hits) = scripted_relay(script).await;
        let exec = 651_001;
        let before_refused = attempt_count("append_refused");
        let before_mirrored = outcome_count("mirrored");
        let before_recovered = outcome_count("recovered");
        let before_dropped = outcome_count("dropped");
        let before_unverified = outcome_count("unverified");

        let r = deliver(&batch_for(&base, exec, &[651_101])).await;

        assert_eq!(r, DeliveryResult::Delivered { attempts: 2 });
        assert_eq!(hits.load(Ordering::SeqCst), 2, "refused once, then landed");
        assert_eq!(attempt_count("append_refused") - before_refused, 1);
        assert_eq!(outcome_count("recovered") - before_recovered, 1);
        assert_eq!(
            outcome_count("mirrored") - before_mirrored,
            0,
            "a refused append was counted as mirrored — the #651 defect"
        );
        assert_eq!(outcome_count("dropped") - before_dropped, 0);
        assert_eq!(outcome_count("unverified") - before_unverified, 0);
        clear_retry_env();
    }

    /// Refused on every attempt, with no ambiguous attempt in between: this is
    /// a real loss and must end as `dropped` + a repair hint.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_persistently_refused_batch_is_dropped_and_hinted() {
        set_fast_retries("2");
        let (base, hits) = scripted_relay(vec![ok(REFUSED_200)]).await;
        let exec = 651_002;
        let before_refused = attempt_count("append_refused");
        let before_dropped = outcome_count("dropped");
        let before_unverified = outcome_count("unverified");
        let before_mirrored = outcome_count("mirrored");

        let r = deliver(&batch_for(&base, exec, &[651_201])).await;

        assert_eq!(r, DeliveryResult::Dropped);
        assert_eq!(hits.load(Ordering::SeqCst), 3, "max_retries=2 → 3 attempts");
        assert_eq!(attempt_count("append_refused") - before_refused, 2);
        assert_eq!(outcome_count("dropped") - before_dropped, 1);
        assert_eq!(outcome_count("unverified") - before_unverified, 0);
        assert_eq!(outcome_count("mirrored") - before_mirrored, 0);
        assert!(
            crate::handlers::ehdb_mirror_repair_sweep::is_hinted(exec),
            "a dropped batch must be hinted to the repair sweep"
        );
        clear_retry_env();
    }

    /// `max_retries=0` (the rollback) still refuses to call a refusal mirrored.
    #[tokio::test]
    #[serial_test::serial]
    async fn zero_retries_counts_a_2xx_refusal_as_dropped() {
        set_fast_retries("0");
        let (base, hits) = scripted_relay(vec![ok(REFUSED_200)]).await;
        let before_dropped = outcome_count("dropped");
        let before_mirrored = outcome_count("mirrored");
        let r = deliver(&batch_for(&base, 651_003, &[651_301])).await;
        assert_eq!(r, DeliveryResult::Dropped);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(outcome_count("dropped") - before_dropped, 1);
        assert_eq!(outcome_count("mirrored") - before_mirrored, 0);
        clear_retry_env();
    }

    /// ⭐ A 502 may have been applied; the follow-up `append_refused` may be
    /// the worker's dedupe reply for a record that is already there. Stop as
    /// `unverified`, hint the sweep, and do NOT record a drop.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_refusal_after_a_5xx_is_unverified_not_dropped() {
        set_fast_retries("7");
        let script = vec![Step::Reply(502, "{}"), ok(REFUSED_200)];
        let (base, hits) = scripted_relay(script).await;
        let exec = 651_004;
        let before_degraded = attempt_count("degraded");
        let before_refused = attempt_count("append_refused");
        let before_unverified = outcome_count("unverified");
        let before_dropped = outcome_count("dropped");
        let before_mirrored = outcome_count("mirrored");

        let r = deliver(&batch_for(&base, exec, &[651_401])).await;

        assert_eq!(r, DeliveryResult::Unverified);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            2,
            "stops at the refusal — no ~63 s retry run on the event-write path"
        );
        assert_eq!(attempt_count("degraded") - before_degraded, 1, "the 502");
        assert_eq!(
            attempt_count("append_refused") - before_refused,
            0,
            "the terminal attempt is counted on the terminal label only"
        );
        assert_eq!(outcome_count("unverified") - before_unverified, 1);
        assert_eq!(outcome_count("dropped") - before_dropped, 0, "not a drop");
        assert_eq!(outcome_count("mirrored") - before_mirrored, 0);
        assert!(
            crate::handlers::ehdb_mirror_repair_sweep::is_hinted(exec),
            "an unverified batch must be handed to the repair sweep"
        );
        clear_retry_env();
    }

    /// Same rule after a transport failure (connection closed mid-exchange).
    #[tokio::test]
    #[serial_test::serial]
    async fn a_refusal_after_a_transport_failure_is_unverified() {
        set_fast_retries("7");
        let script = vec![Step::Hangup, ok(REFUSED_200)];
        let (base, hits) = scripted_relay(script).await;
        let exec = 651_005;
        let before_unavailable = attempt_count("unavailable");
        let before_unverified = outcome_count("unverified");
        let before_dropped = outcome_count("dropped");

        let r = deliver(&batch_for(&base, exec, &[651_501])).await;

        assert_eq!(r, DeliveryResult::Unverified);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert_eq!(attempt_count("unavailable") - before_unavailable, 1);
        assert_eq!(outcome_count("unverified") - before_unverified, 1);
        assert_eq!(outcome_count("dropped") - before_dropped, 0);
        assert!(crate::handlers::ehdb_mirror_repair_sweep::is_hinted(exec));
        clear_retry_env();
    }

    /// Explicit refusals do not make a delivery ambiguous: refused, refused,
    /// then healthy is a plain recovery.
    #[tokio::test]
    #[serial_test::serial]
    async fn consecutive_2xx_refusals_stay_retryable() {
        set_fast_retries("7");
        let script = vec![ok(REFUSED_200), ok(REFUSED_200), ok(HEALTHY_200)];
        let (base, hits) = scripted_relay(script).await;
        let before_unverified = outcome_count("unverified");
        let r = deliver(&batch_for(&base, 651_006, &[651_601])).await;
        assert_eq!(r, DeliveryResult::Delivered { attempts: 3 });
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        assert_eq!(outcome_count("unverified") - before_unverified, 0);
        clear_retry_env();
    }

    /// The async lane: a first-attempt refusal hands back `NeedsRetry`; the
    /// resumed delivery treats its unseen first failure as ambiguous, so a
    /// second refusal there ends `unverified`, not in a retry run.
    #[tokio::test]
    #[serial_test::serial]
    async fn the_async_lane_hands_back_a_refusal_and_resumes_conservatively() {
        set_fast_retries("7");
        let (base, hits) = scripted_relay(vec![ok(REFUSED_200)]).await;
        let exec = 651_007;
        let before_refused = attempt_count("append_refused");
        let before_mirrored = outcome_count("mirrored");

        let r = deliver_first_attempt(&batch_for(&base, exec, &[651_701])).await;
        assert_eq!(r, DeliveryResult::NeedsRetry);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(attempt_count("append_refused") - before_refused, 1);
        assert_eq!(outcome_count("mirrored") - before_mirrored, 0);

        let before_unverified = outcome_count("unverified");
        let before_dropped = outcome_count("dropped");
        let r = deliver_from(&batch_for(&base, exec, &[651_701]), 1).await;
        assert_eq!(r, DeliveryResult::Unverified);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert_eq!(outcome_count("unverified") - before_unverified, 1);
        assert_eq!(outcome_count("dropped") - before_dropped, 0);
        assert!(crate::handlers::ehdb_mirror_repair_sweep::is_hinted(exec));

        // A healthy receipt on the resumed lane is still `recovered`.
        let (base, _) = scripted_relay(vec![ok(HEALTHY_200)]).await;
        let before = outcome_count("recovered");
        let r = deliver_from(&batch_for(&base, exec, &[651_702]), 1).await;
        assert_eq!(r, DeliveryResult::Delivered { attempts: 2 });
        assert_eq!(outcome_count("recovered") - before, 1);
        clear_retry_env();
    }

    /// A short `appended` count is retried (the whole batch — the receipt does
    /// not say which record failed; `event_id` dedupe makes that safe).
    #[tokio::test]
    #[serial_test::serial]
    async fn a_short_appended_count_is_retried() {
        set_fast_retries("7");
        let script = vec![
            ok(r#"{"outcome":"ok","appended":1}"#),
            ok(r#"{"outcome":"ok","appended":2}"#),
        ];
        let (base, hits) = scripted_relay(script).await;
        let before_degraded = attempt_count("degraded");
        let before_recovered = outcome_count("recovered");
        let before_mirrored = outcome_count("mirrored");
        let r = deliver(&batch_for(&base, 651_008, &[651_801, 651_802])).await;
        assert_eq!(r, DeliveryResult::Delivered { attempts: 2 });
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert_eq!(
            attempt_count("degraded") - before_degraded,
            2,
            "one degraded attempt x 2 events"
        );
        assert_eq!(outcome_count("recovered") - before_recovered, 2);
        assert_eq!(outcome_count("mirrored") - before_mirrored, 0);
        clear_retry_env();
    }

    /// Legacy and non-refusal receipts are still delivered on the first try.
    #[tokio::test]
    #[serial_test::serial]
    async fn legacy_2xx_receipts_are_still_delivered_first_time() {
        set_fast_retries("7");
        for body in [
            "",
            "{}",
            "not json",
            r#"{"outcome":"ok","appended":1}"#,
            r#"{"outcome":"ok","appended":1,"serve_state":"not_primary"}"#,
            r#"{"outcome":"ok","appended":1,"serve_state":"parity_diverged"}"#,
            HEALTHY_200,
        ] {
            let (base, hits) = scripted_relay(vec![ok(body)]).await;
            let before = outcome_count("mirrored");
            let r = deliver(&batch_for(&base, 651_009, &[651_901])).await;
            assert_eq!(r, DeliveryResult::Delivered { attempts: 1 }, "{body:?}");
            assert_eq!(hits.load(Ordering::SeqCst), 1, "{body:?}");
            assert_eq!(outcome_count("mirrored") - before, 1, "{body:?}");
        }
        clear_retry_env();
    }

    /// The new labels render at 0 before they ever fire.
    #[test]
    fn the_651_labels_are_pinned() {
        use crate::metrics::{
            EHDB_EVENTLOG_MIRROR_ATTEMPT_OUTCOMES, EHDB_EVENTLOG_MIRROR_OUTCOMES,
        };
        assert!(EHDB_EVENTLOG_MIRROR_OUTCOMES.contains(&"unverified"));
        assert!(EHDB_EVENTLOG_MIRROR_ATTEMPT_OUTCOMES.contains(&"append_refused"));
        crate::metrics::init_ehdb_eventlog_mirror_series();
        let text = crate::metrics::gather_text().expect("metrics render");
        for needle in [
            "noetl_ehdb_eventlog_mirror_total{outcome=\"unverified\"}",
            "noetl_ehdb_eventlog_mirror_attempt_total{outcome=\"append_refused\"}",
        ] {
            assert!(text.contains(needle), "{needle} is not pinned");
        }
    }

    /// Source guard: the unverified path hints the sweep and never records a
    /// drop, and the 2xx branch reads the receipt rather than trusting the
    /// status.
    #[test]
    fn the_unverified_path_hints_and_does_not_drop() {
        let src = include_str!("ehdb_eventlog_mirror.rs");
        let code = src.split("\n#[cfg(test)]").next().unwrap_or(src);
        let start = code
            .find("async fn deliver_inner")
            .expect("deliver_inner not found — extraction broke");
        let body = &code[start..];
        let body = &body[..body.find("\n}\n").unwrap_or(body.len())];
        assert!(
            body.contains("classify_ack(&receipt, count)"),
            "deliver_inner no longer classifies the 2xx receipt"
        );
        let at = body
            .find(r#"record_ehdb_eventlog_mirror("unverified", count)"#)
            .expect("the unverified terminal site moved");
        let len = body[at..]
            .find("return DeliveryResult::Unverified")
            .expect("the unverified branch must return Unverified");
        let window = &body[at..at + len];
        let hinted = window
            .find("ehdb_mirror_repair_sweep::hint(execution_id)")
            .expect("the unverified branch must still hint the repair sweep");
        // noetl/server#651 round 2 — the hint is gated on the caller's policy
        // (a repair `sweep_once` invoked must not re-hint itself), and only
        // the hint is gated: the counter above it is unconditional.
        let gate = window
            .find("if hint_unverified {")
            .expect("the unverified hint must be gated on hint_unverified");
        assert!(gate < hinted, "the gate must wrap the hint call");
        assert!(
            window.contains("repair_hinted = hint_unverified"),
            "the unverified log must say whether the sweep was hinted"
        );
        assert!(
            !window.contains("\"dropped\""),
            "an unverified batch must not be counted as dropped"
        );
    }

    // ---- noetl/server#651 review round 1 ------------------------------------

    /// ⭐ P2 #1 — a background (repair) delivery is a re-send, so the FIRST
    /// negative 2xx receipt ends it `unverified` after exactly one request: no
    /// ~63 s serial retry run in `sweep_once`, and no false `dropped`. The live
    /// path against the same relay still retries to exhaustion.
    ///
    /// Round 2 — driven with the SWEEP's policy ([`UnverifiedHint::Suppress`]):
    /// the re-send is NOT hinted, or `sweep_once` would re-queue the execution
    /// it is repairing ahead of the scan on every later pass.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_background_resend_stops_unverified_on_the_first_refusal() {
        set_fast_retries("7");
        let (base, hits) = scripted_relay(vec![ok(REFUSED_200)]).await;
        let exec = 651_010;
        // So the not-hinted assertion below cannot pass by accident (or fail
        // because of an earlier test's hint).
        crate::handlers::ehdb_mirror_repair_sweep::clear_hints();
        let before_refused = attempt_count("append_refused");
        let before_unverified = outcome_count("unverified");
        let before_dropped = outcome_count("dropped");
        let before_mirrored = outcome_count("mirrored");

        let r = deliver_background(
            &batch_for(&base, exec, &[6_511_001]),
            UnverifiedHint::Suppress,
        )
        .await;

        assert_eq!(r, DeliveryResult::Unverified);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "a repair re-send must not retry a negative receipt"
        );
        assert_eq!(
            attempt_count("append_refused") - before_refused,
            0,
            "the terminal attempt is counted on the terminal label only"
        );
        assert_eq!(outcome_count("unverified") - before_unverified, 1);
        assert_eq!(outcome_count("dropped") - before_dropped, 0, "not a drop");
        assert_eq!(outcome_count("mirrored") - before_mirrored, 0);
        assert!(
            !crate::handlers::ehdb_mirror_repair_sweep::is_hinted(exec),
            "a re-send from a sweep-invoked repair must not re-hint the execution it is \
             repairing"
        );

        // The live path against the same always-refusing relay still retries
        // the full budget and ends `dropped` — its behaviour is unchanged.
        let (base, hits) = scripted_relay(vec![ok(REFUSED_200)]).await;
        let before_dropped = outcome_count("dropped");
        let before_unverified = outcome_count("unverified");
        let r = deliver(&batch_for(&base, 651_011, &[6_511_101])).await;
        assert_eq!(r, DeliveryResult::Dropped);
        assert_eq!(hits.load(Ordering::SeqCst), 8, "max_retries=7 → 8 attempts");
        assert_eq!(outcome_count("dropped") - before_dropped, 1);
        assert_eq!(outcome_count("unverified") - before_unverified, 0);
        clear_retry_env();
    }

    /// Round 2 — the same refusal on an OPERATOR-triggered repair's re-send
    /// ([`UnverifiedHint::Emit`]) is also one
    /// request and `unverified`, but IS hinted: the operator may have repaired
    /// an execution outside the scan's lookback, and the hint is its follow-up.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_operator_repair_resend_stops_unverified_and_hints() {
        set_fast_retries("7");
        let (base, hits) = scripted_relay(vec![ok(REFUSED_200)]).await;
        let exec = 651_019;
        crate::handlers::ehdb_mirror_repair_sweep::clear_hints();
        let before_unverified = outcome_count("unverified");
        let before_dropped = outcome_count("dropped");

        let r =
            deliver_background(&batch_for(&base, exec, &[6_511_901]), UnverifiedHint::Emit).await;

        assert_eq!(r, DeliveryResult::Unverified);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "a repair re-send must not retry a negative receipt"
        );
        assert_eq!(outcome_count("unverified") - before_unverified, 1);
        assert_eq!(outcome_count("dropped") - before_dropped, 0, "not a drop");
        assert!(
            crate::handlers::ehdb_mirror_repair_sweep::is_hinted(exec),
            "an operator-triggered repair that ends unverified must hint the sweep"
        );

        clear_retry_env();
    }

    /// A background re-send still retries transport failures and 5xx, and a
    /// healthy receipt after them is a recovery; a healthy first receipt is a
    /// plain `mirrored`.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_background_resend_still_retries_transport_and_5xx() {
        set_fast_retries("7");
        let script = vec![Step::Hangup, Step::Reply(502, "{}"), ok(HEALTHY_200)];
        let (base, hits) = scripted_relay(script).await;
        let before_recovered = outcome_count("recovered");
        let r = deliver_background(
            &batch_for(&base, 651_012, &[6_511_201]),
            UnverifiedHint::Suppress,
        )
        .await;
        assert_eq!(r, DeliveryResult::Delivered { attempts: 3 });
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        assert_eq!(outcome_count("recovered") - before_recovered, 1);

        let (base, hits) = scripted_relay(vec![ok(HEALTHY_200)]).await;
        let before_mirrored = outcome_count("mirrored");
        let r = deliver_background(
            &batch_for(&base, 651_013, &[6_511_301]),
            UnverifiedHint::Suppress,
        )
        .await;
        assert_eq!(r, DeliveryResult::Delivered { attempts: 1 });
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(outcome_count("mirrored") - before_mirrored, 1);
        clear_retry_env();
    }

    /// The repair path is wired to the re-send delivery, the live path is not,
    /// and the caller's [`UnverifiedHint`] reaches `deliver_inner` (round 2).
    #[test]
    fn mirror_rows_via_routes_background_to_the_resend_delivery() {
        let src = include_str!("ehdb_eventlog_mirror.rs");
        let code = src.split("\n#[cfg(test)]").next().unwrap_or(src);
        fn body_of<'a>(code: &'a str, sig: &str) -> &'a str {
            let start = code.find(sig).unwrap_or_else(|| panic!("{sig} not found"));
            let body = &code[start..];
            &body[..body.find("\n}\n").unwrap_or(body.len())]
        }
        let fn_body = |sig: &str| body_of(code, sig);

        // The public entry points: `mirror_rows_via` always hints; the
        // background entry point passes its caller's policy through.
        assert!(
            fn_body("pub async fn mirror_rows_via(")
                .contains("mirror_rows_inner(state, rows, path, UnverifiedHint::Emit)"),
            "mirror_rows_via must keep hinting for its callers"
        );
        assert!(
            fn_body("pub async fn mirror_rows_background(")
                .contains("mirror_rows_inner(state, rows, MirrorPath::Background, hint)"),
            "mirror_rows_background must pass the caller's hint policy through"
        );

        let body = fn_body("async fn mirror_rows_inner(");
        let bg = body
            .find("MirrorPath::Background =>")
            .expect("mirror_rows_inner must branch on MirrorPath::Background");
        assert!(
            body[bg..].contains("deliver_background(&batch, hint)"),
            "a background re-mirror must use the re-send delivery with the caller's policy"
        );
        assert!(
            fn_body("pub(crate) async fn deliver_background(")
                .contains("deliver_inner(batch, 0, true, true, hint == UnverifiedHint::Emit)"),
            "deliver_background must pass resend = true and the caller's hint policy"
        );
        // Every other delivery hints.
        let first = fn_body("pub(crate) async fn deliver_first_attempt(");
        assert!(
            first.contains("deliver_inner(batch, 0, false, false, true)"),
            "the async drain's first attempt must hint"
        );
        let from = fn_body("pub(crate) async fn deliver_from(");
        assert!(
            from.contains("deliver_inner(batch, start_attempt, true, false, true)"),
            "a resumed live delivery must hint"
        );
    }

    /// P3 #4 — a `Degraded` receipt (here `appended:0`) after a 5xx is just as
    /// ambiguous as a refusal: `unverified`, not retried, not dropped.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_degraded_receipt_after_a_5xx_is_unverified() {
        set_fast_retries("7");
        let script = vec![
            Step::Reply(503, "{}"),
            ok(r#"{"outcome":"ok","tier_query_source":"service","appended":0}"#),
        ];
        let (base, hits) = scripted_relay(script).await;
        let exec = 651_014;
        let before_unverified = outcome_count("unverified");
        let before_dropped = outcome_count("dropped");
        let r = deliver(&batch_for(&base, exec, &[6_511_401])).await;
        assert_eq!(r, DeliveryResult::Unverified);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert_eq!(outcome_count("unverified") - before_unverified, 1);
        assert_eq!(outcome_count("dropped") - before_dropped, 0);
        assert!(crate::handlers::ehdb_mirror_repair_sweep::is_hinted(exec));
        clear_retry_env();
    }

    /// P3 #4 — the ambiguity check runs before the exhaustion check: with
    /// `retries=1`, a 502 then a refusal on the LAST attempt is `unverified`,
    /// not `dropped`.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_refusal_on_the_last_attempt_after_a_5xx_is_unverified_not_dropped() {
        set_fast_retries("1");
        let script = vec![Step::Reply(502, "{}"), ok(REFUSED_200)];
        let (base, hits) = scripted_relay(script).await;
        let before_unverified = outcome_count("unverified");
        let before_dropped = outcome_count("dropped");
        let r = deliver(&batch_for(&base, 651_015, &[6_511_501])).await;
        assert_eq!(r, DeliveryResult::Unverified);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert_eq!(outcome_count("unverified") - before_unverified, 1);
        assert_eq!(outcome_count("dropped") - before_dropped, 0);
        clear_retry_env();
    }

    /// P3 #4 — 408 and 429 are retryable statuses the relay may have applied,
    /// so they make the delivery ambiguous exactly like a 5xx.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_408_or_429_counts_as_ambiguous() {
        set_fast_retries("7");
        for (i, code) in [408u16, 429].into_iter().enumerate() {
            let script = vec![Step::Reply(code, "{}"), ok(REFUSED_200)];
            let (base, hits) = scripted_relay(script).await;
            let before_unverified = outcome_count("unverified");
            let before_dropped = outcome_count("dropped");
            let exec = 651_016 + i as i64;
            let r = deliver(&batch_for(&base, exec, &[6_511_601 + i as i64])).await;
            assert_eq!(r, DeliveryResult::Unverified, "{code}");
            assert_eq!(hits.load(Ordering::SeqCst), 2, "{code}");
            assert_eq!(outcome_count("unverified") - before_unverified, 1, "{code}");
            assert_eq!(outcome_count("dropped") - before_dropped, 0, "{code}");
        }
        clear_retry_env();
    }

    /// P3 #4 — a 2xx whose body cannot be read stays `Delivered` (the relay
    /// decided success before writing it) and is not `unverified`. A deliberate
    /// choice; see the comment on that branch in `deliver_inner`.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_2xx_with_an_unreadable_body_stays_delivered() {
        set_fast_retries("7");
        let (base, hits) = scripted_relay(vec![Step::Truncated(200)]).await;
        let before_mirrored = outcome_count("mirrored");
        let before_unverified = outcome_count("unverified");
        let before_dropped = outcome_count("dropped");
        let r = deliver(&batch_for(&base, 651_018, &[6_511_801])).await;
        assert_eq!(r, DeliveryResult::Delivered { attempts: 1 });
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(outcome_count("mirrored") - before_mirrored, 1);
        assert_eq!(outcome_count("unverified") - before_unverified, 0);
        assert_eq!(outcome_count("dropped") - before_dropped, 0);
        clear_retry_env();
    }

    /// P3 #6 — `append_refused` is per-request only on the tier-service path.
    /// On the worker's pod-local path (`tier_query_source` `local` /
    /// `downgraded_local`) `serve_state` is process-global, so it is ignored
    /// and `appended` decides.
    #[test]
    fn classify_ack_trusts_append_refused_only_from_the_service_path() {
        use AckVerdict::{Degraded, Delivered, Refused};
        for (body, want) in [
            // Service path (the worker's actual reply) and an absent/null field.
            (REFUSED_200, Refused),
            (
                r#"{"outcome":"ok","appended":1,"serve_state":"append_refused"}"#,
                Refused,
            ),
            (
                r#"{"outcome":"ok","tier_query_source":null,"appended":1,"serve_state":"append_refused"}"#,
                Refused,
            ),
            // Pod-local path: the label is the process's last decision.
            (
                r#"{"action":"ehdb.tier.append","outcome":"ok","tier_query_source":"local","appended":1,"serve_state":"append_refused"}"#,
                Delivered,
            ),
            (
                r#"{"action":"ehdb.tier.append","outcome":"ok","tier_query_source":"downgraded_local","appended":1,"serve_state":"append_refused"}"#,
                Delivered,
            ),
            // ... but `appended` is still checked there.
            (
                r#"{"outcome":"ok","tier_query_source":"local","appended":0,"serve_state":"append_refused"}"#,
                Degraded("short_count"),
            ),
            // An unknown or non-string source is not the service path either.
            (
                r#"{"outcome":"ok","tier_query_source":"misconfigured","appended":1,"serve_state":"append_refused"}"#,
                Delivered,
            ),
            (
                r#"{"outcome":"ok","tier_query_source":7,"appended":1,"serve_state":"append_refused"}"#,
                Delivered,
            ),
        ] {
            assert_eq!(classify_ack(body, 1), want, "{body:?}");
        }
    }
}
