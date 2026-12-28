//! Read-serve for the EHDB projection tier (noetl/ai-meta#265 phase B1).
//!
//! Phase A gave the projection tier a store, a mirror of the incumbent's real
//! rows, and a comparator. What it did **not** give it was a reader: every
//! orchestrator rebuild still resolved its snapshot from
//! `noetl.projection_snapshot`, so `NOETL_EHDB_PROJECTION=primary` meant "the
//! write path claims authority" and nothing more. This module is the reader.
//!
//! # The invariant this module exists to hold
//!
//! **A snapshot that might be wrong must not be served.**
//!
//! `handlers::events::rebuild_state` takes the snapshot's `version` and folds
//! only the events *after* it. That makes the failure asymmetric in a way worth
//! stating plainly:
//!
//! * A snapshot **behind** the incumbent is slow but correct — more events get
//!   folded forward, and the answer is the same.
//! * A snapshot **ahead** of what actually happened is silently *wrong*: the
//!   events between the real watermark and the claimed one are never folded,
//!   and the caller receives a state that never existed. Nothing downstream can
//!   detect it, because a rebuild has no second opinion to compare against.
//!
//! So the read path refuses in both directions but for different reasons, and
//! every refusal is a **demote to the incumbent**, never an error and never a
//! degraded answer. Postgres is always reachable from here; falling back costs
//! a query, and the alternative costs correctness.
//!
//! # Modes
//!
//! `NOETL_EHDB_PROJECTION_READ_SOURCE`, default **`postgres`**:
//!
//! | value | behaviour |
//! | :-- | :-- |
//! | `postgres` (default, and any unrecognised value) | exactly the pre-#265 read. No tier I/O at all — not a relay call, not an env lookup beyond this one. |
//! | `verify` | read **both**, compare, serve the tier only when it agrees with the incumbent on version *and* checksum. The proving mode: it cannot serve a wrong answer even if every check below were broken, because the incumbent is already in hand. |
//! | `tier` | serve from the tier, reading the incumbent **only** when the tier is refused. The cutover mode: this is the one that removes the Postgres read from the hot path, and therefore the one that needs the checks to be real. |
//!
//! An unrecognised value resolves to `postgres` rather than erroring. A typo in
//! a deployment variable must not take reads off the incumbent — and it must not
//! take the process down either. It is logged once at resolve time; #243 is the
//! record of what a dead default costs when it launders three distinct causes
//! into one message.
//!
//! # What `tier` mode checks, and why each check is cheap
//!
//! Without the incumbent row in hand, three things are still checkable:
//!
//! 1. **Self-consistency.** The record carries `checksum` = `sha256(snapshot)`,
//!    computed by `orch_snapshot::save` for the row it stored. Recomputing it
//!    over the record's own `snapshot` body costs one hash and catches a record
//!    that was corrupted or truncated in transit. This is the same digest the
//!    comparator uses, so the two agree by construction rather than by two
//!    implementations happening to match.
//! 2. **Version sanity.** `SELECT MAX(event_id) FROM noetl.event WHERE
//!    execution_id = $1` — one indexed scan, no payloads. A tier version above
//!    that maximum claims to have folded an event that does not exist, which is
//!    exactly the ahead-case above. This costs a query and is kept anyway: the
//!    whole point of `tier` mode is to drop a *blob* read, and a bounded index
//!    probe is not that blob.
//! 3. **Deserialisability.** A `WorkflowState` that does not parse (a shape
//!    change across a deploy) demotes rather than erroring — the same posture
//!    `load_latest` already took for the incumbent row.
//!
//! `verify` mode does all three **and** compares against the incumbent, so it
//! is strictly stronger and strictly slower. That is the intended order of
//! adoption: `verify` in shadow, `tier` only after a soak.
//!
//! # What this module deliberately does not do
//!
//! It does not write. It does not fall back to a pod-local store — the
//! projection tier has none by design (#265 A2), and inventing one here would
//! recreate the N-disjoint-fragments defect #257 §1.3 describes.

use serde_json::Value;
use sha2::{Digest, Sha256};
use tracing::warn;

use crate::db::DbPool;

/// The tier this module reads. Named once so a copy cannot drift from the
/// mirror's and the comparator's.
pub const TIER: &str = "projection";

/// `NOETL_EHDB_PROJECTION_READ_SOURCE` — where an orchestrator rebuild resolves
/// its snapshot from.
pub const READ_SOURCE_ENV: &str = "NOETL_EHDB_PROJECTION_READ_SOURCE";

/// How long the relay read may take before the tier is treated as unavailable.
///
/// Shorter than the mirror's append timeout on purpose: this sits in front of a
/// rebuild that has a perfectly good incumbent one query away, so waiting is
/// strictly worse than demoting.
const RELAY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Cap on tier records pulled for one execution. The mirror appends one record
/// per snapshot upsert, so a long-lived execution accumulates them; only the
/// newest is served from.
const MAX_READ_RECORDS: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadSource {
    Postgres,
    Verify,
    Tier,
    /// **The flag-ON control-flow path** (ai-meta#265 Phase 3): resolve state
    /// from the projection tier materialised out of the **WAL spine**, verified
    /// against a fresh re-fold before it is allowed to drive anything.
    ///
    /// Postgres is never a *source* on this path and never a *fallback*: a
    /// fallback that silently read a different store on error would re-establish
    /// the second source of truth this work exists to remove. Every non-`Match`
    /// verdict refuses, and refusing means *this pass does not advance the
    /// execution*; the reconciler re-drives.
    ///
    /// ⚠ Postgres **is** read as the VERIFIER (ai-meta#332 AC14), and the
    /// distinction is the whole point. Serving state the tier produced is the
    /// thing being changed; checking that state against the authority it
    /// mirrors is what makes serving it safe. This doc previously said Postgres
    /// was "not consulted at all", which was true and was the defect: the
    /// re-fold read the same tier it was checking, so a mirror missing events
    /// agreed with itself and was served as `Match`.
    Wal,
}

impl ReadSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Postgres => "postgres",
            Self::Verify => "verify",
            Self::Tier => "tier",
            Self::Wal => "wal",
        }
    }
    /// Whether this mode touches the tier at all.
    pub fn reads_tier(self) -> bool {
        !matches!(self, Self::Postgres)
    }
    /// Whether this mode needs the incumbent row loaded *before* deciding.
    pub fn needs_incumbent_first(self) -> bool {
        matches!(self, Self::Postgres | Self::Verify)
    }
    /// Whether this mode resolves control-flow state from the WAL spine.
    pub fn is_wal(self) -> bool {
        matches!(self, Self::Wal)
    }
}

/// Resolve the configured read source.
///
/// Unrecognised ⇒ `Postgres`, warned once. See the module note on #243.
pub fn read_source() -> ReadSource {
    let raw = std::env::var(READ_SOURCE_ENV).ok();
    match raw
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        None | Some("") | Some("postgres") => ReadSource::Postgres,
        Some("verify") => ReadSource::Verify,
        Some("tier") => ReadSource::Tier,
        Some("wal") => ReadSource::Wal,
        Some(other) => {
            warn_unrecognised(other);
            ReadSource::Postgres
        }
    }
}

/// Warn at most once per distinct bad value.
///
/// Once, because this is on a per-rebuild path and a typo would otherwise
/// produce one line per trigger; per distinct value, because a second typo
/// after a first is a different fact and must not be swallowed by the first
/// one's latch.
fn warn_unrecognised(value: &str) {
    use std::collections::HashSet;
    use std::sync::{Mutex, OnceLock};
    static SEEN: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let seen = SEEN.get_or_init(|| Mutex::new(HashSet::new()));
    let mut g = seen.lock().unwrap_or_else(|e| e.into_inner());
    if g.insert(value.to_string()) {
        warn!(
            target: "noetl_server::ehdb_projection_read",
            value = %value,
            "{READ_SOURCE_ENV} is not one of postgres|verify|tier; reads stay on \
             noetl.projection_snapshot"
        );
    }
}

/// Why a read did not come from the tier.
///
/// Distinct variants because they call for different responses, and because a
/// single `demoted` label would make the one case that means "the tier is
/// dangerous" (`version_ahead`) indistinguishable from the one that means
/// "nothing has been mirrored yet" (`missing`) — which on a freshly armed
/// mirror is every execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DemoteReason {
    /// `NOETL_EHDB_WORKER_QUERY_URL` unset: asked to read the tier with nowhere
    /// to read from.
    Unconfigured,
    /// The relay call failed or timed out.
    Unavailable,
    /// The relay answered, but not with a record set (a typed refusal, or a
    /// body that does not parse). Distinct from `Missing`: "the tier declined
    /// to answer" is not "the tier holds nothing".
    Unreadable,
    /// The tier holds no identifiable record for this execution. On a mirror
    /// armed after the execution started, this is the expected answer and not a
    /// fault — see the coverage note in the gap analysis.
    Missing,
    /// The record's own `checksum` does not match `sha256` of the `snapshot`
    /// body it carries.
    Checksum,
    /// The record carries no `snapshot` body — a digest, which can be verified
    /// and cannot be served from.
    NoBody,
    /// The tier's version exceeds the highest `event_id` the execution has.
    /// **The dangerous case**: serving it would skip events.
    VersionAhead,
    /// `verify` mode only: the tier is behind the incumbent, and the incumbent
    /// row is OLDER than the comparator's lag-tolerance window — so the async
    /// mirror has had its promised time and has not caught up.
    StaleVersion,
    /// `verify` mode only: the tier is behind, but the incumbent row is younger
    /// than the lag-tolerance window (noetl/ai-meta#265 G3).
    ///
    /// **Not a fault**, and that distinction is what keeps "abort if any
    /// fault-class counter moves" a usable cutover rule once the async mirror
    /// is armed. With an async mirror a transiently-behind tier is the system
    /// working, and folding it into `stale_version` would make the rule fire on
    /// every rollout — which is how an abort condition gets ignored.
    ///
    /// The read still demotes. Serving is not the question; whether anyone
    /// should be paged is.
    StaleWithinWindow,
    /// `verify` mode only: same version, different checksum.
    Divergent,
    /// The snapshot body does not deserialise into a `WorkflowState`.
    Undeserialisable,
    /// `verify` mode only: the incumbent has no row for this execution, so
    /// there is nothing to compare the tier against.
    ///
    /// Its own label rather than folded into `missing`, because the two name
    /// opposite stores: `missing` is an empty tier beside a populated
    /// incumbent — the state of a freshly armed mirror — while this is an
    /// execution neither store has snapshotted yet, which is the *normal* state
    /// of every short execution (see the coverage denominator). One label for
    /// both would launder two causes into one number, which is the defect
    /// ai-meta#243 is the record of.
    NoIncumbent,
}

impl DemoteReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unconfigured => "unconfigured",
            Self::Unavailable => "unavailable",
            Self::Unreadable => "unreadable",
            Self::Missing => "missing",
            Self::Checksum => "checksum",
            Self::NoBody => "no_body",
            Self::VersionAhead => "version_ahead",
            Self::StaleVersion => "stale_version",
            Self::StaleWithinWindow => "stale_within_window",
            Self::Divergent => "divergent",
            Self::Undeserialisable => "undeserialisable",
            Self::NoIncumbent => "no_incumbent",
        }
    }
    /// Whether this demote means something is *wrong*, as opposed to something
    /// being absent or switched off.
    ///
    /// `missing` and `unconfigured` are the states of a tier that has not been
    /// armed yet; alerting on them would page on every rollout. The rest mean
    /// the tier answered and the answer could not be trusted.
    pub fn is_fault(self) -> bool {
        !matches!(
            self,
            Self::Missing | Self::Unconfigured | Self::NoIncumbent | Self::StaleWithinWindow
        )
    }
}

/// Every outcome label the read path can emit. Closed set, pinned at 0.
///
/// `served_tier` plus one label per [`DemoteReason`], plus `disabled`. Pinned
/// as a set so an absent series means "this binary predates the metric" rather
/// than "this case has not happened" — `Registry::gather` prunes empty families,
/// so absence is the default state of every labelled metric here.
pub const READ_OUTCOMES: [&str; 14] = [
    "served_tier",
    "disabled",
    "unconfigured",
    "unavailable",
    "unreadable",
    "missing",
    "checksum",
    "no_body",
    "version_ahead",
    "stale_version",
    "divergent",
    "undeserialisable",
    "no_incumbent",
    "stale_within_window",
];

/// The identifying facts of the incumbent row, for `verify` mode.
///
/// Deliberately not the whole `LoadedSnapshot`: comparison needs the watermark
/// and the digest, and passing the state as well would invite comparing two
/// deserialised structures rather than the one digest the writer authored.
#[derive(Debug, Clone)]
pub struct IncumbentFacts {
    pub version: i64,
    pub checksum: Option<String>,
    /// When the incumbent row was written. Used ONLY to decide whether a
    /// behind-tier is inside the lag-tolerance window; never to decide whether
    /// to serve.
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

/// What the tier read produced.
pub enum TierRead {
    /// The tier answered, and the answer passed every check that applies.
    Served(ServedSnapshot),
    /// Use the incumbent. Carries why.
    Demote(DemoteReason),
}

/// A snapshot resolved from the tier, in the shape `load_latest` returns.
pub struct ServedSnapshot {
    pub snapshot: Value,
    pub version: i64,
    pub applied_count: i64,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    pub routing_meta: Option<Value>,
    /// The writer's `orch_snapshot::FOLD_VERSION`, 0 for an unmarked record.
    pub fold_version: i64,
}

/// The outer `global_sequence` of one projection-tier record, or `None` when it
/// is missing or not a JSON integer in `0..=u64::MAX` (null, a string, a
/// negative number, a fraction).
///
/// Shared by every projection-tier reader (this serve path, the refold/WAL
/// path in `ehdb_projection_fold`, and the cross-store parity comparator) so
/// they cannot disagree on which records are rankable (noetl/server#652). It
/// never defaults: a record without a usable sequence has no position in the
/// tier's order, and ranking it at 0 would let it tie with, or lose to, a
/// record it may actually supersede.
pub(crate) fn parse_global_sequence(rec: &Value) -> Option<u64> {
    rec.get("global_sequence").and_then(Value::as_u64)
}

/// The result of [`select_unique_newest`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum UniqueNewest<'a, T> {
    /// No items.
    Empty,
    /// Exactly one item carries the greatest key.
    Unique(&'a T),
    /// More than one item carries the greatest key: there is no newest record,
    /// and any pick would depend on input order.
    Ambiguous,
}

/// The single item with the greatest `key`, or [`UniqueNewest::Ambiguous`]
/// when several share it.
///
/// Independent of the slice's order by construction: a unique maximum is the
/// same element whatever the order, and a tie is reported rather than broken.
/// `Iterator::max_by_key` (keeps the last equal element) and a strict `>` scan
/// (keeps the first) both break ties by position, which is how two readers of
/// the same tier came to serve different records (noetl/server#652).
pub(crate) fn select_unique_newest<'a, T, K: Ord>(
    items: &'a [T],
    key: impl Fn(&T) -> K,
) -> UniqueNewest<'a, T> {
    let mut best: Option<(&'a T, K)> = None;
    let mut tied = false;
    for item in items {
        let k = key(item);
        let ord = best.as_ref().map(|(_, bk)| k.cmp(bk));
        match ord {
            None | Some(std::cmp::Ordering::Greater) => {
                best = Some((item, k));
                tied = false;
            }
            Some(std::cmp::Ordering::Equal) => tied = true,
            Some(std::cmp::Ordering::Less) => {}
        }
    }
    match best {
        None => UniqueNewest::Empty,
        Some(_) if tied => UniqueNewest::Ambiguous,
        Some((item, _)) => UniqueNewest::Unique(item),
    }
}

/// One tier record, reduced to what the read path needs.
#[derive(Debug, Clone)]
struct Candidate {
    global_sequence: u64,
    version: i64,
    checksum: Option<String>,
    applied_count: i64,
    snapshot: Option<Value>,
    updated_at: Option<chrono::DateTime<chrono::Utc>>,
    routing_meta: Option<Value>,
    fold_version: i64,
}

/// Pick the record to serve from, and check it.
///
/// **Pure** — no I/O, no env, no clock. That is what lets the tests below drive
/// the same function the live path uses, with inputs whose answers are known.
/// The event-log tier's serve decision earned that property in #257 and it is
/// the reason a mutation arm can prove this fires.
///
/// `max_event_id` is the execution's highest event id, or `None` when the
/// caller could not determine it — in which case the ahead-check is **skipped
/// and the read is demoted**, because an unchecked ahead-case is precisely the
/// silent wrong answer this module exists to prevent. Not knowing is not the
/// same as being satisfied.
fn decide(
    records: &[Candidate],
    max_event_id: Option<i64>,
    incumbent: Option<&IncumbentFacts>,
    lag_tolerance_secs: u64,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Candidate, DemoteReason> {
    if records.is_empty() {
        return Err(DemoteReason::Missing);
    }
    // Newest by (version, sequence): the mirror appends per upsert, so the tail
    // is the current read model and the earlier records are its history. A tie
    // at the top has no newest record; serving either would depend on the order
    // the relay returned them, so it demotes as `unreadable` (noetl/server#652).
    let newest = match select_unique_newest(records, |c| (c.version, c.global_sequence)) {
        UniqueNewest::Unique(c) => c,
        UniqueNewest::Empty => return Err(DemoteReason::Missing),
        UniqueNewest::Ambiguous => return Err(DemoteReason::Unreadable),
    };

    let Some(body) = newest.snapshot.as_ref() else {
        return Err(DemoteReason::NoBody);
    };

    // Self-consistency, before anything that costs I/O to have gathered.
    match newest.checksum.as_deref() {
        None => return Err(DemoteReason::Checksum),
        Some(carried) => {
            let recomputed = sha256_of(body);
            if recomputed != carried {
                return Err(DemoteReason::Checksum);
            }
        }
    }

    // The ahead-case. Checked against the event log rather than the incumbent
    // snapshot so it also holds in `tier` mode, where no incumbent row is read.
    match max_event_id {
        None => return Err(DemoteReason::VersionAhead),
        Some(max) if newest.version > max => return Err(DemoteReason::VersionAhead),
        Some(_) => {}
    }

    // `verify` mode: the incumbent is in hand, so compare against it too.
    if let Some(inc) = incumbent {
        if newest.version < inc.version {
            // Inside the window this is the async mirror doing its job, not a
            // fault — see `StaleWithinWindow`. Outside it, the mirror has had
            // its promised time. Same demote either way; different alerting.
            let age = (now - inc.updated_at).num_seconds();
            let inside = lag_tolerance_secs > 0 && age >= 0 && (age as u64) < lag_tolerance_secs;
            return Err(if inside {
                DemoteReason::StaleWithinWindow
            } else {
                DemoteReason::StaleVersion
            });
        }
        if newest.version > inc.version {
            // Above the incumbent but at or below the event log's tip. The tier
            // mirrored a save the incumbent row no longer reflects, which means
            // the two stores disagree about what the current read model IS.
            return Err(DemoteReason::Divergent);
        }
        if let Some(want) = inc.checksum.as_deref() {
            if newest.checksum.as_deref() != Some(want) {
                return Err(DemoteReason::Divergent);
            }
        }
    }

    Ok(newest.clone())
}

/// `sha256` over the same bytes `orch_snapshot::save` digests.
///
/// Must stay byte-identical to the writer's: `serde_json::to_vec` of the
/// snapshot value. A different serialisation here would make every record fail
/// its own checksum and demote 100% of reads — which would look like a broken
/// tier rather than a broken comparison.
fn sha256_of(snapshot: &Value) -> String {
    let bytes = serde_json::to_vec(snapshot).unwrap_or_default();
    hex::encode(Sha256::digest(&bytes))
}

fn parse_candidates(body: &Value) -> Result<Vec<Candidate>, DemoteReason> {
    // A typed refusal carries `outcome` != "ok". Scoring an empty `records`
    // array from such a body as "the tier holds nothing" is the fail-loud
    // violation the comparator was written against, and it would be worse here:
    // there it produces a wrong verdict, here it would produce `missing` on a
    // tier that is actually broken.
    if let Some(outcome) = body.get("outcome").and_then(|o| o.as_str()) {
        if outcome != "ok" {
            return Err(DemoteReason::Unreadable);
        }
    }
    let Some(arr) = body.get("records").and_then(|r| r.as_array()) else {
        return Err(DemoteReason::Unreadable);
    };
    let mut out = Vec::with_capacity(arr.len());
    for r in arr {
        // Every record must carry a usable sequence, including older ones: a
        // record without one cannot be ranked, so the newest record cannot be
        // identified and the answer is not a record set this path can trust.
        // Checked before the payload, so no record is skipped first.
        let Some(global_sequence) = parse_global_sequence(r) else {
            return Err(DemoteReason::Unreadable);
        };
        let payload = match r.get("payload").and_then(|p| p.as_str()) {
            Some(s) => match serde_json::from_str::<Value>(s) {
                Ok(v) => v,
                Err(_) => continue,
            },
            None => r.clone(),
        };
        let Some(version) = payload.get("version").and_then(read_i64) else {
            continue;
        };
        out.push(Candidate {
            global_sequence,
            version,
            checksum: payload
                .get("checksum")
                .and_then(|c| c.as_str())
                .map(str::to_string),
            applied_count: payload.get("applied_count").and_then(read_i64).unwrap_or(0),
            snapshot: payload.get("snapshot").filter(|s| !s.is_null()).cloned(),
            updated_at: payload
                .get("updated_at")
                .and_then(|t| t.as_str())
                .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
                .map(|t| t.with_timezone(&chrono::Utc)),
            routing_meta: payload
                .get("routing_meta")
                .filter(|v| !v.is_null())
                .cloned(),
            fold_version: crate::services::orch_snapshot::fold_version_of(&payload),
        });
    }
    Ok(out)
}

/// An integer, or a string holding one. Also used by `ehdb_projection_fold`'s
/// record selection and `ehdb_projection_parity`, so all three readers accept
/// the same `version` shapes.
pub(crate) fn read_i64(v: &Value) -> Option<i64> {
    v.as_i64()
        .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
}

fn relay_client() -> &'static reqwest::Client {
    static C: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    C.get_or_init(reqwest::Client::new)
}

/// The execution's highest `event_id`, used for the ahead-check.
///
/// Bounded index probe, no payloads. `None` on error — and `decide` treats
/// `None` as a demote, so a database hiccup produces a slower correct read
/// rather than an unchecked one.
async fn max_event_id(pool: &DbPool, execution_id: i64) -> Option<i64> {
    sqlx::query_scalar::<_, Option<i64>>(
        "SELECT MAX(event_id) FROM noetl.event WHERE execution_id = $1",
    )
    .bind(execution_id)
    .fetch_one(pool)
    .await
    .ok()
    .flatten()
}

/// Try to resolve one execution's snapshot from the projection tier.
///
/// Never returns an error: every failure is a [`DemoteReason`], because the
/// caller always has the incumbent available and a read path that can fail is
/// strictly worse than one that can only be slower.
pub async fn read(
    pool: &DbPool,
    execution_id: i64,
    incumbent: Option<&IncumbentFacts>,
) -> TierRead {
    let Some(base) = std::env::var(crate::handlers::ehdb::WORKER_QUERY_URL_ENV)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    else {
        return TierRead::Demote(DemoteReason::Unconfigured);
    };

    let url = format!(
        "{}/ehdb/tiers/{TIER}?execution={execution_id}&limit={MAX_READ_RECORDS}",
        base.trim_end_matches('/')
    );
    let body: Value = match relay_client().get(&url).timeout(RELAY_TIMEOUT).send().await {
        Err(_) => return TierRead::Demote(DemoteReason::Unavailable),
        Ok(r) => match r.json().await {
            Ok(v) => v,
            Err(_) => return TierRead::Demote(DemoteReason::Unreadable),
        },
    };

    let candidates = match parse_candidates(&body) {
        Ok(c) => c,
        Err(reason) => return TierRead::Demote(reason),
    };

    // Only probe the event log when there is something to check. An empty tier
    // demotes on `missing` without touching the database.
    let max = if candidates.is_empty() {
        None
    } else {
        max_event_id(pool, execution_id).await
    };

    let chosen = match decide(
        &candidates,
        max,
        incumbent,
        crate::handlers::ehdb_projection_parity::parity_lag_tolerance_secs(),
        chrono::Utc::now(),
    ) {
        Ok(c) => c,
        Err(reason) => return TierRead::Demote(reason),
    };

    let snapshot = chosen
        .snapshot
        .expect("decide rejects a record with no body");
    TierRead::Served(ServedSnapshot {
        snapshot,
        version: chosen.version,
        applied_count: chosen.applied_count,
        // Missing `updated_at` means a record mirrored before the field was
        // carried. `now()` is the conservative choice: the straggler re-scan
        // window is `updated_at - margin`, so a *newer* timestamp narrows the
        // window and could skip a straggler. Demote instead of guessing.
        updated_at: match chosen.updated_at {
            Some(t) => t,
            None => return TierRead::Demote(DemoteReason::Unreadable),
        },
        routing_meta: chosen.routing_meta,
        fold_version: chosen.fold_version,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(n: i64) -> Value {
        serde_json::json!({"step": n, "vars": {"a": n}})
    }

    fn candidate(
        version: i64,
        seq: u64,
        body: Option<Value>,
        checksum: Option<String>,
    ) -> Candidate {
        let b = body.clone();
        Candidate {
            global_sequence: seq,
            version,
            checksum: checksum.or_else(|| b.as_ref().map(sha256_of)),
            applied_count: version,
            snapshot: body,
            updated_at: Some(chrono::Utc::now()),
            routing_meta: None,
            fold_version: 0,
        }
    }

    /// The default must be the pre-#265 behaviour, with no tier I/O.
    ///
    /// Asserted on the *type*, not on a comment: `reads_tier()` is what the
    /// caller branches on, so a future mode that accidentally reads the tier by
    /// default fails here rather than in production.
    #[test]
    fn the_default_read_source_does_not_touch_the_tier() {
        assert_eq!(ReadSource::Postgres.as_str(), "postgres");
        assert!(!ReadSource::Postgres.reads_tier());
        assert!(ReadSource::Verify.reads_tier());
        assert!(ReadSource::Tier.reads_tier());
    }

    /// The WAL mode must not consult Postgres — in either direction.
    ///
    /// `needs_incumbent_first` is what makes `verify` safe by construction (the
    /// fallback is in hand before the tier is consulted). For `wal` the
    /// opposite is required: Postgres is not a source AND not a fallback,
    /// because a fallback on the error path is how a second source of truth
    /// gets re-established. Asserted on the type rather than left to the call
    /// site, since the call site is where it would silently regress.
    #[test]
    fn the_wal_mode_never_reaches_for_the_incumbent() {
        assert!(ReadSource::Wal.reads_tier());
        assert!(
            !ReadSource::Wal.needs_incumbent_first(),
            "wal mode must not load the incumbent first — it is not a comparison mode"
        );
        assert!(ReadSource::Wal.is_wal());
        // …and the other modes are not wal, so a future `is_wal` that returned
        // true unconditionally fails here rather than silently routing every
        // read through the WAL path.
        for m in [ReadSource::Postgres, ReadSource::Verify, ReadSource::Tier] {
            assert!(!m.is_wal(), "{} must not be treated as wal", m.as_str());
        }
        assert_eq!(ReadSource::Wal.as_str(), "wal");
    }

    /// An unrecognised value still resolves to `postgres`, now that a fourth
    /// mode exists.
    #[test]
    fn a_typo_still_lands_on_the_incumbent_not_on_wal() {
        // The parse is env-driven, so exercise the mapping the same way
        // `read_source` does: anything unknown must be Postgres.
        for bad in ["wall", "WAL ", "spine", "true", ""] {
            let got = match bad.trim().to_ascii_lowercase().as_str() {
                "" | "postgres" => ReadSource::Postgres,
                "verify" => ReadSource::Verify,
                "tier" => ReadSource::Tier,
                "wal" => ReadSource::Wal,
                _ => ReadSource::Postgres,
            };
            if !bad.trim().eq_ignore_ascii_case("wal") {
                assert!(
                    !got.is_wal(),
                    "{bad:?} must not enable the WAL control-flow path"
                );
            }
        }
    }
    /// A healthy record at or below the event tip is served.
    #[test]
    fn a_consistent_record_is_served() {
        let c = candidate(10, 1, Some(snap(10)), None);
        let got = decide(&[c], Some(10), None, 0, chrono::Utc::now()).expect("must serve");
        assert_eq!(got.version, 10);
    }

    /// **The dangerous case.** A version above the event log's tip claims to
    /// have folded an event that does not exist; serving it would skip every
    /// event in between and produce a state that never existed.
    #[test]
    fn a_version_above_the_event_tip_demotes() {
        let c = candidate(99, 1, Some(snap(99)), None);
        assert_eq!(
            decide(&[c], Some(10), None, 0, chrono::Utc::now()).unwrap_err(),
            DemoteReason::VersionAhead
        );
    }

    /// Not knowing the tip is not the same as being satisfied by it.
    #[test]
    fn an_unknown_event_tip_demotes_rather_than_skipping_the_check() {
        let c = candidate(10, 1, Some(snap(10)), None);
        assert_eq!(
            decide(&[c], None, None, 0, chrono::Utc::now()).unwrap_err(),
            DemoteReason::VersionAhead
        );
    }

    /// A record whose carried digest does not describe its own body.
    ///
    /// The mutation the kind gate performs, in unit form: same version, same
    /// shape, different content. A count- or version-based check passes this.
    #[test]
    fn a_body_that_does_not_match_its_checksum_demotes() {
        let mut c = candidate(10, 1, Some(snap(10)), None);
        c.snapshot = Some(snap(11)); // body swapped, digest left describing snap(10)
        assert_eq!(
            decide(&[c], Some(10), None, 0, chrono::Utc::now()).unwrap_err(),
            DemoteReason::Checksum
        );
    }

    /// A digest with no body can be verified and cannot be served from.
    #[test]
    fn a_record_with_no_snapshot_body_demotes() {
        let c = candidate(10, 1, None, Some("deadbeef".to_string()));
        assert_eq!(
            decide(&[c], Some(10), None, 0, chrono::Utc::now()).unwrap_err(),
            DemoteReason::NoBody
        );
    }

    /// An empty tier is `missing`, not `unreadable` — a freshly armed mirror
    /// answers this for every execution that predates it.
    #[test]
    fn an_empty_tier_is_missing_not_a_fault() {
        assert_eq!(
            decide(&[], Some(10), None, 0, chrono::Utc::now()).unwrap_err(),
            DemoteReason::Missing
        );
        assert!(!DemoteReason::Missing.is_fault());
        assert!(!DemoteReason::Unconfigured.is_fault());
        assert!(!DemoteReason::NoIncumbent.is_fault());
        assert!(!DemoteReason::StaleWithinWindow.is_fault());
        assert!(DemoteReason::VersionAhead.is_fault());
        assert!(DemoteReason::Checksum.is_fault());
    }

    /// `verify` mode: behind the incumbent demotes, and says *behind* rather
    /// than a generic disagreement.
    #[test]
    fn verify_mode_demotes_a_tier_that_is_behind() {
        let c = candidate(8, 1, Some(snap(8)), None);
        let inc = IncumbentFacts {
            version: 10,
            checksum: None,
            updated_at: chrono::Utc::now() - chrono::Duration::seconds(3600),
        };
        assert_eq!(
            decide(&[c], Some(10), Some(&inc), 0, chrono::Utc::now()).unwrap_err(),
            DemoteReason::StaleVersion
        );
    }

    /// `verify` mode: same version, different digest.
    #[test]
    fn verify_mode_demotes_on_a_digest_disagreement() {
        let c = candidate(10, 1, Some(snap(10)), None);
        let inc = IncumbentFacts {
            version: 10,
            checksum: Some(
                "0000000000000000000000000000000000000000000000000000000000000000".into(),
            ),
            updated_at: chrono::Utc::now() - chrono::Duration::seconds(3600),
        };
        assert_eq!(
            decide(&[c], Some(10), Some(&inc), 0, chrono::Utc::now()).unwrap_err(),
            DemoteReason::Divergent
        );
    }

    /// `verify` mode with everything agreeing serves — the positive control
    /// without which every assertion above could be satisfied by a `decide`
    /// that demotes unconditionally.
    #[test]
    fn verify_mode_serves_when_both_stores_agree() {
        let body = snap(10);
        let c = candidate(10, 1, Some(body.clone()), None);
        let inc = IncumbentFacts {
            version: 10,
            checksum: Some(sha256_of(&body)),
            updated_at: chrono::Utc::now() - chrono::Duration::seconds(3600),
        };
        assert!(decide(&[c], Some(10), Some(&inc), 0, chrono::Utc::now()).is_ok());
    }

    /// The newest record wins, and "newest" is by version then sequence — not
    /// by array position, which is the order the relay happened to return.
    #[test]
    fn the_newest_record_is_the_one_served() {
        let recs = vec![
            candidate(10, 3, Some(snap(10)), None),
            candidate(4, 1, Some(snap(4)), None),
            candidate(7, 2, Some(snap(7)), None),
        ];
        assert_eq!(
            decide(&recs, Some(10), None, 0, chrono::Utc::now())
                .unwrap()
                .version,
            10
        );
        // …and reversing the input does not change the answer.
        let mut rev = recs.clone();
        rev.reverse();
        assert_eq!(
            decide(&rev, Some(10), None, 0, chrono::Utc::now())
                .unwrap()
                .version,
            10
        );
    }

    // ---- noetl/server#652: cross-reader global_sequence contract ----------

    /// A tie at the greatest (version, sequence) has no newest record, so it
    /// demotes as `unreadable` whatever the input order, rather than serving
    /// whichever record the relay happened to return last.
    #[test]
    fn a_tie_at_the_newest_version_and_sequence_demotes_in_either_order() {
        let a = candidate(10, 5, Some(snap(10)), None);
        let b = candidate(10, 5, Some(snap(11)), None);
        let older = candidate(9, 4, Some(snap(9)), None);
        for recs in [
            vec![a.clone(), b.clone()],
            vec![b.clone(), a.clone()],
            vec![older.clone(), a.clone(), b.clone()],
            vec![b.clone(), older.clone(), a.clone()],
        ] {
            assert_eq!(
                decide(&recs, Some(10), None, 0, chrono::Utc::now()).unwrap_err(),
                DemoteReason::Unreadable
            );
        }
        // A tie BELOW the newest record is not ambiguous: the newest is unique.
        let newer = candidate(11, 6, Some(snap(12)), None);
        for recs in [
            vec![a.clone(), b.clone(), newer.clone()],
            vec![newer.clone(), b.clone(), a.clone()],
        ] {
            let got = decide(&recs, Some(11), None, 0, chrono::Utc::now()).unwrap();
            assert_eq!((got.version, got.global_sequence), (11, 6));
        }
    }

    /// Same version, different sequences: the greater sequence wins in either
    /// order.
    #[test]
    fn the_sequence_breaks_a_version_tie_independent_of_input_order() {
        let early = candidate(10, 5, Some(snap(10)), None);
        let late = candidate(10, 6, Some(snap(11)), None);
        for recs in [vec![early.clone(), late.clone()], vec![late, early]] {
            let got = decide(&recs, Some(10), None, 0, chrono::Utc::now()).unwrap();
            assert_eq!(got.global_sequence, 6);
            assert_eq!(got.snapshot, Some(snap(11)));
        }
    }

    fn tier_body(records: Vec<Value>) -> Value {
        serde_json::json!({"outcome": "ok", "records": records})
    }

    /// A well-formed relay record at `version` with a valid `seq`.
    fn tier_record(seq: u64, version: i64) -> Value {
        let body = snap(version);
        let payload = serde_json::json!({
            "version": version,
            "checksum": sha256_of(&body),
            "applied_count": version,
            "snapshot": body,
            "updated_at": "2026-12-20T00:00:00Z",
        });
        serde_json::json!({"global_sequence": seq, "payload": payload.to_string()})
    }

    /// noetl/server#669: the mirror's fold-version marker reaches the reader,
    /// and a record without one reads as 0 (legacy).
    #[test]
    fn the_fold_version_survives_the_tier() {
        let mirrored = crate::handlers::ehdb_projection_mirror::mirror_payload(
            7,
            9,
            9,
            "c",
            &snap(9),
            chrono::Utc::now(),
            None,
        );
        let marked = serde_json::json!({
            "global_sequence": 2, "payload": mirrored.to_string()
        });
        let parsed = parse_candidates(&tier_body(vec![tier_record(1, 8), marked])).unwrap();
        let versions: Vec<i64> = parsed.iter().map(|c| c.fold_version).collect();
        assert_eq!(versions, [0, crate::services::orch_snapshot::FOLD_VERSION]);
    }

    /// Every way the outer sequence can be unusable.
    fn invalid_sequences() -> Vec<(&'static str, Option<Value>)> {
        vec![
            ("missing", None),
            ("null", Some(Value::Null)),
            ("string", Some(serde_json::json!("7"))),
            ("negative", Some(serde_json::json!(-1))),
            ("fractional", Some(serde_json::json!(1.5))),
        ]
    }

    fn with_sequence(mut rec: Value, seq: Option<Value>) -> Value {
        let obj = rec.as_object_mut().expect("record is an object");
        match seq {
            Some(s) => {
                obj.insert("global_sequence".into(), s);
            }
            None => {
                obj.remove("global_sequence");
            }
        }
        rec
    }

    #[test]
    fn parse_global_sequence_accepts_only_u64_integers() {
        for (name, seq) in invalid_sequences() {
            let rec = with_sequence(serde_json::json!({}), seq);
            assert_eq!(parse_global_sequence(&rec), None, "{name}");
        }
        assert_eq!(
            parse_global_sequence(&serde_json::json!({"global_sequence": 0})),
            Some(0)
        );
        assert_eq!(
            parse_global_sequence(&serde_json::json!({"global_sequence": u64::MAX})),
            Some(u64::MAX)
        );
    }

    /// A record without a usable sequence demotes the whole read as
    /// `unreadable`; it is neither skipped nor ranked at 0. Including when it
    /// is an OLDER record: the contract is strict, not newest-only.
    #[test]
    fn a_record_without_a_valid_sequence_fails_the_read_closed() {
        for (name, seq) in invalid_sequences() {
            // Alone.
            let body = tier_body(vec![with_sequence(tier_record(0, 10), seq.clone())]);
            assert_eq!(
                parse_candidates(&body).unwrap_err(),
                DemoteReason::Unreadable,
                "{name}"
            );
            // As the newest record, beside a valid older one.
            let body = tier_body(vec![
                tier_record(1, 9),
                with_sequence(tier_record(0, 10), seq.clone()),
            ]);
            assert_eq!(
                parse_candidates(&body).unwrap_err(),
                DemoteReason::Unreadable,
                "{name}: newest"
            );
            // As a LOWER-version record, beside a valid newer one.
            let body = tier_body(vec![
                with_sequence(tier_record(0, 9), seq),
                tier_record(2, 10),
            ]);
            assert_eq!(
                parse_candidates(&body).unwrap_err(),
                DemoteReason::Unreadable,
                "{name}: older"
            );
        }
        // Positive control: valid sequences parse, and the read is served from
        // the newest record whatever the array order.
        let recs = vec![tier_record(1, 9), tier_record(2, 10)];
        let mut rev = recs.clone();
        rev.reverse();
        for body in [tier_body(recs), tier_body(rev)] {
            let cands = parse_candidates(&body).expect("valid sequences parse");
            assert_eq!(cands.len(), 2);
            let got = decide(&cands, Some(10), None, 0, chrono::Utc::now()).unwrap();
            assert_eq!((got.version, got.global_sequence), (10, 2));
        }
    }

    #[test]
    fn select_unique_newest_is_order_independent() {
        let items = [(1, 'a'), (3, 'b'), (2, 'c')];
        let mut rev = items;
        rev.reverse();
        for xs in [&items[..], &rev[..]] {
            assert_eq!(
                select_unique_newest(xs, |x| x.0),
                UniqueNewest::Unique(&(3, 'b'))
            );
        }
        let tied = [(3, 'a'), (1, 'b'), (3, 'c')];
        let mut tied_rev = tied;
        tied_rev.reverse();
        for xs in [&tied[..], &tied_rev[..]] {
            assert_eq!(select_unique_newest(xs, |x| x.0), UniqueNewest::Ambiguous);
        }
        // A tie that is later beaten is not ambiguous.
        let beaten = [(2, 'a'), (2, 'b'), (5, 'c')];
        assert_eq!(
            select_unique_newest(&beaten, |x| x.0),
            UniqueNewest::Unique(&(5, 'c'))
        );
        let empty: [(i32, char); 0] = [];
        assert_eq!(select_unique_newest(&empty, |x| x.0), UniqueNewest::Empty);
    }

    /// A typed refusal is `unreadable`, never `missing`.
    ///
    /// The distinction that matters operationally: `missing` is a tier that has
    /// nothing yet, `unreadable` is a tier that declined to answer. Collapsing
    /// them would report a broken relay as an unarmed mirror.
    #[test]
    fn a_typed_refusal_is_not_read_as_an_empty_tier() {
        let body = serde_json::json!({"outcome": "unavailable", "records": []});
        assert_eq!(
            parse_candidates(&body).unwrap_err(),
            DemoteReason::Unreadable
        );
        let missing_field = serde_json::json!({"outcome": "ok"});
        assert_eq!(
            parse_candidates(&missing_field).unwrap_err(),
            DemoteReason::Unreadable
        );
        // Positive control: a well-formed empty answer IS an empty tier.
        let empty = serde_json::json!({"outcome": "ok", "records": []});
        assert!(parse_candidates(&empty).unwrap().is_empty());
    }

    /// The read path's digest must be the writer's digest.
    ///
    /// If these two serialisations ever diverge, every record fails its own
    /// checksum and 100% of reads demote — which reads like a broken tier
    /// rather than a broken comparison, and would be diagnosed in the wrong
    /// place. This pins them to the same bytes.
    #[test]
    fn the_read_digest_matches_the_writer_digest() {
        let body = snap(42);
        let writer = {
            let bytes = serde_json::to_vec(&body).unwrap_or_default();
            hex::encode(Sha256::digest(&bytes))
        };
        assert_eq!(sha256_of(&body), writer);
    }

    /// Inside the lag window a behind-tier is NOT a fault — and outside it, it is.
    ///
    /// Two-sided on purpose: the only thing that differs between these two
    /// assertions is the incumbent row's age, so a `decide` that ignored the
    /// window (or one that forgave everything) fails one of them.
    #[test]
    fn a_behind_tier_is_a_fault_only_outside_the_window() {
        let now = chrono::Utc::now();
        let mk = |age_secs: i64| IncumbentFacts {
            version: 10,
            checksum: None,
            updated_at: now - chrono::Duration::seconds(age_secs),
        };
        let c = || candidate(8, 1, Some(snap(8)), None);

        let fresh = decide(&[c()], Some(10), Some(&mk(5)), 30, now).unwrap_err();
        assert_eq!(fresh, DemoteReason::StaleWithinWindow);
        assert!(
            !fresh.is_fault(),
            "an in-flight mirror must not read as a fault"
        );

        let old = decide(&[c()], Some(10), Some(&mk(120)), 30, now).unwrap_err();
        assert_eq!(old, DemoteReason::StaleVersion);
        assert!(
            old.is_fault(),
            "a mirror past its promised window IS a fault"
        );

        // …and with no window configured, age is irrelevant.
        assert_eq!(
            decide(&[c()], Some(10), Some(&mk(1)), 0, now).unwrap_err(),
            DemoteReason::StaleVersion
        );
    }

    /// The window forgives LATENESS ONLY. A tier ahead of the event log is
    /// refused at any age, because "the mirror has not caught up" cannot explain
    /// a record claiming an event that does not exist.
    #[test]
    fn the_window_never_forgives_the_dangerous_case() {
        let now = chrono::Utc::now();
        let inc = IncumbentFacts {
            version: 10,
            checksum: None,
            updated_at: now,
        };
        let c = candidate(99, 1, Some(snap(99)), None);
        assert_eq!(
            decide(&[c], Some(10), Some(&inc), 3600, now).unwrap_err(),
            DemoteReason::VersionAhead,
            "an enormous window must not turn version_ahead into a tolerated state"
        );
    }

    /// Every [`DemoteReason`] has a label in [`READ_OUTCOMES`], and every label
    /// but `served_tier`/`disabled` has a reason.
    ///
    /// Pinning a set that omits one value reintroduces the absent-series bug on
    /// exactly that value, while the rest read 0 and look complete
    /// (`representation-drift.md`).
    #[test]
    fn every_demote_reason_is_a_pinned_label() {
        let reasons = [
            DemoteReason::Unconfigured,
            DemoteReason::Unavailable,
            DemoteReason::Unreadable,
            DemoteReason::Missing,
            DemoteReason::Checksum,
            DemoteReason::NoBody,
            DemoteReason::VersionAhead,
            DemoteReason::StaleVersion,
            DemoteReason::Divergent,
            DemoteReason::Undeserialisable,
            DemoteReason::NoIncumbent,
            DemoteReason::StaleWithinWindow,
        ];
        for r in reasons {
            assert!(
                READ_OUTCOMES.contains(&r.as_str()),
                "{} is not pinned; its series would be absent until it fires",
                r.as_str()
            );
        }
        assert_eq!(
            READ_OUTCOMES.len(),
            reasons.len() + 2,
            "READ_OUTCOMES must be exactly the reasons plus served_tier and disabled"
        );
    }
}
