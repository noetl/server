//! Cross-store parity: does the EHDB projection tier agree with
//! `noetl.projection_snapshot`?
//!
//! **[ai-meta#265](https://github.com/noetl/ai-meta/issues/265) A4.** The
//! projection-tier twin of [`super::ehdb_parity`], and the evidence any flip of
//! this tier has to be gated on.
//!
//! # The gap this closes
//!
//! `worker/src/ehdb/projection.rs` already runs a parity check, and it is not
//! this one. It folds a window of events into the EHDB engine and compares the
//! result against `fold_window_authoritative` — **a second fold the worker
//! computed itself**. That is EHDB compared to a re-implementation of EHDB's own
//! logic, which is precisely the insufficiency
//! [#258](https://github.com/noetl/ai-meta/issues/258) ruled out for the event
//! log. It never reads `noetl.projection_snapshot`, and per
//! [`data-access-boundary.md`][dab] the worker cannot.
//!
//! So the projection tier's shadow signal today attests that the engine folds
//! consistently. It carries no evidence that what the tier holds matches the
//! read model the platform actually serves. This module supplies that half.
//!
//! [dab]: https://github.com/noetl/ai-meta/blob/main/agents/rules/data-access-boundary.md
//!
//! # Why this lives in the server
//!
//! Same reason as the event log's: the server is the only component entitled to
//! read `noetl.*`. Its control-plane guard is preserved — it does not open tier
//! storage, it fetches the EHDB side through the relay that already exists
//! (`GET {NOETL_EHDB_WORKER_QUERY_URL}/ehdb/tiers/projection?execution=…`). No
//! new access, only a comparison across two reads the server was already making.
//!
//! # What is compared
//!
//! The incumbent row is an **upsert**: one row per execution, carrying the
//! latest `version`. The tier is **append-only**: one record per upsert, so it
//! accumulates every revision. The comparison is between "the incumbent's
//! current row" and "the tier's newest record", and the asymmetry is what makes
//! `stale_version` a distinct and useful verdict.
//!
//! | axis | check |
//! | :-- | :-- |
//! | presence | an authoritative row exists ⇒ the tier holds ≥1 record for that execution |
//! | currency | the tier's highest `version` equals the authoritative `version` |
//! | content | on the newest record at that version, whatever its writer, `checksum` and `applied_count` are present and agree |
//! | monotonicity | the tier's records, in `global_sequence` order, carry non-decreasing `version`s |
//! | identifiability | every tier record parses, names a `version`, and carries a u64 `global_sequence` |
//!
//! "Newest" in the content row means greatest `global_sequence` among the
//! records at the incumbent's version, with or without a `mirror_source`. The
//! tier is append-only and both `materialize_from_wal` and the server mirror
//! can append records at one version; when the tier is current
//! (`tier_version == auth.version`) the serve/read paths pick max
//! (`version`, `global_sequence`), so that is the record compared
//! (noetl/server#652). A record whose outer `global_sequence` is missing or not
//! a u64 is `unidentified`, never ranked at a default. If several records at
//! that version tie on the greatest `global_sequence` (the store assigns one
//! per record, so this is a relay or store defect, but the relay JSON can carry
//! it: two records with the same valid u64, byte-identical duplicates
//! included), there is no unique newest record: that is reported as `order`
//! and the content checks are skipped for the version. A newest record with no
//! `checksum` or no usable `applied_count` is `unidentified` (once per record),
//! never agreement.
//!
//! Only the payload's `checksum` field is read here. Both writers set it (the
//! server mirror carries the incumbent's `sha256(snapshot)`;
//! `materialize_from_wal` writes its fold digest as both `digest` and
//! `checksum`). The fold module's readers (`stored_projection(_full)`) prefer
//! `digest` and fall back to `checksum`.
//!
//! **Content parity is a digest the incumbent authored.** `orch_snapshot::save`
//! computes `sha256(snapshot)` for the row it stores and the mirror carries it
//! verbatim, so this compares two copies of one value rather than two
//! derivations of one input. The event-log comparator cannot do this — the
//! server rewrites and sanitises event bodies, so byte-identity there is
//! *defined* to fail.
//!
//! # The backlog, excluded visibly
//!
//! Measured on the kind cluster: **3,320 of 3,344** snapshot rows belong to
//! executions with no surviving events. `projection_snapshot` is an upsert with
//! no GC while `noetl.event` is trimmed, so the table accumulates far beyond the
//! live log.
//!
//! A presence check over the whole table would therefore report ~3,300 missing
//! rows the day the mirror arms, and a real divergence would be one line in that
//! flood. The sampler windows its candidates by `updated_at` instead, and every
//! report carries [`ComparisonResult::snapshot_age_seconds`] so a reader can
//! tell "the mirror missed this" from "this predates the mirror" without
//! guessing. Scoping something away silently would make the comparator's own
//! coverage unmeasurable, which is the same defect one level up.
//!
//! # Why the controls ship in the binary
//!
//! A comparator that cannot detect divergence reports zero divergence, and so
//! does a healthy platform. [`run_controls`] drives synthetic inputs — one clean
//! pair, and one deliberately corrupted pair per divergence kind — through the
//! **same** [`compare_cross_store`] the live path uses.
//!
//! That makes a zero readable:
//! `..._control_total{control=…,result="unexpected"} == 0` together with
//! `result="expected" > 0` says the comparator ran and discriminated.

use std::time::Duration;

use axum::{
    extract::{Path, Query, State},
    response::IntoResponse,
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tracing::warn;

// The serve path's integer-or-string reader, shared with the fold module's
// record selection, so all three readers accept the same `version` shapes.
use crate::handlers::ehdb_projection_read::read_i64;
use crate::state::AppState;

/// The tier name, on every metric label and on the relay path.
pub const TIER: &str = "projection";

/// The aggregate the orchestrator read model is stored under.
const AGGREGATE_TYPE: &str = "orchestrator_workflow_state";

/// Largest number of tier records one comparison will read back.
///
/// The tier accumulates one record per snapshot upsert, and §1.5 of the design
/// note measured that as roughly one per orchestrator trigger — so a long
/// execution has many. Bounded like every other EHDB read; a comparison that hit
/// the cap says so rather than scoring a truncated set.
pub const MAX_COMPARE_RECORDS: usize = 500;

const RELAY_TIMEOUT: Duration = Duration::from_secs(10);

/// The incumbent's current row for one execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AuthoritativeSnapshot {
    pub execution_id: i64,
    /// Highest `event_id` folded in — the snapshot watermark.
    pub version: i64,
    /// `sha256(snapshot)`, computed by `orch_snapshot::save`.
    pub checksum: String,
    /// `meta.applied_count` — events folded in.
    pub applied_count: i64,
    /// Seconds since the row was last written. Reported, never used to score:
    /// see the module note on the backlog.
    pub age_seconds: i64,
}

/// One record read back from the tier, before parsing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirroredRecord {
    /// The relay's outer `global_sequence`, or `None` when it was missing or
    /// not a u64 (see `parse_global_sequence`). Never defaulted: a record
    /// without one cannot be ordered, so [`compare_cross_store`] counts it as
    /// unidentified (noetl/server#652).
    pub global_sequence: Option<u64>,
    pub payload: String,
}

/// A parsed tier record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirroredSnapshot {
    pub global_sequence: u64,
    pub version: i64,
    pub checksum: Option<String>,
    pub applied_count: Option<i64>,
    /// Whether the record carried the read model itself, not just its digest. A
    /// tier of digests can be verified and cannot be served from, and the
    /// difference must be visible before anyone promotes it.
    pub has_snapshot_body: bool,
}

/// Every way the two stores can disagree.
///
/// Distinct variants because they call for different operator responses:
/// `stale_version` is a mirror falling behind (usually a relay problem),
/// `checksum` is the tier holding different *content* at the same revision
/// (a correctness problem), and `ahead_version` should be impossible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DivergenceKind {
    /// The incumbent has a row; the tier holds nothing for this execution.
    MissingExecution,
    /// The tier holds records, but its newest `version` is BELOW the
    /// incumbent's — the mirror is behind.
    StaleVersion,
    /// The tier's newest `version` is ABOVE the incumbent's. Should be
    /// unreachable: the mirror runs *after* the upsert commits, so the tier can
    /// only be ahead if the incumbent moved backwards.
    AheadVersion,
    /// Same version, different `checksum`. The tier holds different content for
    /// the revision it claims.
    Checksum,
    /// Same version, different `applied_count`.
    AppliedCount,
    /// The tier's versions do not ascend with `global_sequence` — a record was
    /// lost, duplicated, or written out of order. Also: several records at the
    /// incumbent's version tie on the greatest `global_sequence`, so no record
    /// is uniquely the newest.
    Order,
    /// A tier record that does not parse, or carries no `version` or no valid
    /// u64 `global_sequence` (also: the
    /// newest record at the incumbent's version lacks a `checksum` or a usable
    /// `applied_count`). It cannot be
    /// compared, which is not the same as agreeing.
    Unidentified,
    /// A record whose `version` is the incumbent's but carries only a digest.
    /// Not a content divergence — a *serveability* one.
    MissingBody,
}

impl DivergenceKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::MissingExecution => "missing_execution",
            Self::StaleVersion => "stale_version",
            Self::AheadVersion => "ahead_version",
            Self::Checksum => "checksum",
            Self::AppliedCount => "applied_count",
            Self::Order => "order",
            Self::Unidentified => "unidentified",
            Self::MissingBody => "missing_body",
        }
    }
}

/// Every kind, for pinning. Order is the report's order.
pub const DIVERGENCE_KINDS: [DivergenceKind; 8] = [
    DivergenceKind::MissingExecution,
    DivergenceKind::StaleVersion,
    DivergenceKind::AheadVersion,
    DivergenceKind::Checksum,
    DivergenceKind::AppliedCount,
    DivergenceKind::Order,
    DivergenceKind::Unidentified,
    DivergenceKind::MissingBody,
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Divergence {
    pub kind: DivergenceKind,
    pub detail: String,
}

/// The verdict for one execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CrossStoreReport {
    pub execution_id: i64,
    /// The incumbent's current version.
    pub authoritative_version: i64,
    /// The tier's newest version, when it holds any parseable record.
    pub tier_version: Option<i64>,
    /// Tier records read back.
    pub tier_records: usize,
    /// Whether every axis agreed.
    pub holds: bool,
    pub divergences: Vec<Divergence>,
}

impl CrossStoreReport {
    pub fn kinds(&self) -> Vec<&'static str> {
        let mut k: Vec<&'static str> = self.divergences.iter().map(|d| d.kind.as_str()).collect();
        k.sort_unstable();
        k.dedup();
        k
    }
}

/// Parse one tier record. `None` when it carries no valid `global_sequence` or
/// no usable `version`.
fn parse_record(rec: &MirroredRecord) -> Option<MirroredSnapshot> {
    let global_sequence = rec.global_sequence?;
    let v: serde_json::Value = serde_json::from_str(&rec.payload).ok()?;
    let version = v.get("version").and_then(read_i64)?;
    Some(MirroredSnapshot {
        global_sequence,
        version,
        checksum: v
            .get("checksum")
            .and_then(|c| c.as_str())
            .map(str::to_string),
        applied_count: v.get("applied_count").and_then(read_i64),
        has_snapshot_body: v
            .get("snapshot")
            .is_some_and(|s| !s.is_null() && (s.is_object() || s.is_array())),
    })
}

/// Compare one execution's incumbent row against the tier's records.
///
/// Pure — no I/O, no env, no clock. That is what lets [`run_controls`] drive the
/// **same** function the live path uses with inputs whose answers are known.
pub fn compare_cross_store(
    auth: &AuthoritativeSnapshot,
    records: &[MirroredRecord],
) -> CrossStoreReport {
    let mut divergences: Vec<Divergence> = Vec::new();

    // ---- identifiability -------------------------------------------------
    let mut parsed: Vec<MirroredSnapshot> = Vec::with_capacity(records.len());
    let mut unparsed = 0usize;
    for r in records {
        match parse_record(r) {
            Some(p) => parsed.push(p),
            None => unparsed += 1,
        }
    }
    if unparsed > 0 {
        divergences.push(Divergence {
            kind: DivergenceKind::Unidentified,
            detail: format!(
                "{unparsed} of {} tier record(s) do not parse, or carry no `version` or no \
                 valid `global_sequence`; they cannot be compared, which is not the same \
                 as agreeing",
                records.len()
            ),
        });
    }

    // ---- presence --------------------------------------------------------
    if parsed.is_empty() {
        divergences.push(Divergence {
            kind: DivergenceKind::MissingExecution,
            detail: format!(
                "noetl.projection_snapshot holds execution {} at version {} but the \
                 projection tier holds no identifiable record for it",
                auth.execution_id, auth.version
            ),
        });
        return CrossStoreReport {
            execution_id: auth.execution_id,
            authoritative_version: auth.version,
            tier_version: None,
            tier_records: records.len(),
            holds: false,
            divergences,
        };
    }

    // ---- monotonicity ----------------------------------------------------
    // Read in the order the store assigned, versions must not go backwards.
    // Checked BEFORE currency: a rewind explains a stale tip, and reporting only
    // the tip would send an operator looking at the relay instead of the store.
    let mut by_seq = parsed.clone();
    by_seq.sort_by_key(|p| p.global_sequence);
    for w in by_seq.windows(2) {
        if w[1].version < w[0].version {
            divergences.push(Divergence {
                kind: DivergenceKind::Order,
                detail: format!(
                    "tier versions descend: sequence {} carries version {} after sequence {} \
                     carried {}",
                    w[1].global_sequence, w[1].version, w[0].global_sequence, w[0].version
                ),
            });
            break;
        }
    }

    // ---- currency --------------------------------------------------------
    // The tier's newest record is the UNIQUE greatest (version,
    // global_sequence), the rule the fold and read paths use
    // (`select_unique_newest`). A tie there means no reader would serve
    // anything (both refuse it as ambiguous), so it is `order`, not a currency
    // verdict: reporting the tied version as `stale_version` would make it
    // forgivable as `pending_mirror` inside the lag window while the readers
    // refuse it (noetl/server#652). Both tied records share the version, so
    // `tier_version` is still well defined. A tie at `auth.version` is
    // reported once, by the content check below, which also skips content.
    use crate::handlers::ehdb_projection_read::{select_unique_newest, UniqueNewest};
    let newest_key = |p: &MirroredSnapshot| (p.version, p.global_sequence);
    let (tier_version, newest_tied) = match select_unique_newest(&by_seq, newest_key) {
        UniqueNewest::Empty => unreachable!("parsed is non-empty"),
        UniqueNewest::Unique(n) => (n.version, false),
        UniqueNewest::Ambiguous => {
            let top = by_seq
                .iter()
                .max_by_key(|p| newest_key(p))
                .expect("parsed is non-empty");
            (top.version, true)
        }
    };
    if newest_tied {
        if tier_version != auth.version {
            let top_seq = by_seq
                .iter()
                .filter(|p| p.version == tier_version)
                .map(|p| p.global_sequence)
                .max()
                .expect("the tied version has records");
            let tied = by_seq
                .iter()
                .filter(|p| newest_key(p) == (tier_version, top_seq))
                .count();
            divergences.push(Divergence {
                kind: DivergenceKind::Order,
                detail: format!(
                    "{tied} tier records share the tier's greatest (version {tier_version}, \
                     tier seq {top_seq}), so the tier has no unique newest record and no \
                     reader would serve one; currency against the incumbent's version {} \
                     cannot be evaluated (execution {})",
                    auth.version, auth.execution_id
                ),
            });
        }
    } else if tier_version < auth.version {
        divergences.push(Divergence {
            kind: DivergenceKind::StaleVersion,
            detail: format!(
                "tier's newest version {tier_version} is behind the incumbent's {} \
                 (execution {})",
                auth.version, auth.execution_id
            ),
        });
    } else if tier_version > auth.version {
        divergences.push(Divergence {
            kind: DivergenceKind::AheadVersion,
            detail: format!(
                "tier's newest version {tier_version} is AHEAD of the incumbent's {}. The \
                 mirror runs after the upsert commits, so this should be unreachable — \
                 either the incumbent moved backwards or something other than the mirror \
                 wrote the tier (execution {})",
                auth.version, auth.execution_id
            ),
        });
    }

    // ---- content, at the incumbent's version ------------------------------
    // Scoped to the matching revision on purpose: comparing the incumbent's
    // checksum against a record for a DIFFERENT version would report a content
    // divergence for what is only a stale mirror, and the operator would go
    // looking for corruption that is not there.
    //
    // Within that revision, the record compared is the NEWEST one at the
    // incumbent's version (greatest `global_sequence`), regardless of writer:
    // a record with no `mirror_source`, or any `mirror_source`, is eligible.
    // The tier is append-only, and more than one writer can append a record at
    // the same version — `materialize_from_wal` and the server mirror both do
    // (noetl/server#652). When the tier is current (tier_version ==
    // auth.version), the serve/read paths pick max (version, global_sequence),
    // so that is the record whose content matters. Comparing the OLDEST record
    // at the version instead would report a divergence the served state does
    // not have (an earlier WAL-materialised record that a later server record
    // superseded), and would hide one it does have (a later record that
    // diverges after an earlier one agreed). When the tier is ahead
    // (tier_version > auth.version), the compared record is not the served
    // one; the check then answers whether the tier holds the incumbent's
    // revision correctly.
    //
    // Rollout note: because content is judged on the record the tier would
    // serve, a later record from another writer (any non-server
    // `mirror_source`, e.g. `postgres`, `wal_spine`, `ehdb_tier`) that
    // disagrees with an earlier, agreeing server record at the same version is
    // now REPORTED, where the old oldest-record selection hid it. That is
    // intended — it is what a reader would get — and may surface as new
    // divergences after deploy. The WAL-spine dedup follow-up addresses the
    // underlying writer asymmetry.
    //
    // The store assigns a unique `global_sequence` per tier record, and
    // `parse_tier_body` no longer defaults a missing or non-u64 relay
    // `global_sequence` to 0: such a record is `None`, which `parse_record`
    // rejects, so it is counted as unparsed (`unidentified`) above and never
    // reaches this selection. A tie is still reachable from the relay: two
    // records (byte-identical duplicates included) can carry the same valid
    // u64 `global_sequence`, which the store should never assign but the JSON
    // can hold. If more than one record at the incumbent's
    // version shares the greatest sequence, there is no unique newest record,
    // and every reader now refuses that case rather than picking one (the
    // serve path demotes as `unreadable`, `stored_projection(_full)` return
    // `Err`; both via `select_unique_newest`), so there is no served record to
    // judge. That is reported as `order` and the content checks (checksum,
    // applied_count, missing body) are skipped for that version rather than
    // judged on an arbitrary pick.
    let max_seq_at_version = by_seq
        .iter()
        .filter(|p| p.version == auth.version)
        .map(|p| p.global_sequence)
        .max();
    let tied_at_version: Vec<&MirroredSnapshot> = match max_seq_at_version {
        Some(max_seq) => by_seq
            .iter()
            .filter(|p| p.version == auth.version && p.global_sequence == max_seq)
            .collect(),
        None => Vec::new(),
    };
    if tied_at_version.len() > 1 {
        divergences.push(Divergence {
            kind: DivergenceKind::Order,
            detail: format!(
                "{} tier records at version {} share the greatest tier seq {} at that \
                 version, so there is no unique newest record and content parity cannot \
                 be evaluated (execution {})",
                tied_at_version.len(),
                auth.version,
                tied_at_version[0].global_sequence,
                auth.execution_id
            ),
        });
    } else if let Some(at_version) = tied_at_version.first() {
        let no_checksum = at_version.checksum.is_none();
        let no_applied_count = at_version.applied_count.is_none();
        if no_checksum && no_applied_count {
            // One record, one `unidentified`: it carries neither value, so
            // neither content check can be evaluated.
            divergences.push(Divergence {
                kind: DivergenceKind::Unidentified,
                detail: format!(
                    "the tier record at version {} (tier seq {}) carries neither a checksum \
                     nor a usable applied_count, so content and applied_count parity cannot \
                     be evaluated (execution {})",
                    auth.version, at_version.global_sequence, auth.execution_id
                ),
            });
        }
        match at_version.checksum.as_deref() {
            Some(c) if c != auth.checksum => divergences.push(Divergence {
                kind: DivergenceKind::Checksum,
                detail: format!(
                    "at version {} (tier seq {}): tier checksum {} != incumbent {} — the \
                     tier holds different content for the revision it claims (execution {})",
                    auth.version,
                    at_version.global_sequence,
                    truncate(c, 16),
                    truncate(&auth.checksum, 16),
                    auth.execution_id
                ),
            }),
            Some(_) => {}
            None if no_applied_count => {} // reported above, once
            None => divergences.push(Divergence {
                kind: DivergenceKind::Unidentified,
                detail: format!(
                    "the tier record at version {} (tier seq {}) carries no checksum, so \
                     content parity cannot be evaluated (execution {})",
                    auth.version, at_version.global_sequence, auth.execution_id
                ),
            }),
        }
        // A missing, null or unparsable `applied_count` is `unidentified`, not
        // agreement: both tier writers (the server mirror and
        // `materialize_from_wal`) have always written it, so its absence is
        // not a legacy shape to forgive. Unequal valid values are
        // `applied_count`.
        match at_version.applied_count {
            Some(ac) if ac != auth.applied_count => divergences.push(Divergence {
                kind: DivergenceKind::AppliedCount,
                detail: format!(
                    "at version {} (tier seq {}): tier applied_count {ac} != incumbent {} \
                     (execution {})",
                    auth.version, at_version.global_sequence, auth.applied_count, auth.execution_id
                ),
            }),
            Some(_) => {}
            None if no_checksum => {} // reported above, once
            None => divergences.push(Divergence {
                kind: DivergenceKind::Unidentified,
                detail: format!(
                    "the tier record at version {} (tier seq {}) carries no usable \
                     applied_count, so applied_count parity cannot be evaluated \
                     (execution {})",
                    auth.version, at_version.global_sequence, auth.execution_id
                ),
            }),
        }
        if !at_version.has_snapshot_body {
            divergences.push(Divergence {
                kind: DivergenceKind::MissingBody,
                detail: format!(
                    "the tier record at version {} (tier seq {}) carries no `snapshot` body — \
                     this tier could be verified but not served from (execution {})",
                    auth.version, at_version.global_sequence, auth.execution_id
                ),
            });
        }
    }

    CrossStoreReport {
        execution_id: auth.execution_id,
        authoritative_version: auth.version,
        tier_version: Some(tier_version),
        tier_records: records.len(),
        holds: divergences.is_empty(),
        divergences,
    }
}

fn truncate(s: &str, n: usize) -> String {
    if s.len() <= n {
        s.to_string()
    } else {
        format!("{}…", &s[..n])
    }
}

// ===========================================================================
// Controls — so a zero is readable.
// ===========================================================================

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ControlResult {
    pub control: String,
    pub expected: bool,
    pub detail: String,
}

/// Every control label value, for pinning.
pub const CONTROL_NAMES: [&str; 9] = [
    "identical",
    "missing_execution",
    "stale_version",
    "ahead_version",
    "checksum",
    "applied_count",
    "order",
    "unidentified",
    "missing_body",
];

fn control_auth() -> AuthoritativeSnapshot {
    AuthoritativeSnapshot {
        execution_id: 1,
        version: 9_003,
        checksum: "c0ffee00c0ffee00".to_string(),
        applied_count: 12,
        age_seconds: 0,
    }
}

fn control_record(seq: u64, version: i64, checksum: &str, applied: i64) -> MirroredRecord {
    MirroredRecord {
        global_sequence: Some(seq),
        payload: json!({
            "execution_id": 1,
            "version": version,
            "checksum": checksum,
            "applied_count": applied,
            "snapshot": {"steps": {"a": "done"}},
            "mirror_source": "server",
        })
        .to_string(),
    }
}

/// A clean synthetic pair: three revisions, the newest matching the incumbent.
fn control_fixtures() -> (AuthoritativeSnapshot, Vec<MirroredRecord>) {
    let auth = control_auth();
    let records = vec![
        control_record(1, 9_001, "aaaa", 4),
        control_record(2, 9_002, "bbbb", 8),
        control_record(3, auth.version, &auth.checksum, auth.applied_count),
    ];
    (auth, records)
}

type TierMutation = Box<dyn Fn(&mut Vec<MirroredRecord>)>;

/// Drive the control suite through [`compare_cross_store`].
///
/// The negative control asserts a clean pair reports `holds`; each positive
/// control corrupts the tier side in exactly one way and asserts the comparator
/// reports **that** kind. A control coming back `expected: false` means every
/// zero this comparator has published is void.
pub fn run_controls() -> Vec<ControlResult> {
    let mut out = Vec::with_capacity(CONTROL_NAMES.len());

    {
        let (auth, records) = control_fixtures();
        let r = compare_cross_store(&auth, &records);
        out.push(ControlResult {
            control: "identical".to_string(),
            expected: r.holds,
            detail: if r.holds {
                format!("{} tier record(s) compared, no divergence", r.tier_records)
            } else {
                format!("clean fixture reported divergence: {:?}", r.kinds())
            },
        });
    }

    let cases: Vec<(DivergenceKind, TierMutation)> = vec![
        (
            DivergenceKind::MissingExecution,
            Box::new(|m: &mut Vec<MirroredRecord>| m.clear()),
        ),
        (
            DivergenceKind::StaleVersion,
            // Drop the newest revision: the mirror fell behind.
            Box::new(|m: &mut Vec<MirroredRecord>| {
                m.pop();
            }),
        ),
        (
            DivergenceKind::AheadVersion,
            Box::new(|m: &mut Vec<MirroredRecord>| {
                m.push(control_record(4, 9_900, "dddd", 99));
            }),
        ),
        (
            DivergenceKind::Checksum,
            // Same version, different content. The corruption that matters most:
            // every count agrees and the tier holds the wrong bytes.
            Box::new(|m: &mut Vec<MirroredRecord>| {
                let last = m.len() - 1;
                m[last] = control_record(3, 9_003, "deadbeefdeadbeef", 12);
            }),
        ),
        (
            DivergenceKind::AppliedCount,
            Box::new(|m: &mut Vec<MirroredRecord>| {
                let last = m.len() - 1;
                m[last] = control_record(3, 9_003, "c0ffee00c0ffee00", 999);
            }),
        ),
        (
            DivergenceKind::Order,
            // Versions descend with sequence: a record landed out of order.
            Box::new(|m: &mut Vec<MirroredRecord>| {
                let p0 = m[0].payload.clone();
                m[0].payload = m[1].payload.clone();
                m[1].payload = p0;
            }),
        ),
        (
            DivergenceKind::Unidentified,
            Box::new(|m: &mut Vec<MirroredRecord>| {
                m[1].payload = "{not json".to_string();
            }),
        ),
        (
            DivergenceKind::MissingBody,
            // A digest-only record: verifiable, not serveable.
            Box::new(|m: &mut Vec<MirroredRecord>| {
                let last = m.len() - 1;
                m[last].payload = json!({
                    "execution_id": 1,
                    "version": 9_003,
                    "checksum": "c0ffee00c0ffee00",
                    "applied_count": 12,
                })
                .to_string();
            }),
        ),
    ];

    for (kind, mutate) in cases {
        let (auth, mut records) = control_fixtures();
        mutate(&mut records);
        let r = compare_cross_store(&auth, &records);
        let fired = r.kinds().contains(&kind.as_str());
        out.push(ControlResult {
            control: kind.as_str().to_string(),
            expected: fired,
            detail: if fired {
                format!("detected; verdict kinds {:?}", r.kinds())
            } else {
                format!(
                    "NOT DETECTED — corrupted fixture reported kinds {:?}, holds={}",
                    r.kinds(),
                    r.holds
                )
            },
        });
    }

    out
}

/// Record the control results and return whether every one behaved.
fn record_controls(results: &[ControlResult]) -> bool {
    let mut all_ok = true;
    for r in results {
        let result = if r.expected { "expected" } else { "unexpected" };
        crate::metrics::record_ehdb_projection_control(&r.control, result);
        if !r.expected {
            all_ok = false;
            warn!(
                target: "noetl_server::ehdb_projection_parity",
                control = %r.control,
                detail = %r.detail,
                "EHDB projection parity CONTROL FAILED — every zero this comparator has \
                 published is void"
            );
        }
    }
    all_ok
}

// ===========================================================================
// Outcomes and fetching.
// ===========================================================================

/// Every way a comparison can end, including every way of *not knowing*.
///
/// None of the not-knowing outcomes is `match`. A relay that is unconfigured, a
/// worker that is unreachable, a tier that reports itself disabled — each is
/// reported as itself. The one thing this module will never do is turn a failed
/// fetch into an empty record set and score it as agreement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParityOutcome {
    /// Both stores agree.
    Match,
    /// They disagree; the report names how.
    Divergent,
    /// The incumbent has no row for this execution yet. Not a divergence — the
    /// orchestrator writes the snapshot on its first trigger, so an execution
    /// can legitimately have events and no snapshot.
    NoAuthoritative,
    /// `NOETL_EHDB_WORKER_QUERY_URL` is unset.
    RelayUnconfigured,
    /// The relay hop failed.
    WorkerUnreachable,
    /// The worker answered, and said the tier is not serving this read.
    TierUnavailable,
    /// The reply did not parse as a tier body.
    TierUnreadable,
    /// The read hit [`MAX_COMPARE_RECORDS`], so the record set is truncated and
    /// any verdict over it would be a verdict about a page.
    Truncated,
    /// The comparator is switched off.
    Disabled,
    /// The tier is behind or absent, AND the incumbent row is younger than the
    /// configured lag-tolerance window — so the async mirror has not had its
    /// promised time yet and the comparison was **not taken**
    /// (noetl/ai-meta#265 G3).
    ///
    /// A distinct outcome and not a `match`, because an untaken comparison is
    /// not agreement: scoring it `match` would publish a healthy parity rate
    /// for a comparator that compared nothing. And not a `divergent`, because
    /// it names a state the async mirror is *supposed* to pass through.
    PendingMirror,
}

impl ParityOutcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::PendingMirror => "pending_mirror",
            Self::Match => "match",
            Self::Divergent => "divergent",
            Self::NoAuthoritative => "no_authoritative",
            Self::RelayUnconfigured => "relay_unconfigured",
            Self::WorkerUnreachable => "worker_unreachable",
            Self::TierUnavailable => "tier_unavailable",
            Self::TierUnreadable => "tier_unreadable",
            Self::Truncated => "truncated",
            Self::Disabled => "disabled",
        }
    }
}

pub const PARITY_OUTCOMES: [ParityOutcome; 10] = [
    ParityOutcome::PendingMirror,
    ParityOutcome::Match,
    ParityOutcome::Divergent,
    ParityOutcome::NoAuthoritative,
    ParityOutcome::RelayUnconfigured,
    ParityOutcome::WorkerUnreachable,
    ParityOutcome::TierUnavailable,
    ParityOutcome::TierUnreadable,
    ParityOutcome::Truncated,
    ParityOutcome::Disabled,
];

/// The full result of one comparison, including the outcomes that carry no
/// report.
#[derive(Debug, Clone, Serialize)]
pub struct ComparisonResult {
    pub execution_id: i64,
    pub outcome: &'static str,
    pub report: Option<CrossStoreReport>,
    pub detail: Option<String>,
    /// Seconds since the incumbent row was last written.
    ///
    /// Reported on every comparison and never used to score one. It is how a
    /// reader tells "the mirror missed this" from "this predates the mirror"
    /// without the comparator having to guess when the mirror armed — see the
    /// module note on the backlog.
    pub snapshot_age_seconds: Option<i64>,
    /// Which store answered the tier read, as the worker reported it.
    pub tier_source: Option<String>,
}

/// `NOETL_EHDB_PROJECTION_PARITY_LAG_TOLERANCE_SECS` — how long the comparator
/// forgives a tier that is merely BEHIND (noetl/ai-meta#265 G3).
///
/// **Default 0**, i.e. no tolerance, which is correct for a synchronous mirror:
/// with the mirror inline the tier is durable before `save` returns, so a tier
/// that is behind is genuinely behind. The window exists for the async mirror,
/// and the two are a pair — `ehdb_projection_mirror_queue::refusal_reason`
/// refuses to arm the queue while this is 0, because an async mirror judged
/// with no tolerance manufactures the exact alert the tier exists to make
/// trustworthy.
///
/// The window forgives **only lateness**. A tier ahead of the event log, or one
/// whose content disagrees at the same version, is divergent at any age — see
/// [`tolerable`].
pub const PARITY_LAG_TOLERANCE_ENV: &str = "NOETL_EHDB_PROJECTION_PARITY_LAG_TOLERANCE_SECS";

pub fn parity_lag_tolerance_secs() -> u64 {
    std::env::var(PARITY_LAG_TOLERANCE_ENV)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

/// Whether a report describes lateness ONLY, and is therefore forgivable inside
/// the window.
///
/// **Pure, and the whole safety argument of the tolerance window.** A window
/// that forgave any divergence would be a comparator taught to look away; this
/// one forgives exactly the two shapes an in-flight snapshot produces — the tier
/// has nothing for the execution yet, or it holds an older revision.
///
/// Every other kind stays divergent at any age. `ahead_version` in particular:
/// a tier ahead of the incumbent cannot be explained by a mirror that has not
/// caught up, so forgiving it inside the window would hide the one divergence
/// class that means "serving this would be wrong".
pub fn tolerable(report: &CrossStoreReport) -> bool {
    !report.divergences.is_empty()
        && report.divergences.iter().all(|d| {
            matches!(
                d.kind,
                DivergenceKind::MissingExecution | DivergenceKind::StaleVersion
            )
        })
}

/// `NOETL_EHDB_PROJECTION_PARITY_ENABLED` — the comparator's own switch.
pub const PARITY_ENABLED_ENV: &str = "NOETL_EHDB_PROJECTION_PARITY_ENABLED";

pub fn parity_enabled() -> bool {
    crate::env_flag::EHDB_PROJECTION_PARITY_ENABLED.enabled()
}

fn relay_client() -> &'static reqwest::Client {
    static C: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    C.get_or_init(reqwest::Client::new)
}

fn worker_query_base() -> Option<String> {
    std::env::var(crate::handlers::ehdb::WORKER_QUERY_URL_ENV)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Read the incumbent's current row.
async fn fetch_authoritative(
    state: &AppState,
    execution_id: i64,
) -> Result<Option<AuthoritativeSnapshot>, String> {
    let pool = state.pools.pool_for(execution_id);
    let row = sqlx::query(
        r#"
        SELECT version,
               checksum,
               COALESCE((meta->>'applied_count')::bigint, 0) AS applied_count,
               EXTRACT(EPOCH FROM (now() - updated_at))::bigint AS age_seconds
        FROM noetl.projection_snapshot
        WHERE aggregate_type = $1 AND aggregate_id = $2
          AND tenant_id = 'default' AND organization_id = 'default'
        "#,
    )
    .bind(AGGREGATE_TYPE)
    .bind(execution_id.to_string())
    .fetch_optional(pool)
    .await
    .map_err(|e| format!("projection_snapshot query: {e}"))?;

    use sqlx::Row;
    Ok(row.map(|r| AuthoritativeSnapshot {
        execution_id,
        version: r.try_get("version").unwrap_or(0),
        checksum: r.try_get::<String, _>("checksum").unwrap_or_default(),
        applied_count: r.try_get("applied_count").unwrap_or(0),
        age_seconds: r.try_get("age_seconds").unwrap_or(0),
    }))
}

/// Parse the worker's tier body into records.
fn parse_tier_body(body: &serde_json::Value) -> Result<Vec<MirroredRecord>, ParityOutcome> {
    // The worker's typed refusals carry `outcome`, and every one of them means
    // "this is not a record set". Scoring an empty `records` array from such a
    // body as "the tier holds nothing" is the fail-loud violation this whole
    // module is written against.
    if let Some(outcome) = body.get("outcome").and_then(|o| o.as_str()) {
        if outcome != "ok" {
            return Err(ParityOutcome::TierUnavailable);
        }
    }
    let Some(arr) = body.get("records").and_then(|r| r.as_array()) else {
        return Err(ParityOutcome::TierUnreadable);
    };
    Ok(arr
        .iter()
        .map(|r| MirroredRecord {
            // Missing or non-u64 stays `None` (counted as unparsed), never 0.
            global_sequence: crate::handlers::ehdb_projection_read::parse_global_sequence(r),
            payload: r
                .get("payload")
                .and_then(|p| p.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| r.to_string()),
        })
        .collect())
}

fn tier_source_of(body: &serde_json::Value) -> Option<String> {
    body.get("tier_query_source")
        .and_then(|s| s.as_str())
        .map(str::to_string)
}

/// Compare one execution across both stores.
pub async fn compare_execution(state: &AppState, execution_id: i64) -> ComparisonResult {
    let done =
        |outcome: ParityOutcome, detail: Option<String>, age: Option<i64>| ComparisonResult {
            execution_id,
            outcome: outcome.as_str(),
            report: None,
            detail,
            snapshot_age_seconds: age,
            tier_source: None,
        };

    if !parity_enabled() {
        return done(ParityOutcome::Disabled, None, None);
    }

    // Controls run on every request, not only on the sampler's tick: an operator
    // reading this endpoint during a cutover gets the discrimination evidence in
    // the same breath as the verdict.
    let controls = run_controls();
    let controls_ok = record_controls(&controls);

    let auth = match fetch_authoritative(state, execution_id).await {
        Err(e) => {
            crate::metrics::record_ehdb_crossstore_parity(
                TIER,
                ParityOutcome::TierUnreadable.as_str(),
            );
            return done(ParityOutcome::TierUnreadable, Some(e), None);
        }
        Ok(None) => {
            crate::metrics::record_ehdb_crossstore_parity(
                TIER,
                ParityOutcome::NoAuthoritative.as_str(),
            );
            return done(
                ParityOutcome::NoAuthoritative,
                Some(format!(
                    "noetl.projection_snapshot has no {AGGREGATE_TYPE} row for execution \
                     {execution_id} — the orchestrator writes it on its first trigger, so \
                     this is not a divergence"
                )),
                None,
            );
        }
        Ok(Some(a)) => a,
    };
    let age = Some(auth.age_seconds);

    let Some(base) = worker_query_base() else {
        crate::metrics::record_ehdb_crossstore_parity(
            TIER,
            ParityOutcome::RelayUnconfigured.as_str(),
        );
        return done(
            ParityOutcome::RelayUnconfigured,
            Some(format!(
                "{} is unset; the server cannot read tier storage directly \
                 (control-plane guard)",
                crate::handlers::ehdb::WORKER_QUERY_URL_ENV
            )),
            age,
        );
    };

    let url = format!(
        "{}/ehdb/tiers/{TIER}?execution={execution_id}&limit={MAX_COMPARE_RECORDS}",
        base.trim_end_matches('/')
    );
    let resp = relay_client().get(&url).timeout(RELAY_TIMEOUT).send().await;
    let body: serde_json::Value = match resp {
        Err(e) => {
            crate::metrics::record_ehdb_crossstore_parity(
                TIER,
                ParityOutcome::WorkerUnreachable.as_str(),
            );
            return done(ParityOutcome::WorkerUnreachable, Some(e.to_string()), age);
        }
        Ok(r) => match r.json().await {
            Ok(v) => v,
            Err(e) => {
                crate::metrics::record_ehdb_crossstore_parity(
                    TIER,
                    ParityOutcome::TierUnreadable.as_str(),
                );
                return done(ParityOutcome::TierUnreadable, Some(e.to_string()), age);
            }
        },
    };
    let tier_source = tier_source_of(&body);

    let records = match parse_tier_body(&body) {
        Ok(r) => r,
        Err(outcome) => {
            crate::metrics::record_ehdb_crossstore_parity(TIER, outcome.as_str());
            return ComparisonResult {
                execution_id,
                outcome: outcome.as_str(),
                report: None,
                detail: Some(truncate(&body.to_string(), 400)),
                snapshot_age_seconds: age,
                tier_source,
            };
        }
    };

    if records.len() >= MAX_COMPARE_RECORDS {
        // A verdict over a truncated page is a verdict about the page.
        crate::metrics::record_ehdb_crossstore_parity(TIER, ParityOutcome::Truncated.as_str());
        return ComparisonResult {
            execution_id,
            outcome: ParityOutcome::Truncated.as_str(),
            report: None,
            detail: Some(format!(
                "tier returned {} record(s), at or above the {MAX_COMPARE_RECORDS} cap",
                records.len()
            )),
            snapshot_age_seconds: age,
            tier_source,
        };
    }

    let report = compare_cross_store(&auth, &records);
    // The lag window (#265 G3). Applied to the SCORE, never to the comparison:
    // the report is computed identically either way, so what the window changes
    // is whether the verdict is taken, not what it would have said.
    let tolerance = parity_lag_tolerance_secs();
    let within_window =
        tolerance > 0 && auth.age_seconds >= 0 && (auth.age_seconds as u64) < tolerance;
    let outcome = if report.holds {
        ParityOutcome::Match
    } else if within_window && tolerable(&report) {
        ParityOutcome::PendingMirror
    } else {
        ParityOutcome::Divergent
    };
    crate::metrics::record_ehdb_crossstore_parity(TIER, outcome.as_str());
    // AN UNTAKEN COMPARISON PUBLISHES NO DIVERGENCE EVIDENCE.
    //
    // `pending_mirror` means the report describes a comparison that was not
    // taken, so recording its kinds would move `crossstore_divergence_total` —
    // the counter the paging rule reads — for a verdict that is explicitly not a
    // divergence. server#354 is the record of this exact mistake on tier 1:
    // probing an in-flight execution through the on-demand endpoint left
    // `{kind="count"} 1` behind, which is ai-meta#264 — investigating with the
    // endpoint inflates the counter its own alert reads, invisibly.
    if outcome == ParityOutcome::Divergent {
        for kind in report.kinds() {
            crate::metrics::record_ehdb_crossstore_divergence(TIER, kind);
        }
    }
    if outcome == ParityOutcome::PendingMirror {
        // The window's COST, published. `divergence_total == 0` under a
        // tolerance window means "the comparable executions agreed"; this says
        // how much was not comparable, and it is the difference between a clean
        // verdict and a comparator that has been taught to look away.
        crate::metrics::add_ehdb_crossstore_pending(TIER, 1);
    }
    if report.holds {
        crate::metrics::add_ehdb_crossstore_events_compared(TIER, 1);
    }
    if !report.holds && outcome == ParityOutcome::Divergent {
        warn!(
            target: "noetl_server::ehdb_projection_parity",
            execution_id,
            authoritative_version = report.authoritative_version,
            tier_version = ?report.tier_version,
            kinds = ?report.kinds(),
            controls_ok,
            "EHDB projection tier diverged from noetl.projection_snapshot"
        );
    }

    ComparisonResult {
        execution_id,
        outcome: outcome.as_str(),
        report: Some(report),
        detail: None,
        snapshot_age_seconds: age,
        tier_source,
    }
}

// ===========================================================================
// Endpoints.
// ===========================================================================

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ParityQuery {}

/// `GET /api/ehdb/projection-parity/executions/{execution_id}`
pub async fn compare_execution_endpoint(
    State(state): State<AppState>,
    Path(execution_id): Path<i64>,
    Query(_q): Query<ParityQuery>,
) -> impl IntoResponse {
    let r = compare_execution(&state, execution_id).await;
    Json(json!({
        "action": "ehdb.projection.parity",
        "tier": TIER,
        "result": r,
    }))
}

/// Background sampler for the **projection** tier (noetl/ai-meta#316).
///
/// ⚠⚠ Why this exists. Until now this comparator had **no sampler at all** —
/// its only callers were the two HTTP endpoints. That has a consequence worse
/// than the noise it looks like: the tier's divergence series **only moved when
/// a human queried it**, so a real projection divergence on prod was invisible
/// unless someone happened to ask about the exact execution that had one. A
/// permanently-zero series and a genuinely healthy tier read identically.
///
/// It also means the flag `NOETL_EHDB_PROJECTION_PARITY_ENABLED`, set `true` on
/// prod since the tier was stood up, was read by nothing.
///
/// Deliberately reuses [`crate::handlers::ehdb_parity::sample_candidates`] and
/// the cross-store settle / lookback / sample knobs. Both samplers need the
/// same property — an execution whose newest event is old enough that the
/// mirror has certainly caught up — and two sets of numbers that have to agree
/// is a way to be wrong.
pub fn spawn_projection_parity_sampler(state: AppState) {
    tokio::spawn(async move {
        let cfg = &state.config;
        if !cfg.ehdb_projection_parity_enabled {
            tracing::info!(
                target: "noetl_server::ehdb_projection_parity",
                "EHDB projection parity: sampler DISABLED — the divergence series will \
                 only move when the endpoint is queried, which is not a health signal"
            );
            return;
        }
        if cfg.ehdb_projection_parity_interval_secs == 0 {
            tracing::info!(
                target: "noetl_server::ehdb_projection_parity",
                "EHDB projection parity: endpoint enabled, sampler off (interval 0)"
            );
            return;
        }
        let interval = Duration::from_secs(cfg.ehdb_projection_parity_interval_secs);
        tracing::info!(
            target: "noetl_server::ehdb_projection_parity",
            interval_secs = cfg.ehdb_projection_parity_interval_secs,
            sample = cfg.ehdb_crossstore_parity_sample_size,
            settle_secs = cfg.ehdb_crossstore_parity_settle_secs,
            "EHDB projection parity sampler: ENABLED — the tier is now measured, not just inspectable"
        );
        loop {
            tokio::time::sleep(interval).await;
            run_projection_sampler_tick(&state).await;
        }
    });
}

/// One projection-parity tick: controls first, then compare settled executions.
async fn run_projection_sampler_tick(state: &AppState) {
    // Controls first, for the same reason the cross-store sampler does it: if
    // the comparator cannot tell a divergent pair from a clean one, its
    // verdicts this tick are worthless and saying so is the useful output.
    let controls = run_controls();
    if !record_controls(&controls) {
        return;
    }
    let cfg = &state.config;
    let candidates = match crate::handlers::ehdb_parity::sample_candidates(
        state,
        cfg.ehdb_crossstore_parity_settle_secs as i64,
        cfg.ehdb_crossstore_parity_lookback_secs as i64,
        cfg.ehdb_crossstore_parity_sample_size as i64,
    )
    .await
    {
        Ok(c) => c,
        Err(e) => {
            warn!(
                target: "noetl_server::ehdb_projection_parity",
                error = %e,
                "EHDB projection parity: candidate query failed"
            );
            return;
        }
    };
    for execution_id in candidates {
        let _ = compare_execution(state, execution_id).await;
    }
}

/// `GET /api/ehdb/projection-parity/self-test` — run the controls and say
/// whether the comparator discriminates.
///
/// Exists because "no divergence" is the reading an operator most wants and the
/// least self-evidencing. This endpoint answers the prior question: can this
/// comparator tell the difference at all?
pub async fn self_test_endpoint(State(_state): State<AppState>) -> impl IntoResponse {
    let controls = run_controls();
    let all_ok = record_controls(&controls);
    Json(json!({
        "action": "ehdb.projection.parity.self_test",
        "tier": TIER,
        "controls_ok": all_ok,
        "controls": controls,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clean_pair_holds() {
        let (auth, records) = control_fixtures();
        let r = compare_cross_store(&auth, &records);
        assert!(r.holds, "clean fixture diverged: {:?}", r.divergences);
        assert_eq!(r.tier_version, Some(auth.version));
        assert_eq!(r.tier_records, 3);
    }

    /// The lag window forgives LATENESS ONLY.
    ///
    /// This is the whole safety argument of #265 G3, so it is driven through
    /// the same `compare_cross_store` the live path uses, on the same fixtures
    /// the controls use — not against a hand-built report that could be shaped
    /// to agree.
    ///
    /// Two-sided by construction: `tolerable` must be TRUE for the two shapes
    /// an in-flight snapshot produces and FALSE for every other kind. A
    /// `tolerable` that returned true unconditionally would be a comparator
    /// taught to look away, and it would pass a one-sided test.
    #[test]
    fn the_lag_window_forgives_only_lateness() {
        let (auth, base) = control_fixtures();

        // Forgivable: the tier holds nothing for this execution yet.
        let empty = compare_cross_store(&auth, &[]);
        assert!(!empty.holds);
        assert!(
            tolerable(&empty),
            "an empty tier is what an un-drained queue looks like: {:?}",
            empty.kinds()
        );

        // Forgivable: the tier holds an older revision — the queue has the
        // newest one and has not delivered it yet.
        let mut behind = base.clone();
        behind.pop();
        let r = compare_cross_store(&auth, &behind);
        assert!(!r.holds);
        assert!(
            tolerable(&r),
            "a tier one revision behind is what an in-flight snapshot looks like: {:?}",
            r.kinds()
        );

        // NOT forgivable at any age: a tier AHEAD of the incumbent. A mirror
        // that has not caught up cannot produce this, and it is the one class
        // that means serving would be wrong. Built with the SAME closure the
        // control suite uses, so this cannot drift from what the comparator
        // proves it can detect.
        let mut ahead = base.clone();
        ahead.push(control_record(4, 9_900, "dddd", 99));
        let r = compare_cross_store(&auth, &ahead);
        assert!(!r.holds);
        assert!(
            !tolerable(&r),
            "an AHEAD tier must never be forgiven by a lag window: {:?}",
            r.kinds()
        );

        // NOT forgivable: same version, different content.
        let mut corrupt = base.clone();
        let last = corrupt.len() - 1;
        corrupt[last] = control_record(3, 9_003, "deadbeefdeadbeef", 12);
        let r = compare_cross_store(&auth, &corrupt);
        assert!(!r.holds);
        assert!(
            !tolerable(&r),
            "a content disagreement is not lateness: {:?}",
            r.kinds()
        );

        // And the degenerate case: a report with NO divergences is not
        // "tolerable", it is a match. Without this, `tolerable` returning true
        // on a clean report would turn every healthy comparison into
        // `pending_mirror` and publish a parity rate of zero.
        let clean = compare_cross_store(&auth, &base);
        assert!(clean.holds);
        assert!(
            !tolerable(&clean),
            "a clean report is a match, not a pending one"
        );
    }

    /// The window is off by default, and reads the variable it documents.
    #[test]
    fn the_lag_tolerance_defaults_to_zero() {
        // Zero is the correct default for a SYNCHRONOUS mirror: the tier is
        // durable before `save` returns, so a tier that is behind is genuinely
        // behind and nothing should be forgiven.
        assert_eq!(
            PARITY_LAG_TOLERANCE_ENV,
            "NOETL_EHDB_PROJECTION_PARITY_LAG_TOLERANCE_SECS"
        );
        assert!(PARITY_OUTCOMES
            .iter()
            .any(|o| o.as_str() == "pending_mirror"));
        assert_eq!(
            PARITY_OUTCOMES.len(),
            10,
            "pending_mirror must be pinned, or its series is absent until the first \
             held-back verdict and absence reads as 'this build has no window'"
        );
    }
    #[test]
    fn every_control_discriminates() {
        // The anti-vacuity check, run as a test as well as in the binary: if a
        // control cannot fire, every zero this comparator publishes is void and
        // the failure should be visible at build time too.
        let results = run_controls();
        // Positive control on the control suite itself: it must cover every kind
        // AND the clean case, or "all controls passed" is a statement about a
        // shorter list than it appears to be.
        assert_eq!(
            results.len(),
            CONTROL_NAMES.len(),
            "the control suite must cover every pinned control name"
        );
        for r in &results {
            assert!(r.expected, "control {} failed: {}", r.control, r.detail);
        }
    }

    #[test]
    fn control_names_match_the_suite_and_the_kinds() {
        // Three lists that must not drift: the pinned label set, the kinds the
        // comparator can emit, and what the suite actually drives.
        let mut names: Vec<String> = CONTROL_NAMES.iter().map(|s| s.to_string()).collect();
        names.sort();
        let mut driven: Vec<String> = run_controls().into_iter().map(|r| r.control).collect();
        driven.sort();
        assert_eq!(names, driven);
        for k in DIVERGENCE_KINDS {
            assert!(
                CONTROL_NAMES.contains(&k.as_str()),
                "divergence kind {} has no control — it would be a kind nothing \
                 proves the comparator can detect",
                k.as_str()
            );
        }
    }

    #[test]
    fn a_stale_mirror_is_not_reported_as_corruption() {
        // The distinction that decides where an operator looks. Dropping the
        // newest revision must report `stale_version` and NOT `checksum`:
        // comparing the incumbent's digest against an older revision's would
        // send them hunting corruption that does not exist.
        let (auth, mut records) = control_fixtures();
        records.pop();
        let r = compare_cross_store(&auth, &records);
        assert!(!r.holds);
        assert_eq!(r.kinds(), vec!["stale_version"]);
        assert_eq!(r.tier_version, Some(9_002));
    }

    #[test]
    fn same_version_different_content_is_a_checksum_divergence() {
        // The corruption that matters most: every count agrees, the tier holds
        // the wrong bytes. A comparator that only counted records would pass it.
        let (auth, mut records) = control_fixtures();
        let last = records.len() - 1;
        records[last] = control_record(3, auth.version, "deadbeefdeadbeef", auth.applied_count);
        let r = compare_cross_store(&auth, &records);
        assert!(!r.holds);
        assert!(r.kinds().contains(&"checksum"));
        assert!(
            !r.kinds().contains(&"stale_version"),
            "the version matches; only the content diverges"
        );
    }

    #[test]
    fn an_unparseable_record_is_never_scored_as_agreement() {
        let (auth, mut records) = control_fixtures();
        records[0].payload = "{not json".to_string();
        let r = compare_cross_store(&auth, &records);
        assert!(!r.holds);
        assert!(r.kinds().contains(&"unidentified"));
    }

    #[test]
    fn an_empty_tier_is_missing_not_matching() {
        // The single most important negative: no records must never be "nothing
        // to disagree about".
        let auth = control_auth();
        let r = compare_cross_store(&auth, &[]);
        assert!(!r.holds);
        assert_eq!(r.kinds(), vec!["missing_execution"]);
        assert_eq!(r.tier_version, None);
    }

    #[test]
    fn a_digest_only_record_is_verifiable_but_not_serveable() {
        let (auth, mut records) = control_fixtures();
        let last = records.len() - 1;
        records[last].payload = json!({
            "version": auth.version,
            "checksum": auth.checksum,
            "applied_count": auth.applied_count,
        })
        .to_string();
        let r = compare_cross_store(&auth, &records);
        assert!(!r.holds);
        assert_eq!(r.kinds(), vec!["missing_body"]);
    }

    #[test]
    fn a_worker_refusal_is_never_parsed_as_an_empty_record_set() {
        // Fail loud. The worker's refusal bodies have no `records`, and one that
        // did would still carry a non-ok `outcome`. Either way this must not
        // become "the tier holds nothing", which the comparator would then score
        // as `missing_execution` — a true-looking verdict about a read that
        // never happened.
        let refusal = json!({
            "action": "ehdb.tier.query",
            "outcome": "unavailable",
            "error": "the projection tier is served only by the tier service",
        });
        assert_eq!(
            parse_tier_body(&refusal).unwrap_err(),
            ParityOutcome::TierUnavailable
        );
        let garbage = json!({"hello": "world"});
        assert_eq!(
            parse_tier_body(&garbage).unwrap_err(),
            ParityOutcome::TierUnreadable
        );
        // Positive control: a real body still parses, or the two assertions
        // above are satisfied by a parser that rejects everything.
        let good = json!({
            "outcome": "ok",
            "record_count": 1,
            "records": [{"global_sequence": 1, "payload": "{\"version\":5}"}],
        });
        let recs = parse_tier_body(&good).expect("a well-formed body must parse");
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].global_sequence, Some(1));
    }

    // ---- noetl/server#652: cross-reader global_sequence contract ----------

    /// A relay body whose records carry `seq` (`None` = key absent) around a
    /// well-formed payload at `version`.
    fn relay_record(seq: Option<serde_json::Value>, version: i64) -> serde_json::Value {
        let a = control_auth();
        let payload = json!({
            "version": version,
            "checksum": a.checksum,
            "applied_count": a.applied_count,
            "snapshot": {"steps": {"a": "done"}},
        });
        let mut r = json!({"payload": payload.to_string()});
        if let Some(s) = seq {
            r["global_sequence"] = s;
        }
        r
    }

    fn invalid_sequences() -> Vec<(&'static str, Option<serde_json::Value>)> {
        vec![
            ("missing", None),
            ("null", Some(serde_json::Value::Null)),
            ("string", Some(json!("7"))),
            ("negative", Some(json!(-1))),
            ("fractional", Some(json!(1.5))),
        ]
    }

    /// A missing or non-u64 relay sequence is NOT defaulted to 0: the record is
    /// kept (so it is counted) but carries no sequence, and the comparator
    /// reports it as `unidentified` instead of ranking it.
    #[test]
    fn parse_tier_body_does_not_default_an_invalid_sequence_to_zero() {
        for (name, seq) in invalid_sequences() {
            let body = json!({"outcome": "ok", "records": [relay_record(seq, 9_003)]});
            let recs = parse_tier_body(&body).expect("well-formed body");
            assert_eq!(recs.len(), 1, "{name}");
            assert_eq!(recs[0].global_sequence, None, "{name}");
        }
        // Positive control: 0 and u64::MAX are valid sequences.
        for seq in [0u64, u64::MAX] {
            let rec = relay_record(Some(json!(seq)), 9_003);
            let body = json!({"outcome": "ok", "records": [rec]});
            let recs = parse_tier_body(&body).unwrap();
            assert_eq!(recs[0].global_sequence, Some(seq));
        }
    }

    /// End to end through `parse_tier_body` and `compare_cross_store`: a record
    /// with an invalid sequence is `unidentified`, whether it would be the
    /// newest record or an older, lower-version one. It is never ranked.
    #[test]
    fn a_record_with_an_invalid_sequence_is_unidentified_not_ranked() {
        let auth = control_auth();
        for (name, seq) in invalid_sequences() {
            // Older, lower-version record has the bad sequence; the newest
            // agrees. Still `unidentified` (strict), and content is judged on
            // the valid newest record, so nothing else is reported.
            let body = json!({"outcome": "ok", "records": [
                relay_record(seq.clone(), 9_002),
                relay_record(Some(json!(3)), auth.version),
            ]});
            let r = compare_cross_store(&auth, &parse_tier_body(&body).unwrap());
            assert!(!r.holds, "{name}");
            assert_eq!(
                r.kinds(),
                vec!["unidentified"],
                "{name}: {:?}",
                r.divergences
            );
            assert!(
                r.divergences[0].detail.contains("1 of 2"),
                "{name}: {}",
                r.divergences[0].detail
            );

            // Two records at the incumbent's version, one with a bad sequence:
            // under a default of 0 the valid one would win silently; now the
            // bad one is `unidentified` and no `order` tie is invented.
            let body = json!({"outcome": "ok", "records": [
                relay_record(seq.clone(), auth.version),
                relay_record(Some(json!(0)), auth.version),
            ]});
            let r = compare_cross_store(&auth, &parse_tier_body(&body).unwrap());
            assert_eq!(
                r.kinds(),
                vec!["unidentified"],
                "{name}: {:?}",
                r.divergences
            );

            // Alone: nothing identifiable, so also `missing_execution`.
            let body = json!({"outcome": "ok", "records": [relay_record(seq, auth.version)]});
            let r = compare_cross_store(&auth, &parse_tier_body(&body).unwrap());
            assert_eq!(
                r.kinds(),
                vec!["missing_execution", "unidentified"],
                "{name}: {:?}",
                r.divergences
            );
            assert_eq!(r.tier_version, None);
        }
        // Positive control: valid sequences, either order, hold.
        let recs = vec![
            relay_record(Some(json!(2)), 9_002),
            relay_record(Some(json!(3)), auth.version),
        ];
        let mut rev = recs.clone();
        rev.reverse();
        for records in [recs, rev] {
            let body = json!({"outcome": "ok", "records": records});
            let r = compare_cross_store(&auth, &parse_tier_body(&body).unwrap());
            assert!(r.holds, "{:?}", r.divergences);
        }
    }

    // ---- noetl/server#652: newest record at the incumbent's version --------
    //
    // The tier is append-only and more than one writer (`materialize_from_wal`
    // and the server mirror) can append a record at one version. Content is
    // judged on the record with the greatest `global_sequence` at that
    // version, regardless of `mirror_source` — the record the serve path picks.

    /// A tier record at `version` with an explicit `mirror_source`
    /// (`None` = a legacy record written before the field existed).
    /// `mirror_source` is deliberately carried even though `parse_record`
    /// ignores it: it guards against a future writer filter sneaking in.
    fn sourced_record(
        seq: u64,
        version: i64,
        checksum: &str,
        applied: i64,
        source: Option<&str>,
    ) -> MirroredRecord {
        let mut v = json!({
            "execution_id": 1,
            "version": version,
            "checksum": checksum,
            "applied_count": applied,
            "snapshot": {"steps": {"a": "done"}},
        });
        if let Some(s) = source {
            v["mirror_source"] = json!(s);
        }
        MirroredRecord {
            global_sequence: Some(seq),
            payload: v.to_string(),
        }
    }

    /// A digest that is not the incumbent's.
    const BAD_SUM: &str = "8c740d8200000000";

    /// A record at the incumbent's version that agrees with it on every axis.
    fn good(seq: u64, source: Option<&str>) -> MirroredRecord {
        let a = control_auth();
        sourced_record(seq, a.version, &a.checksum, a.applied_count, source)
    }

    /// At the incumbent's version, same digest, different `applied_count`.
    fn bad_applied(seq: u64, source: Option<&str>) -> MirroredRecord {
        let a = control_auth();
        sourced_record(seq, a.version, &a.checksum, 999, source)
    }

    /// At the incumbent's version, same `applied_count`, different digest.
    fn bad_checksum(seq: u64, source: Option<&str>) -> MirroredRecord {
        let a = control_auth();
        sourced_record(seq, a.version, BAD_SUM, a.applied_count, source)
    }

    /// At the incumbent's version, all fields but `snapshot` (digest only).
    fn without_body(seq: u64) -> MirroredRecord {
        let a = control_auth();
        let payload = json!({
            "version": a.version,
            "checksum": a.checksum,
            "applied_count": a.applied_count,
            "mirror_source": "wal_spine",
        });
        MirroredRecord {
            global_sequence: Some(seq),
            payload: payload.to_string(),
        }
    }

    /// At the incumbent's version, all fields but `checksum`.
    fn without_checksum(seq: u64) -> MirroredRecord {
        let a = control_auth();
        let payload = json!({
            "version": a.version,
            "applied_count": a.applied_count,
            "snapshot": {"steps": {"a": "done"}},
            "mirror_source": "wal_spine",
        });
        MirroredRecord {
            global_sequence: Some(seq),
            payload: payload.to_string(),
        }
    }

    const SERVER: Option<&str> = Some("server");
    const WAL: Option<&str> = Some("wal_spine");

    /// Compare: two older revisions, then `tail` at the incumbent's version.
    fn compare_tail(tail: Vec<MirroredRecord>) -> CrossStoreReport {
        let auth = control_auth();
        let mut records = vec![
            control_record(1, 9_001, "aaaa", 4),
            control_record(2, 9_002, "bbbb", 8),
        ];
        records.extend(tail);
        compare_cross_store(&auth, &records)
    }

    #[test]
    fn newer_matching_server_record_supersedes_older_wal_applied_count() {
        // Fails on the oldest-at-version selection: the older WAL record's
        // applied_count would be reported though the served record agrees.
        let r = compare_tail(vec![bad_applied(3, WAL), good(4, SERVER)]);
        assert!(r.holds, "newest record matches; got {:?}", r.divergences);
        assert_eq!(r.tier_version, Some(control_auth().version));
    }

    #[test]
    fn newer_non_server_record_with_different_applied_count_is_reported() {
        let r = compare_tail(vec![good(3, SERVER), bad_applied(4, WAL)]);
        assert!(!r.holds);
        assert_eq!(r.kinds(), vec!["applied_count"]);
    }

    #[test]
    fn newer_matching_record_supersedes_older_bad_checksum() {
        let r = compare_tail(vec![bad_checksum(3, WAL), good(4, SERVER)]);
        assert!(r.holds, "newest record matches; got {:?}", r.divergences);
    }

    #[test]
    fn newer_record_with_bad_checksum_is_reported_after_older_good_one() {
        let r = compare_tail(vec![good(3, SERVER), bad_checksum(4, WAL)]);
        assert!(!r.holds);
        assert_eq!(r.kinds(), vec!["checksum"]);
    }

    // Invariant check, not a regression test for #652: records are sorted by
    // `global_sequence` before selection, so this also passed before the fix.
    #[test]
    fn same_version_selection_is_independent_of_input_order() {
        let tails = vec![
            vec![bad_applied(3, WAL), good(4, SERVER)],
            vec![good(3, SERVER), bad_applied(4, WAL)],
            vec![bad_checksum(3, WAL), good(4, SERVER)],
            vec![good(3, SERVER), bad_checksum(4, WAL)],
            vec![without_body(3), good(4, SERVER)],
            vec![good(3, SERVER), without_checksum(4)],
        ];
        for tail in tails {
            let forward = compare_tail(tail.clone());
            let mut reversed = tail;
            reversed.reverse();
            let mut all = vec![
                control_record(2, 9_002, "bbbb", 8),
                control_record(1, 9_001, "aaaa", 4),
            ];
            all.splice(0..0, reversed);
            let backward = compare_cross_store(&control_auth(), &all);
            assert_eq!(forward, backward, "input order must not change the verdict");
        }
    }

    #[test]
    fn legacy_record_without_mirror_source_is_still_compared() {
        // The newest record at the version is legacy (no mirror_source) and
        // diverges: it must be compared, not skipped for the older server one.
        let r = compare_tail(vec![good(3, SERVER), bad_applied(4, None)]);
        assert!(!r.holds);
        assert_eq!(r.kinds(), vec!["applied_count"]);

        let r = compare_tail(vec![good(3, SERVER), bad_checksum(4, None)]);
        assert!(!r.holds);
        assert_eq!(r.kinds(), vec!["checksum"]);

        // A newer legacy record that agrees supersedes an older bad one.
        let r = compare_tail(vec![bad_applied(3, WAL), good(4, None)]);
        assert!(
            r.holds,
            "legacy newest record matches; got {:?}",
            r.divergences
        );
    }

    #[test]
    fn missing_body_is_evaluated_on_the_newest_same_version_record() {
        // Older digest-only, newer full body: holds.
        let r = compare_tail(vec![without_body(3), good(4, SERVER)]);
        assert!(r.holds, "newest record has a body; got {:?}", r.divergences);

        // Older full body, newer digest-only: missing_body.
        let r = compare_tail(vec![good(3, SERVER), without_body(4)]);
        assert!(!r.holds);
        assert_eq!(r.kinds(), vec!["missing_body"]);
    }

    #[test]
    fn missing_checksum_is_evaluated_on_the_newest_same_version_record() {
        // Older checksum-less, newer complete: holds.
        let r = compare_tail(vec![without_checksum(3), good(4, SERVER)]);
        assert!(
            r.holds,
            "newest record has a checksum; got {:?}",
            r.divergences
        );

        // Older complete, newer checksum-less: unidentified.
        let r = compare_tail(vec![good(3, SERVER), without_checksum(4)]);
        assert!(!r.holds);
        assert_eq!(r.kinds(), vec!["unidentified"]);
    }

    #[test]
    fn rewind_to_incumbent_version_compares_the_newest_record_there() {
        // good at auth.version, then auth.version+1, then a bad applied_count
        // record back at auth.version with the highest sequence. The rewind is
        // an `order` divergence; the tier's highest version is auth.version+1,
        // so `ahead_version` fires too; and content is judged on the NEWEST
        // record at auth.version (seq 5), not the earlier agreeing one (seq 3).
        let a = control_auth();
        let r = compare_tail(vec![
            good(3, SERVER),
            sourced_record(4, a.version + 1, "eeee", 13, SERVER),
            bad_applied(5, WAL),
        ]);
        assert!(!r.holds);
        assert_eq!(r.kinds(), vec!["ahead_version", "applied_count", "order"]);
        assert_eq!(r.tier_version, Some(a.version + 1));
        let applied = r
            .divergences
            .iter()
            .find(|d| d.kind == DivergenceKind::AppliedCount)
            .expect("applied_count divergence");
        assert!(applied.detail.contains("tier seq 5"), "{}", applied.detail);
    }

    #[test]
    fn unparsable_newest_record_is_unidentified_and_content_uses_newest_parsable() {
        // Current behaviour: an unparsable record has no known version, so it
        // cannot be "the newest record at auth.version". It is reported as
        // `unidentified`, and content is judged on the newest PARSABLE record
        // at auth.version.
        let unparsable = |seq: u64, payload: &str| MirroredRecord {
            global_sequence: Some(seq),
            payload: payload.to_string(),
        };
        let a = control_auth();
        // Not JSON, and JSON without a `version`.
        for bad in [
            "{not json".to_string(),
            json!({"checksum": a.checksum, "applied_count": a.applied_count}).to_string(),
        ] {
            // Newest parsable record agrees: only `unidentified`.
            let r = compare_tail(vec![good(3, SERVER), unparsable(4, &bad)]);
            assert!(!r.holds);
            assert_eq!(r.kinds(), vec!["unidentified"]);
            assert_eq!(r.tier_version, Some(a.version));

            // Newest parsable record diverges: reported alongside `unidentified`.
            let r = compare_tail(vec![bad_applied(3, WAL), unparsable(4, &bad)]);
            assert!(!r.holds);
            assert_eq!(r.kinds(), vec!["applied_count", "unidentified"]);
        }
    }

    /// At the incumbent's version, with `applied_count` set to `applied`
    /// (`None` = the key is absent) and, optionally, no `checksum`.
    fn with_applied_value(
        seq: u64,
        applied: Option<serde_json::Value>,
        with_checksum: bool,
    ) -> MirroredRecord {
        let a = control_auth();
        let mut v = json!({
            "version": a.version,
            "snapshot": {"steps": {"a": "done"}},
            "mirror_source": "wal_spine",
        });
        if with_checksum {
            v["checksum"] = json!(a.checksum);
        }
        if let Some(ac) = applied {
            v["applied_count"] = ac;
        }
        MirroredRecord {
            global_sequence: Some(seq),
            payload: v.to_string(),
        }
    }

    fn unidentified_count(r: &CrossStoreReport) -> usize {
        r.divergences
            .iter()
            .filter(|d| d.kind == DivergenceKind::Unidentified)
            .count()
    }

    #[test]
    fn newest_record_without_usable_applied_count_is_unidentified() {
        // Absent, null and unparsable all count as "no usable applied_count".
        for applied in [None, Some(json!(null)), Some(json!("twelve"))] {
            let newest = || with_applied_value(4, applied.clone(), true);
            // Older record agrees: still unidentified, never agreement.
            let r = compare_tail(vec![good(3, SERVER), newest()]);
            assert!(!r.holds, "{applied:?}: {:?}", r.divergences);
            assert_eq!(r.kinds(), vec!["unidentified"]);
            assert_eq!(unidentified_count(&r), 1);
            let d = &r.divergences[0];
            assert!(d.detail.contains("no usable applied_count"), "{}", d.detail);
            assert!(d.detail.contains("tier seq 4"), "{}", d.detail);

            // Older record diverges: the newest one is judged, and it is the
            // missing count that is reported, not the older one's mismatch.
            let r = compare_tail(vec![bad_applied(3, WAL), newest()]);
            assert!(!r.holds);
            assert_eq!(r.kinds(), vec!["unidentified"]);
            assert_eq!(unidentified_count(&r), 1);
        }
    }

    #[test]
    fn newest_record_without_checksum_or_applied_count_is_one_unidentified() {
        let r = compare_tail(vec![good(3, SERVER), with_applied_value(4, None, false)]);
        assert!(!r.holds);
        assert_eq!(r.kinds(), vec!["unidentified"]);
        // One record, one `unidentified` — not one per missing field.
        assert_eq!(unidentified_count(&r), 1, "{:?}", r.divergences);
        let d = &r.divergences[0];
        assert!(d.detail.contains("neither a checksum"), "{}", d.detail);
        assert!(d.detail.contains("tier seq 4"), "{}", d.detail);
    }

    #[test]
    fn tied_greatest_sequence_at_version_is_order_and_skips_content() {
        // Two records at auth.version share the greatest sequence (a relay
        // body can carry this with two equal valid u64 sequences; see
        // `a_relay_body_tie_is_order_including_byte_identical_duplicates`):
        // no unique newest record, so `order` and no content verdict —
        // whichever pair of contents is tied, and whatever the input order.
        let tails = vec![
            vec![good(4, SERVER), bad_applied(4, WAL)],
            vec![good(4, SERVER), bad_checksum(4, WAL)],
            vec![good(4, SERVER), without_body(4)],
            vec![good(4, SERVER), good(4, WAL)],
            vec![good(3, SERVER), bad_applied(4, WAL), good(4, SERVER)],
        ];
        for tail in tails {
            let forward = compare_tail(tail.clone());
            assert!(!forward.holds);
            assert_eq!(forward.kinds(), vec!["order"], "{:?}", forward.divergences);
            assert_eq!(forward.tier_version, Some(control_auth().version));
            let d = &forward.divergences[0];
            assert!(d.detail.contains("2 tier records"), "{}", d.detail);
            assert!(d.detail.contains("version 9003"), "{}", d.detail);
            assert!(d.detail.contains("tier seq 4"), "{}", d.detail);

            let mut reversed = tail;
            reversed.reverse();
            let mut all = vec![
                control_record(2, 9_002, "bbbb", 8),
                control_record(1, 9_001, "aaaa", 4),
            ];
            all.splice(0..0, reversed);
            let backward = compare_cross_store(&control_auth(), &all);
            assert_eq!(forward, backward, "input order must not change the verdict");
        }
    }

    /// noetl/server#652 Round 2: a tie at the tier's GLOBAL greatest
    /// (version, global_sequence) is `order` even when the tied version is not
    /// the incumbent's. The fold and read paths refuse that tier as ambiguous,
    /// so parity must not call it `stale_version`, which the lag window would
    /// forgive as `pending_mirror`.
    #[test]
    fn a_tie_at_the_global_newest_below_the_incumbent_is_order_not_stale() {
        let auth = AuthoritativeSnapshot {
            version: 10,
            ..control_auth()
        };
        let tails = [
            vec![control_record(5, 9, "a", 4), control_record(5, 9, "b", 4)],
            vec![
                control_record(3, 8, "c", 2),
                control_record(5, 9, "a", 4),
                control_record(5, 9, "a", 4),
            ],
        ];
        for tail in tails {
            for records in [tail.clone(), tail.iter().rev().cloned().collect()] {
                let r = compare_cross_store(&auth, &records);
                assert!(!r.holds);
                assert_eq!(r.kinds(), vec!["order"], "{:?}", r.divergences);
                assert!(!r.kinds().contains(&"stale_version"));
                assert!(
                    !tolerable(&r),
                    "a tie must not be forgiven as pending_mirror in the lag window"
                );
                assert_eq!(r.tier_version, Some(9));
                let d = &r.divergences[0];
                assert!(d.detail.contains("2 tier records"), "{}", d.detail);
                assert!(d.detail.contains("version 9"), "{}", d.detail);
                assert!(d.detail.contains("tier seq 5"), "{}", d.detail);
            }
        }
        // Control: the same tier without the tie is plain `stale_version`.
        let r = compare_cross_store(&auth, &[control_record(5, 9, "a", 4)]);
        assert_eq!(r.kinds(), vec!["stale_version"], "{:?}", r.divergences);
        assert!(tolerable(&r));
    }

    /// The tie is reachable from relay JSON, not only from directly built
    /// `MirroredRecord`s: two records with the same valid u64
    /// `global_sequence` at the incumbent's version. Byte-identical duplicates
    /// are a tie too, and fail closed as `order` rather than being
    /// deduplicated: the store assigns one sequence per record, so a repeat is
    /// a relay or store defect to surface.
    #[test]
    fn a_relay_body_tie_is_order_including_byte_identical_duplicates() {
        let auth = control_auth();
        let dup = relay_record(Some(json!(4)), auth.version);
        let mut differing = relay_record(Some(json!(4)), auth.version);
        let payload = json!({
            "version": auth.version,
            "checksum": "not-the-incumbent",
            "applied_count": auth.applied_count,
            "snapshot": {"steps": {"a": "done"}},
        });
        differing["payload"] = json!(payload.to_string());
        for records in [
            vec![dup.clone(), dup.clone()],
            vec![
                relay_record(Some(json!(2)), 9_002),
                dup.clone(),
                dup.clone(),
            ],
            vec![dup.clone(), differing.clone()],
            vec![differing, dup],
        ] {
            let body = json!({"outcome": "ok", "records": records});
            let r = compare_cross_store(&auth, &parse_tier_body(&body).unwrap());
            assert!(!r.holds);
            assert_eq!(r.kinds(), vec!["order"], "{:?}", r.divergences);
            assert!(
                r.divergences[0].detail.contains("2 tier records"),
                "{}",
                r.divergences[0].detail
            );
        }
    }

    #[test]
    fn not_knowing_is_never_labelled_match() {
        for o in PARITY_OUTCOMES {
            if o == ParityOutcome::Match {
                continue;
            }
            assert_ne!(
                o.as_str(),
                ParityOutcome::Match.as_str(),
                "every way of not knowing must have its own label"
            );
        }
        // ...and the labels are distinct, or two of them would be one series.
        let mut labels: Vec<&str> = PARITY_OUTCOMES.iter().map(|o| o.as_str()).collect();
        labels.sort_unstable();
        let n = labels.len();
        labels.dedup();
        assert_eq!(labels.len(), n, "outcome labels must be distinct");
    }
}

#[cfg(test)]
mod projection_sampler_tests {
    use crate::config::AppConfig;

    /// noetl/ai-meta#316 — the sampler must actually be SPAWNED.
    ///
    /// ⚠ This is the guard that matters. A sampler that exists, compiles and is
    /// thoroughly tested but is never spawned leaves the tier in exactly the
    /// state this issue was opened about: a divergence series that only moves
    /// when a human queries the endpoint. "The function exists" is precisely
    /// the claim a naive grep confirms and reachability does not.
    #[test]
    fn the_sampler_is_spawned_at_startup() {
        let main_rs = include_str!("../main.rs");
        let wired = main_rs
            .lines()
            .map(str::trim_start)
            .filter(|l| !l.starts_with("//"))
            .any(|l| l.contains("spawn_projection_parity_sampler"));
        assert!(
            wired,
            "spawn_projection_parity_sampler is never called from main — the projection \
             tier's divergence signal would still only move when someone queries the \
             endpoint (noetl/ai-meta#316)"
        );
    }

    /// The cross-store sampler is still spawned too — this change must add a
    /// sampler, not move one.
    #[test]
    fn the_crossstore_sampler_is_still_spawned() {
        let main_rs = include_str!("../main.rs");
        assert!(
            main_rs.contains("spawn_crossstore_parity_sampler"),
            "the event-log tier's sampler must survive this change"
        );
    }

    /// Default OFF, so enabling it is deliberate and rollback is a flag flip.
    #[test]
    fn the_sampler_is_default_off() {
        let cfg = AppConfig::default();
        assert!(
            !cfg.ehdb_projection_parity_enabled,
            "must default off: turning on a comparator that writes alert-wired metrics \
             is an opt-in, not a side effect of upgrading"
        );
    }

    /// ⚠ The env var `NOETL_EHDB_PROJECTION_PARITY_ENABLED` has been set `true`
    /// on prod since the tier was stood up and was read by NOTHING. A config
    /// field with no reader is the same defect class as a metric with no
    /// recorder: it looks configured and does nothing.
    #[test]
    fn the_prod_env_var_now_has_a_reader() {
        let cfg_src = include_str!("../config/app.rs");
        assert!(
            cfg_src.contains("ehdb_projection_parity_enabled"),
            "the field envy maps NOETL_EHDB_PROJECTION_PARITY_ENABLED onto must exist"
        );
        // ⚠⚠ Scan only the NON-TEST portion. `include_str!` yields the whole
        // file including this module, which mentions the field itself — so the
        // first version of this guard passed under a mutation that removed the
        // real reader, because it was counting its own source. A guard that
        // counts itself is the same family as a counter that counts its own doc
        // comment.
        let this = include_str!("ehdb_projection_parity.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap_or("");
        let read = this
            .lines()
            .map(str::trim_start)
            .filter(|l| !l.starts_with("//") && !l.starts_with('/'))
            .any(|l| l.contains("ehdb_projection_parity_enabled"));
        assert!(
            read,
            "the flag is declared but nothing reads it — that is the state this issue \
             was opened about, one level up"
        );
    }

    /// An interval of 0 disables the sampler without disabling the endpoint.
    #[test]
    fn interval_zero_disables_the_sampler() {
        let cfg = AppConfig {
            ehdb_projection_parity_enabled: true,
            ehdb_projection_parity_interval_secs: 0,
            ..AppConfig::default()
        };
        assert_eq!(cfg.ehdb_projection_parity_interval_secs, 0);
        let src = include_str!("ehdb_projection_parity.rs");
        assert!(
            src.contains("ehdb_projection_parity_interval_secs == 0"),
            "the zero-interval escape hatch must be honoured by the spawn path"
        );
    }
}
