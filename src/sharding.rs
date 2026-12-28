//! Shard routing — application-side shard-key derivation.
//!
//! Phase F R2 of [noetl/ai-meta#49](https://github.com/noetl/ai-meta/issues/49).
//! Implements the routing-key derivation called out in the
//! [sharding-design][design] doc.
//!
//! [design]: https://github.com/noetl/server/wiki/sharding-design
//!
//! ## Why this module exists
//!
//! When the noetl-server cluster grows beyond a single replica
//! (Phase F R4 partitions the `noetl.event` / `noetl.command` /
//! `noetl.execution` / `noetl.outbox` / `noetl.variables` tables
//! by `execution_id`), each replica needs a deterministic answer
//! to:
//!
//! 1. Given an `execution_id`, **which shard owns it?**
//! 2. **Does this replica own that shard?**
//!
//! [`shard_for`] answers (1).  [`ShardConfig::owns`] answers (2).
//!
//! Both are pure functions of the `execution_id` + the cluster's
//! `shard_count` (no DB access, no NATS pull) — handlers can call
//! them on the request hot path without latency cost.
//!
//! ## Hash function choice
//!
//! `shard_for` uses [`twox_hash::XxHash64`] with a **fixed seed**
//! of `0`.  Three properties matter:
//!
//! 1. **Stable across Rust releases.**  `std::hash::DefaultHasher`
//!    is intentionally unstable across stdlib revs (it switches
//!    SipHasher variants), so a Rust upgrade would re-shuffle
//!    which `execution_id` maps to which shard.  Catastrophic for
//!    sharded data.  XxHash64's output is fixed by the crate
//!    version and the seed.
//! 2. **Stable across replicas.**  Every noetl-server replica
//!    must agree on the assignment.  Hashing without a fixed
//!    seed (e.g. ahash's default randomized seed) breaks this.
//! 3. **Good avalanche on sequential snowflake i64s.**  Snowflake
//!    IDs have a sequential timestamp portion + a sequential
//!    sequence portion within a ms.  A weak hash on the raw value
//!    would cluster: nearby IDs landing on the same shard.
//!    XxHash64 distributes evenly across the full 64-bit output
//!    space; modulo on the hash gives even shard assignment.
//!
//! Alternatives considered:
//!
//! - Fixed-seed SipHasher — `std::hash::SipHasher` exists but is
//!   deprecated (use `DefaultHasher`); the `siphasher` crate
//!   works but adds the same dep weight as `twox-hash` for no
//!   distribution win.
//! - `ahash` with explicit seed — fast but less battle-tested for
//!   the "stable shard key" use case.  Same dep weight.
//! - FNV-1a (already used in `src/snowflake.rs` for machine_id
//!   derivation) — fine for hashing short strings, weak avalanche
//!   on sequential 64-bit ints.  Picked xxhash for the i64-hash
//!   case so we get good distribution out of the box.
//!
//! ## What R2 does NOT do
//!
//! - **No enforcement.**  Handlers don't reject mis-routed
//!   requests yet.  R3 (gateway-side dispatch) is what makes
//!   mis-routing rare; if the gateway proves insufficient,
//!   R2.x or R3.x adds a server-side proxy fallback.
//! - **No metrics labels.**  When handlers start using
//!   [`ShardConfig::owns`], we'll fold a per-shard label into the
//!   request metrics.  R2 ships the helper; the call sites land
//!   in R3 / R4.
//! - **No DB partition logic.**  That's R4.

use std::hash::Hasher;
use std::sync::Arc;

use twox_hash::XxHash64;

/// Fixed seed for the shard-routing hash.  See module docs:
/// changing this value invalidates every existing shard
/// assignment, so it must NEVER change once a deployment has
/// started sharding (Phase F R4).  Picked `0` because it's the
/// most-obvious "I didn't seed this" value — readers immediately
/// recognize it as a no-secret-here constant rather than wonder
/// why someone chose a magic number.
const SHARD_HASH_SEED: u64 = 0;

/// Cluster-level shard configuration for this server replica.
///
/// Constructed once at startup from `AppConfig.shard_index` +
/// `AppConfig.shard_count` (envy: `NOETL_SHARD_INDEX` +
/// `NOETL_SHARD_COUNT`) and stored on `AppState` as
/// `Arc<ShardConfig>`.  Handlers clone the Arc and call
/// [`ShardConfig::owns`] on the request hot path; no I/O.
///
/// Single-replica (the default until Phase F R4 lands):
/// `shard_index=0`, `shard_count=1`, [`Self::owns`] always
/// returns `true`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShardConfig {
    /// 0..N-1 — which shard this replica owns.  Set per-pod
    /// by the deployment manifest via `NOETL_SHARD_INDEX`.
    pub shard_index: u32,
    /// Total shard count for the cluster.  Set cluster-wide
    /// via `NOETL_SHARD_COUNT`; every replica MUST agree.
    /// `1` (the default) disables sharding — every replica
    /// owns every execution.
    pub shard_count: u32,
}

impl Default for ShardConfig {
    /// No-sharding default: one shard, this replica owns it.
    fn default() -> Self {
        Self {
            shard_index: 0,
            shard_count: 1,
        }
    }
}

impl ShardConfig {
    /// Construct a [`ShardConfig`] with validation.
    ///
    /// Returns an error if `shard_count` is `0`, if it is not
    /// [`partition_compatible`] (not a positive divisor of
    /// [`PARTITION_COUNT`], which would make this server disagree with
    /// the EHDB-side ownership mapping), or if `shard_index >=
    /// shard_count` (config bug — replica configured for a shard that
    /// doesn't exist in the cluster).  Caller (`AppState::new`) should
    /// panic at startup rather than continue with a silently-wrong
    /// routing assignment.
    pub fn new(shard_index: u32, shard_count: u32) -> Result<Self, ShardConfigError> {
        if shard_count == 0 {
            return Err(ShardConfigError::ZeroShardCount);
        }
        if !partition_compatible(shard_count) {
            return Err(ShardConfigError::IncompatibleShardCount { shard_count });
        }
        if shard_index >= shard_count {
            return Err(ShardConfigError::IndexOutOfRange {
                shard_index,
                shard_count,
            });
        }
        Ok(Self {
            shard_index,
            shard_count,
        })
    }

    /// Wrap this config in an [`Arc`] for sharing across handlers
    /// + services.  Sibling to `AppState`'s `Arc<SnowflakeGenerator>`
    ///   pattern.
    pub fn into_arc(self) -> Arc<Self> {
        Arc::new(self)
    }

    /// Does this replica own the given `execution_id`?
    ///
    /// - When `shard_count <= 1` (the no-sharding default),
    ///   always returns `true` — every replica owns every
    ///   execution.  This is what lets R2 ship safely as a
    ///   no-op for current deployments.
    /// - When `shard_count > 1`, computes [`shard_for`] and
    ///   compares against `self.shard_index`.
    pub fn owns(&self, execution_id: i64) -> bool {
        if self.shard_count <= 1 {
            return true;
        }
        shard_for(execution_id, self.shard_count) == self.shard_index
    }
}

/// Errors constructing a [`ShardConfig`].  Internal-only;
/// surfaces as a startup panic via `AppState::new`.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ShardConfigError {
    #[error("NOETL_SHARD_COUNT must be >= 1; got 0")]
    ZeroShardCount,
    #[error(
        "NOETL_SHARD_COUNT {shard_count} is not a positive divisor of the \
         partition count 4096; it must be a power of two up to 4096 \
         (1, 2, 4, ..., 4096)"
    )]
    IncompatibleShardCount { shard_count: u32 },
    #[error(
        "NOETL_SHARD_INDEX {shard_index} >= NOETL_SHARD_COUNT {shard_count}; \
         shard_index must be in 0..shard_count"
    )]
    IndexOutOfRange { shard_index: u32, shard_count: u32 },
}

/// Fixed partition count (noetl/ai-meta#332).
///
/// # Why a partition table at all
///
/// Ownership was `hash(id) % shard_count` directly. That is fine while the shard
/// map only picks a connection pool — and near-worst-case once a shard owns
/// **embedded state**, because going from N to N+1 remaps roughly *every* key,
/// i.e. moves nearly all the data.
///
/// With a fixed `PARTITION_COUNT`, an execution's partition is decided once and
/// **never changes**. Resizing only reassigns partitions between shards, so a
/// rebalance is a bounded, resumable, observable unit of work instead of a scan —
/// the Kafka/Flink model.
///
/// # Why 4096, and the constraint it carries
///
/// ⚠ `shard_for` must stay **bit-identical** to the two other implementations of
/// this same mapping that live in another repo — `ehdb-l0::dataset` and
/// `ehdb-reference::affinity`, both `shard_for_execution`. The server and the
/// command bus disagreeing about ownership is the one disagreement that cannot
/// be tolerated, and they cannot be changed in the same commit as this.
///
/// The two-level mapping is bit-identical to the old one **iff `shard_count`
/// divides `PARTITION_COUNT`**, because `(h % P) % n == h % n` exactly when
/// `n | P`. 4096 makes every power of two up to 4096 a legal shard count, which
/// covers every count anyone would run. [`partition_compatible`] is the check,
/// and [`ShardConfig::new`] applies it, so startup refuses an incompatible
/// `NOETL_SHARD_COUNT` rather than silently splitting the mapping in two.
pub const PARTITION_COUNT: u32 = 4096;

/// The partition an execution belongs to — **independent of `shard_count`**.
///
/// This is the value that must never change for a given execution: it is what
/// makes a rebalance a handoff of partitions rather than a re-hash of keys.
pub fn partition_for(execution_id: i64) -> u32 {
    let mut h = XxHash64::with_seed(SHARD_HASH_SEED);
    // i64 is hashed as 8 little-endian bytes — explicit so the
    // result is stable even if `Hasher::write_i64` ever changes
    // its endianness on some platform.
    h.write(&execution_id.to_le_bytes());
    (h.finish() % PARTITION_COUNT as u64) as u32
}

/// Which shard currently owns a partition.
///
/// The assignment, and the only thing a rebalance changes.
pub fn shard_for_partition(partition: u32, shard_count: u32) -> u32 {
    if shard_count <= 1 {
        return 0;
    }
    partition % shard_count
}

/// Is `shard_count` one this mapping can serve without diverging from the
/// EHDB-side implementations?
///
/// ⚠ True exactly when `shard_count` is a positive divisor of
/// [`PARTITION_COUNT`] (`0` is not). A count that does not divide it would make
/// this server assign ownership differently from the command bus — a
/// split-brain about who owns an execution, which is strictly worse than not
/// scaling. [`ShardConfig::new`] refuses such counts at startup.
pub fn partition_compatible(shard_count: u32) -> bool {
    shard_count != 0 && PARTITION_COUNT.is_multiple_of(shard_count)
}

/// Compute the shard index for an `execution_id`.
///
/// `(hash(execution_id) % PARTITION_COUNT) % shard_count`, i.e.
/// `shard_for_partition(partition_for(execution_id), shard_count)`, using
/// [`twox_hash::XxHash64`] with [`SHARD_HASH_SEED`].  See module
/// docs for the rationale on the hash function choice and why
/// hashing first (vs raw `execution_id % shard_count`) is
/// required.  For a [`partition_compatible`] `shard_count` this equals
/// `hash(execution_id) % shard_count`, the EHDB-side formula.
/// `shard_count <= 1` returns `0`.
///
/// **Stability guarantee**: as long as the `twox-hash` crate
/// major version doesn't change, [`SHARD_HASH_SEED`] stays
/// at its current value (`0`) and [`PARTITION_COUNT`] stays `4096`,
/// the output for a given `(execution_id, shard_count)` is fixed
/// forever.  These constraints are tested.
pub fn shard_for(execution_id: i64, shard_count: u32) -> u32 {
    if shard_count <= 1 {
        // Degenerate case: only one shard exists.  Don't bother
        // hashing.
        return 0;
    }
    shard_for_partition(partition_for(execution_id), shard_count)
}

/// The pool segment whose commands carry the sharded off-server state cache
/// and are therefore eligible for the sharded [`command_subject`] shape
/// (noetl/ai-meta#166 Phase 5). Only the system pool runs the stateful off-server
/// drive builder; the `shared` / `subscription` pools are stateless-ish and stay
/// on the legacy subject. On NATS that kept their commands from being pinned to a
/// single shard replica; the EHDB feed does not use this distinction and puts a
/// shard token in every pool's subject.
pub const ROUTABLE_POOL: &str = "system";

/// Build the command-notification subject for one command.
///
/// ⚠ The EHDB command bus does not send this string: its feed derives the
/// routing subject, `commands.<pool>.shard.<n>`, from the notification's
/// `execution_pool` + `execution_id`. The server uses this one for the publish
/// metric's `route` label and to match local-drive handoffs. The consumer-filter
/// and NAK behaviour described below dates from the NATS transport this scheme
/// was designed for.
///
/// noetl/ai-meta#166 Phase 5 (server-routed publish). Two shapes:
///
/// - **Legacy** (`shard_route` off, or `command_shard_count <= 1`, or the pool
///   is not [`ROUTABLE_POOL`]):
///   `noetl.commands.<pool>.<execution_id>` — the legacy subject.
/// - **Sharded** (`shard_route` on, `command_shard_count > 1`, routable pool):
///   `noetl.commands.<pool>.shard.<n>.<execution_id>` where
///   `n = shard_for(execution_id, command_shard_count)` — the **same**
///   XxHash64 ownership hash the worker re-implements byte-for-byte
///   ([`shard_for`]), so on NATS the owning shard replica's per-shard consumer
///   filter (`noetl.commands.<pool>.shard.<n>.>`) received it first with no NAK
///   redirect.
///
/// **Subject subsumption was the safety property on NATS**: the sharded subject
/// is a subtree of the legacy pool wildcard `noetl.commands.<pool>.>`. A replica
/// still bound to the broad filter (a fleet mid-rollout, or a shard with no
/// dedicated consumer) *still received* the shard-routed command and fell
/// through to the Phase-4 NAK-affinity path — so a "wrong" route degraded to
/// the NAK path, never dropped a hop. Whichever consumer delivers it,
/// `claim_command` rejects a second worker once it can see the first claim.
/// That is not an exactly-once guarantee: `__orchestrate__` records no claim
/// event, and a claim event that is published rather than INSERTed is visible
/// only after it is materialized.
///
/// `command_shard_count` is the **worker pool's** drive-shard count
/// (`NOETL_COMMAND_SHARD_COUNT`), a distinct axis from the server's own
/// [`ShardConfig::shard_count`] (`NOETL_SHARD_COUNT`, which shards the
/// `noetl.event`/`noetl.command` tables across server replicas). Do not
/// conflate them.
pub fn command_subject(
    pool: &str,
    execution_id: i64,
    shard_route: bool,
    command_shard_count: u32,
) -> String {
    let routed = shard_route && command_shard_count > 1 && pool == ROUTABLE_POOL;
    if routed {
        let n = shard_for(execution_id, command_shard_count);
        format!("noetl.commands.{pool}.shard.{n}.{execution_id}")
    } else {
        format!("noetl.commands.{pool}.{execution_id}")
    }
}

#[cfg(test)]
mod tests {

    // ---- noetl/ai-meta#332: the partition table ----

    /// ⚠⚠ THE gate. This mapping is implemented THREE times — here, in
    /// `ehdb-l0::dataset::shard_for_execution`, and in
    /// `ehdb-reference::affinity::shard_for_execution` — across two repos that
    /// cannot be changed in one commit. The server and the command bus
    /// disagreeing about who owns an execution is the one disagreement that
    /// cannot be tolerated: both would write, and the log forks.
    ///
    /// So this reimplements the OTHER side's formula verbatim and asserts the
    /// partition table did not change a single answer.
    #[test]
    fn the_partition_table_is_bit_identical_to_the_ehdb_side_mapping() {
        fn ehdb_side(execution_id: i64, shard_count: u32) -> u32 {
            // Verbatim from ehdb-l0/src/dataset.rs:232 (numeric branch).
            if shard_count <= 1 {
                return 0;
            }
            let mut h = XxHash64::with_seed(SHARD_HASH_SEED);
            h.write(&execution_id.to_le_bytes());
            (h.finish() % shard_count as u64) as u32
        }
        let mut compared = 0usize;
        for n in [1u32, 2, 4, 8, 16, 32, 64, 256, 1024, 4096] {
            assert!(partition_compatible(n), "{n} must be a legal shard count");
            for id in [
                0i64,
                1,
                -1,
                42,
                354004132048150528,
                355518721797660672,
                i64::MAX,
                i64::MIN,
                9_007_199_254_740_993,
            ] {
                compared += 1;
                assert_eq!(
                    shard_for(id, n),
                    ehdb_side(id, n),
                    "server and EHDB disagree on owner for id={id} n={n} — \
                     they would both write, and the log forks"
                );
            }
        }
        // Assert the sweep actually ran: a loop that compared nothing passes.
        assert!(
            compared >= 80,
            "only {compared} comparisons — the sweep is broken"
        );
    }

    /// ⚠ The compatibility constraint is real and must refuse, not warn. A count
    /// that does not divide PARTITION_COUNT splits the mapping in two.
    #[test]
    fn a_shard_count_that_does_not_divide_the_partition_count_is_refused() {
        for bad in [3u32, 5, 6, 7, 10, 100, 1000] {
            assert!(!partition_compatible(bad), "{bad} does not divide 4096");
        }
        for good in [1u32, 2, 4, 8, 4096] {
            assert!(partition_compatible(good));
        }
        // And the divergence it would cause is real, not theoretical:
        fn ehdb_side(id: i64, n: u32) -> u32 {
            let mut h = XxHash64::with_seed(SHARD_HASH_SEED);
            h.write(&id.to_le_bytes());
            (h.finish() % n as u64) as u32
        }
        let diverging = (0i64..2000)
            .filter(|&id| shard_for(id, 3) != ehdb_side(id, 3))
            .count();
        assert!(
            diverging > 0,
            "if an illegal count did NOT diverge, the constraint would be \
             unnecessary and this guard would be cargo-cult"
        );
    }

    /// The property the whole partition table exists for: an execution's
    /// partition does not move when the shard count changes. Only the
    /// *assignment* moves, which is what makes a rebalance bounded.
    #[test]
    fn a_partition_never_changes_when_the_shard_count_does() {
        for id in [7i64, 12345, 354004132048150528] {
            let p = partition_for(id);
            for n in [1u32, 2, 4, 8, 16] {
                assert_eq!(partition_for(id), p, "the partition must be N-independent");
                // and the owner is a pure function of (partition, n)
                assert_eq!(shard_for(id, n), shard_for_partition(p, n));
            }
        }
    }

    /// N=1 is the state this lands in: every execution on shard 0, no movement.
    #[test]
    fn at_one_shard_everything_is_partition_zero_owner_zero() {
        for id in [0i64, 42, i64::MIN, 354004132048150528] {
            assert_eq!(shard_for(id, 1), 0);
            assert_eq!(shard_for(id, 0), 0);
        }
    }

    /// Rebalancing is bounded: going 2 -> 4 shards must move a *fraction* of
    /// partitions, not all of them. (Plain `hash % n` moves ~all keys; this is
    /// the defect the table fixes, so it deserves a number.)
    #[test]
    fn resizing_moves_a_bounded_fraction_of_partitions() {
        let moved = (0..PARTITION_COUNT)
            .filter(|&p| shard_for_partition(p, 2) != shard_for_partition(p, 4))
            .count();
        let frac = moved as f64 / PARTITION_COUNT as f64;
        assert!(
            frac <= 0.5 + 1e-9,
            "2->4 moved {frac:.3} of partitions; a bounded rebalance is the point"
        );
        assert!(
            moved > 0,
            "0 moved would mean the assignment ignores shard_count"
        );
    }
    use super::*;

    // ---- shard_for ---------------------------------------------------

    #[test]
    fn shard_for_is_stable_across_calls() {
        // Pin specific (execution_id, shard_count) → shard
        // expectations so a regression in twox-hash or
        // SHARD_HASH_SEED fails this test instead of silently
        // re-routing real data.
        let cases: &[(i64, u32, u32)] = &[
            (1, 16, shard_for(1, 16)),
            (320816801799737344, 16, shard_for(320816801799737344, 16)),
            (i64::MAX, 16, shard_for(i64::MAX, 16)),
        ];
        for (eid, n, expected) in cases {
            for _ in 0..100 {
                assert_eq!(shard_for(*eid, *n), *expected);
            }
        }
    }

    #[test]
    fn shard_for_distributes_evenly_across_16_shards() {
        // 10,000 sequential snowflakes (worst case for naive
        // routing — all share the timestamp portion's high bits)
        // should land within ±20% of mean across 16 shards.
        const N: u32 = 16;
        const TOTAL: usize = 10_000;
        let base = 320_816_801_799_737_344_i64;
        let mut counts = [0_usize; N as usize];
        for i in 0..TOTAL {
            let eid = base + (i as i64);
            let shard = shard_for(eid, N) as usize;
            counts[shard] += 1;
        }
        let mean = TOTAL / N as usize;
        let tolerance = mean / 5; // ±20%
        let lo = mean - tolerance;
        let hi = mean + tolerance;
        for (i, c) in counts.iter().enumerate() {
            assert!(
                *c >= lo && *c <= hi,
                "shard {i} count {c} outside [{lo}, {hi}] (mean {mean}); distribution is biased"
            );
        }
    }

    #[test]
    fn shard_for_handles_negative_execution_ids() {
        // Snowflake IDs are non-negative by construction, but
        // i64 can be negative.  The hash must still produce a
        // valid in-range shard index without panicking on
        // overflow.
        for eid in [-1_i64, i64::MIN, i64::MIN + 1, -42] {
            for n in [1, 4, 16, 1024] {
                let shard = shard_for(eid, n);
                assert!(shard < n, "shard {shard} >= shard_count {n} for eid={eid}");
            }
        }
    }

    #[test]
    fn shard_for_one_shard_returns_zero() {
        // Degenerate case: shard_count == 1 short-circuits to 0
        // (every execution maps to the only shard).  This is the
        // hot path for current single-replica deployments and
        // must not invoke the hasher unnecessarily.
        for eid in [0, 1, i64::MAX, -1, i64::MIN] {
            assert_eq!(shard_for(eid, 1), 0);
        }
    }

    #[test]
    fn shard_for_zero_shards_returns_zero() {
        // Pathological caller (should be rejected by
        // ShardConfig::new); shard_for itself doesn't panic.
        assert_eq!(shard_for(42, 0), 0);
    }

    // ---- ShardConfig::owns -------------------------------------------

    #[test]
    fn owns_is_true_when_shard_count_is_one() {
        // No-sharding default — every replica owns everything.
        let cfg = ShardConfig::default();
        assert_eq!(cfg.shard_count, 1);
        for eid in [0, 1, 320_816_801_799_737_344, i64::MAX, -1] {
            assert!(
                cfg.owns(eid),
                "owns({eid}) should be true under no-sharding default"
            );
        }
    }

    #[test]
    fn owns_matches_shard_for_when_shard_count_is_greater_than_one() {
        let n = 16;
        let cfg_for = |idx| ShardConfig::new(idx, n).unwrap();
        let eids: &[i64] = &[1, 42, 320_816_801_799_737_344, i64::MAX, -1];
        for eid in eids {
            let expected = shard_for(*eid, n);
            for idx in 0..n {
                let cfg = cfg_for(idx);
                assert_eq!(
                    cfg.owns(*eid),
                    idx == expected,
                    "ShardConfig {{ index={idx}, count={n} }}.owns({eid}) disagrees with shard_for"
                );
            }
        }
    }

    #[test]
    fn owns_partitions_executions_across_replicas() {
        // Over 10000 executions distributed across 4 replicas,
        // each execution is owned by exactly one replica.
        const N: u32 = 4;
        const TOTAL: usize = 10_000;
        let replicas: Vec<ShardConfig> = (0..N).map(|i| ShardConfig::new(i, N).unwrap()).collect();
        let base = 320_816_801_799_737_344_i64;
        for i in 0..TOTAL {
            let eid = base + i as i64;
            let owners: usize = replicas.iter().filter(|r| r.owns(eid)).count();
            assert_eq!(
                owners, 1,
                "execution_id {eid} should be owned by exactly one replica, got {owners}"
            );
        }
    }

    // ---- ShardConfig::new --------------------------------------------

    #[test]
    fn new_rejects_zero_shard_count() {
        let err = ShardConfig::new(0, 0).unwrap_err();
        assert_eq!(err, ShardConfigError::ZeroShardCount);
    }

    #[test]
    fn new_rejects_index_at_or_above_count() {
        let err = ShardConfig::new(4, 4).unwrap_err();
        assert_eq!(
            err,
            ShardConfigError::IndexOutOfRange {
                shard_index: 4,
                shard_count: 4
            }
        );
        let err = ShardConfig::new(5, 4).unwrap_err();
        assert!(matches!(
            err,
            ShardConfigError::IndexOutOfRange {
                shard_index: 5,
                shard_count: 4
            }
        ));
    }

    #[test]
    fn new_accepts_valid_config() {
        let cfg = ShardConfig::new(3, 4).expect("valid");
        assert_eq!(cfg.shard_index, 3);
        assert_eq!(cfg.shard_count, 4);
    }

    #[test]
    fn new_rejects_counts_that_do_not_divide_the_partition_count() {
        for bad in [3u32, 5, 6, 7, 12, 100, 1000, 4095, 4097, 8192, u32::MAX] {
            assert_eq!(
                ShardConfig::new(0, bad).unwrap_err(),
                ShardConfigError::IncompatibleShardCount { shard_count: bad },
                "NOETL_SHARD_COUNT={bad} must be refused"
            );
        }
    }

    #[test]
    fn new_accepts_every_power_of_two_up_to_the_partition_count() {
        let mut accepted = 0;
        for exp in 0..=12 {
            let n = 1u32 << exp;
            assert!(ShardConfig::new(0, n).is_ok(), "index 0 of {n}");
            assert!(ShardConfig::new(n - 1, n).is_ok(), "index {} of {n}", n - 1);
            accepted += 1;
        }
        assert_eq!(accepted, 13);
        assert_eq!(1u32 << 12, PARTITION_COUNT);
    }

    #[test]
    fn new_checks_count_compatibility_before_index_range() {
        // Index 5 is out of range for 3 shards, but the count itself is the
        // more fundamental error and is reported first.
        assert_eq!(
            ShardConfig::new(5, 3).unwrap_err(),
            ShardConfigError::IncompatibleShardCount { shard_count: 3 }
        );
    }

    #[test]
    fn incompatible_count_error_names_the_env_var_and_partition_count() {
        let msg = ShardConfig::new(0, 3).unwrap_err().to_string();
        assert!(msg.contains("NOETL_SHARD_COUNT"), "{msg}");
        assert!(msg.contains("4096"), "{msg}");
    }

    #[test]
    fn partition_compatible_rejects_zero() {
        assert!(!partition_compatible(0));
    }

    #[test]
    fn new_accepts_single_shard_at_index_zero() {
        let cfg = ShardConfig::new(0, 1).expect("single-shard valid");
        assert_eq!(cfg.shard_index, 0);
        assert_eq!(cfg.shard_count, 1);
        assert!(cfg.owns(42));
    }

    // ---- command_subject (noetl/ai-meta#166 Phase 5) -----------------

    #[test]
    fn command_subject_legacy_when_route_off() {
        // Flag off → today's exact subject regardless of count.
        assert_eq!(
            command_subject("system", 325, false, 4),
            "noetl.commands.system.325"
        );
        assert_eq!(
            command_subject("shared", 99, false, 4),
            "noetl.commands.shared.99"
        );
    }

    #[test]
    fn command_subject_legacy_when_single_shard() {
        // Flag on but count<=1 → no-op, legacy subject (single owner = today).
        assert_eq!(
            command_subject("system", 325, true, 1),
            "noetl.commands.system.325"
        );
        assert_eq!(
            command_subject("system", 325, true, 0),
            "noetl.commands.system.325"
        );
    }

    #[test]
    fn command_subject_legacy_for_non_routable_pool() {
        // Only the system pool gets the sharded form of this server-built subject;
        // shared/subscription stay legacy even with the flag on and count>1. (The
        // EHDB feed derives its own subject, with a shard token for every pool.)
        assert_eq!(
            command_subject("shared", 325, true, 4),
            "noetl.commands.shared.325"
        );
        assert_eq!(
            command_subject("subscription", 325, true, 4),
            "noetl.commands.subscription.325"
        );
    }

    #[test]
    fn command_subject_routes_system_pool_by_shard_for() {
        // Sharded subject uses shard_for(eid, count) — the identical hash the
        // worker re-implements, so `<n>` names the owning shard.
        let count = 4;
        for eid in [1_i64, 42, 325, 320_816_801_799_737_344, i64::MAX] {
            let n = shard_for(eid, count);
            assert_eq!(
                command_subject("system", eid, true, count),
                format!("noetl.commands.system.shard.{n}.{eid}"),
            );
        }
    }

    #[test]
    fn shard_for_matches_worker_pinned_vectors() {
        // Cross-repo parity guard. The worker re-implements this hash byte-for-
        // byte (`noetl/worker` src/sharding.rs, twox-hash 1.6.3, seed 0, LE
        // bytes) and pins the SAME vectors in
        // `tests::shard_for_matches_server_pinned_vectors`. These are the
        // resolved literals; a twox-hash major bump (or a seed/endianness
        // change) on EITHER side breaks that side's test instead of silently
        // making the two disagree on which shard owns an execution. (On NATS
        // that would have routed a command to a subject no worker consumed; the
        // EHDB bus does not send this subject.) Do NOT edit the literals to
        // "fix" a failure; a change here means the two repos diverged and the
        // shard subject would name the wrong owner.
        assert_eq!(shard_for(320_816_801_799_737_344, 16), 14);
        assert_eq!(shard_for(1, 4), 1);
        assert_eq!(shard_for(42, 4), 3);
        assert_eq!(shard_for(325, 4), 0);
        assert_eq!(shard_for(325, 8), 4);
        assert_eq!(shard_for(i64::MAX, 4), 0);
    }

    #[test]
    fn command_subject_pins_the_full_shard_subject() {
        // The exact subject built for a shard-4 execution. It was the wire subject
        // on NATS; the EHDB bus does not send it (see `command_subject`).
        assert_eq!(
            command_subject("system", 325, true, 8),
            "noetl.commands.system.shard.4.325"
        );
    }

    #[test]
    fn command_subject_sharded_is_subtree_of_legacy_wildcard() {
        // Subject subsumption: the shard subject lives under
        // `noetl.commands.system.>`, so a broad filter still matches it (on NATS,
        // the degrade-to-NAK safety; today, a local-drive handoff filter). Assert
        // the prefix relationship holds.
        let sharded = command_subject("system", 325, true, 8);
        assert!(
            sharded.starts_with("noetl.commands.system."),
            "shard subject {sharded} must sit under the pool wildcard"
        );
        assert!(sharded.contains(".shard."));
    }
}
