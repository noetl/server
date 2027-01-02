//! Application state for the NoETL Control Plane server.
//!
//! This module defines the shared application state that is
//! passed to all handlers via Axum's state management.

use crate::config::AppConfig;
use crate::db::{DbPool, DbPoolMap};
use crate::sharding::ShardConfig;
use crate::snowflake::{derive_machine_id, SnowflakeGenerator};
use std::sync::Arc;

/// Shared application state.
///
/// This struct holds all shared resources that handlers need access to.
/// It is wrapped in an `Arc` and passed to handlers via Axum's state.
#[derive(Clone)]
pub struct AppState {
    /// Legacy database connection pool.
    ///
    /// In single-pool fallback mode (Phase F R4-1's
    /// `NOETL_SHARDS` empty), this IS the only pool — every
    /// handler that hasn't migrated to [`Self::pools`] uses it.
    /// In sharded mode, `db` is the cluster-wide pool (the
    /// always-master pool for catalog / credential / keychain /
    /// runtime / etc.) so handlers that read cluster-wide tables
    /// keep working without R4-3 touching them.
    ///
    /// Phase F R4-3 migrates per-execution call sites to
    /// `self.pools.pool_for(execution_id)`.  Until that round
    /// lands, every handler reads from `db` regardless of which
    /// table they touch — which is correct in fallback mode
    /// (one pool everywhere) and incorrect-but-tolerated in
    /// sharded mode (per-execution tables would still go to the
    /// cluster master; this is why the kind validation in R4-5
    /// only fires after R4-3 ships).
    pub db: DbPool,

    /// Sharded pool map — N per-shard pools + 1 cluster pool.
    ///
    /// Phase F R4-2 of
    /// [noetl/ai-meta#49](https://github.com/noetl/ai-meta/issues/49)
    /// added this.  Use [`DbPoolMap::pool_for`] for per-execution
    /// tables (`event`, `command`, `execution`, `outbox`,
    /// `transient`, `stage`, `frame`, `projection`,
    /// `projection_snapshot`, `result_ref`) and
    /// [`DbPoolMap::cluster`] for cluster-wide tables
    /// (`catalog`, `credential`, `keychain`, `runtime`,
    /// `schedule`, `resource`, `manifest`, `manifest_part`).
    ///
    /// In single-pool fallback mode (NOETL_SHARDS empty), every
    /// accessor returns the same pool as [`Self::db`] — handlers
    /// that opt into `pools` get bit-identical behaviour to the
    /// legacy path.
    pub pools: DbPoolMap,

    /// Application configuration
    pub config: Arc<AppConfig>,

    /// Application-side snowflake ID generator.  Phase F R1.5 of
    /// [noetl/ai-meta#49](https://github.com/noetl/ai-meta/issues/49)
    /// moved id generation out of the DB-side `noetl.snowflake_id()`
    /// function into this generator so (a) spans see ids before the
    /// DB round-trip, (b) retries stay idempotent, (c) the upcoming
    /// sharded layout (R4) can pin `machine_id` per pod via the
    /// deployment manifest.  See `src/snowflake.rs` for the id
    /// layout and migration rationale.
    pub snowflake: Arc<SnowflakeGenerator>,

    /// Shard routing configuration.  Phase F R2 of
    /// [noetl/ai-meta#49](https://github.com/noetl/ai-meta/issues/49)
    /// added this.  Single-shard default (no enforcement) when
    /// `NOETL_SHARD_INDEX` + `NOETL_SHARD_COUNT` are unset, so
    /// current deployments continue working unchanged.  See
    /// `src/sharding.rs` for the hash-function choice and the
    /// routing semantics; the cross-component design lives on
    /// the [noetl/server wiki sharding-design page](https://github.com/noetl/server/wiki/sharding-design).
    pub shard: Arc<ShardConfig>,

    /// Execution-affinity router (RFC noetl/ai-meta#116).  Routes every trigger
    /// for an execution (`POST /api/events`) to the single replica that
    /// [`ShardConfig::owns`] it, so the off-server drive's chain-head read +
    /// advance are atomic per execution and never fork across replicas.  Inert
    /// (no forwarding) unless `NOETL_EXECUTION_AFFINITY=true` AND `shard_count >
    /// 1` AND `NOETL_PEER_URL_TEMPLATE` is set — so single-replica / prod are
    /// unchanged.  See [`crate::affinity`].
    pub affinity: Arc<crate::affinity::ExecutionAffinity>,

    /// Server start time for uptime calculation
    pub start_time: std::time::Instant,

    /// Per-execution orchestrator state cache (noetl/ai-meta#100 perf).  The
    /// orchestrator advances a cached `WorkflowState` by applying only NEW
    /// events each trigger instead of reloading + replaying the whole event
    /// log (the per-trigger O(n) rebuild + the concurrent-completion memory
    /// spike were the scaling bottleneck — a high-concurrency run OOM'd the
    /// server).  The per-execution lock inside also serialises a single
    /// execution's concurrent completion triggers.
    pub orch_cache: Arc<OrchStateCache>,
    /// Executions that must not be re-driven (noetl/ai-meta#315).
    pub drive_tombstones: Arc<DriveTombstones>,
    /// Chain source for chain-following advance (`NOETL_CHAIN_ADVANCE`).
    ///
    /// ⚠ `None` by default and in every current construction path, so the
    /// reconcile poller runs exactly as it does today. It becomes `Some` only
    /// when a source is wired — deliberately a separate change, because the
    /// obvious source reads `noetl.event` and new SQL needs decode-testing
    /// against a real database (server#443).
    pub chain_source: Option<Arc<dyn crate::chain_advance::ChainSource>>,

    /// Per-execution chain head for the one-level event chain (RFC #115 Phase
    /// 2, noetl/ai-meta#115 §4).  The event-write chokepoint reads + advances it
    /// to stamp each row's `prev_event_id`, so per-execution events form a
    /// walkable singly-linked list.  See [`ChainHeads`].
    pub chain_heads: Arc<ChainHeads>,

    /// Per-execution event-tail ring for the off-server drive tail-attach
    /// accelerator (noetl/ai-meta#156).  Populated at the `noetl_events` publish
    /// chokepoint with the payloads the server just published, drained at
    /// off-server drive dispatch so the worker advances its WAL index without
    /// waiting on the global-stream drain.  Only touched when
    /// `config.offserver_attach_tail` is on; otherwise it stays empty.  See
    /// [`ChainTails`].
    pub chain_tails: Arc<ChainTails>,

    /// Worker-local drive claims (noetl/ai-meta#558).  A `command.completed`
    /// the completing worker announced it will drive itself; while a claim is
    /// live, `trigger_orchestrator` skips that trigger event.  Only populated
    /// when `config.server_advance_api` is on.  See [`LocalDriveClaims`].
    pub local_drive: Arc<LocalDriveClaims>,

    /// Execute-time descriptors for the stateless off-server drive edge (RFC
    /// #115 Phase 4 remainder, noetl/ai-meta#107 step 2).  Carries the
    /// execution-scoped, immutable facts the drive dispatch needs —
    /// `catalog_id` + `routing_meta` — seeded once when the execution starts, so
    /// under `NOETL_STATE_BUILDER=offserver` the drive routes the command
    /// WITHOUT rebuilding `WorkflowState` (ZERO `noetl.event` reads on the drive
    /// path; state CONSTRUCTION runs on the worker pool from the WAL).  Plus a
    /// `terminal` flag stamped by the [`crate::handlers::event_write::emit_events`]
    /// chokepoint when a terminal event (cancel / finalize / playbook
    /// completed|failed) is written, so the drive stops re-dispatching a terminal
    /// execution without reading state.  See [`ExecDescriptors`].
    pub exec_descriptors: Arc<ExecDescriptors>,

    /// Recently-finalized executions, so the [`crate::handlers::event_write`]
    /// chokepoint enforces exactly one terminal event per execution and a
    /// duplicate finalize can't orphan the chain with a NULL-`prev_event_id`
    /// second root (noetl/ai-meta#118).  Bounded + in-memory; see
    /// [`FinalizedGuard`].
    pub finalized_guard: Arc<FinalizedGuard>,

    /// noetl/ai-meta#194 L1 T4 — the command-bus transport mode
    /// (`NOETL_COMMAND_BUS`; required, no default). Command notifications go to
    /// the EHDB writer in both `ehdb` and `shadow`; `shadow` swallows a publish
    /// error instead of failing the dispatch. A publish still retrying after the
    /// on-path budget is deferred to the background in both modes and does not
    /// fail the dispatch.
    pub command_bus_mode: crate::command_bus::CommandBusMode,

    /// noetl/ai-meta#194 L1 T4 — the lazily-connected EHDB command publisher.
    /// `Some` only when `command_bus_mode` publishes to EHDB and writers are
    /// configured; with `None` commands that need the bus are not delivered (a
    /// local-drive handoff can still give one directly to the driving worker).
    pub ehdb_command_publisher: Option<Arc<crate::command_bus::EhdbCommandPublisher>>,

    /// noetl/ai-meta#212 L1 T3 — the events-bus transport mode
    /// (`NOETL_EVENT_BUS`; required, no default). Published `noetl.event`
    /// payloads go to the EHDB events feed in both `ehdb` and `shadow`; `shadow`
    /// swallows a publish error instead of failing the caller.
    pub event_bus_mode: crate::event_bus::EventBusMode,

    /// noetl/ai-meta#212 L1 T3 — the lazily-connected EHDB events publisher.
    /// `Some` only when `event_bus_mode` publishes to EHDB and writers are
    /// configured; with `None` events are INSERTed synchronously.
    pub ehdb_event_publisher: Option<Arc<crate::event_bus::EhdbEventPublisher>>,
}

/// A drive handed to a worker whose result is still awaited.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveTicket {
    /// Snowflake id of the dispatch. Everything a later drive writes has a
    /// higher one.
    pub id: i64,
    /// The completion a worker-local drive was begun for. `None` for an
    /// `__orchestrate__` command.
    pub local_trigger: Option<i64>,
    /// What the state the drive was given had folded, as far as the server
    /// knows: nothing if the worker builds the state itself.
    pub input: crate::engine::state::Progress,
}

/// Which drive a result claims to come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveReply {
    /// The `__orchestrate__` command with this dispatch id, if it named one.
    Command(Option<i64>),
    /// The worker-local drive begun for this completion.
    Local(i64),
}

/// What the slot alone says about a [`DriveReply`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fenced {
    /// The awaited one.
    Current,
    /// Answered, or replaced by a later drive. Nothing of it may be applied.
    Stale,
    /// Dispatched before a restart or by another replica: the database knows
    /// whether anything was written after this dispatch id.
    Unknown(i64),
}

impl ExecOrchState {
    /// A drive with this dispatch id goes out. It replaces every earlier one.
    pub fn issue_ticket(&mut self, id: i64, local_trigger: Option<i64>) {
        let input = self.state.as_ref().map(|s| s.progress());
        self.ticket = Some(DriveTicket {
            id,
            local_trigger,
            input: input.unwrap_or_default(),
        });
        self.fence = self.fence.max(id);
    }

    /// May the result of this drive be applied? Every result is asked this,
    /// whatever it contains: one that only issues commands carries no sequence
    /// number that could give it away, and applying it twice would issue the
    /// same work twice.
    pub fn judge(&self, reply: DriveReply) -> Fenced {
        let awaited = self.ticket.as_ref();
        match reply {
            DriveReply::Local(trigger) => match awaited.and_then(|t| t.local_trigger) {
                Some(begun) if begun == trigger => Fenced::Current,
                _ => Fenced::Stale,
            },
            DriveReply::Command(None) => Fenced::Stale,
            DriveReply::Command(Some(id)) => match awaited {
                Some(t) if t.id == id && t.local_trigger.is_none() => Fenced::Current,
                _ if id <= self.fence => Fenced::Stale,
                _ => Fenced::Unknown(id),
            },
        }
    }

    /// The drive a result came from is over. Returns what it was given.
    pub fn close_ticket(&mut self, unknown: Option<i64>) -> crate::engine::state::Progress {
        self.fence = self.fence.max(unknown.unwrap_or_default());
        let closed = self.ticket.take().filter(|_| unknown.is_none());
        closed.map(|t| t.input).unwrap_or_default()
    }

    /// Is the worker-local drive begun for `trigger` the awaited one?
    pub fn awaits_local(&self, trigger: i64) -> bool {
        self.judge(DriveReply::Local(trigger)) == Fenced::Current
    }

    /// Everything a drive decided on top of `input` has been written: its
    /// control flow up to `last_seq`, and `commands` commands.
    pub fn note_applied(
        &mut self,
        input: crate::engine::state::Progress,
        last_seq: Option<u64>,
        commands: i32,
    ) {
        let facts = self.applied.facts.max(input.facts);
        self.applied.facts = facts.max(last_seq.unwrap_or_default());
        self.applied.commands =
            self.applied.commands.max(input.commands) + u64::try_from(commands).unwrap_or_default();
    }

    /// Does the cached state lack something this server has written? The event
    /// table follows the stream with a delay. A drive from such a state would
    /// decide the same things again.
    pub fn is_behind(&self) -> bool {
        let state = self.state.as_ref();
        state.is_some_and(|s| !s.progress().covers(&self.applied))
    }
}

/// Cached orchestrator state for one execution, advanced incrementally.
#[derive(Default)]
pub struct ExecOrchState {
    /// The reconstructed workflow state (None until first built).
    pub state: Option<crate::engine::state::WorkflowState>,
    /// Highest event_id applied to `state`.
    pub last_event_id: i64,
    /// Number of events applied — compared against the live event COUNT to
    /// detect a straggler (an event with id <= last_event_id inserted late);
    /// on mismatch the cache falls back to a full rebuild for correctness.
    pub applied_count: i64,
    /// The `playbook_started` event's meta (pool segment + W3C trace routing),
    /// cached so follow-up command dispatch needn't reload the first event.
    pub routing_meta: Option<serde_json::Value>,
    /// Highest `event_id` folded into the last persisted
    /// `projection_snapshot` (noetl/ai-meta#101 block b).  A rebuild loads
    /// that snapshot + only events newer than this, so the rebuild cost is
    /// bounded by the snapshot interval instead of the whole (growing) event
    /// log — which is what OOM'd the server at scale.
    pub snapshot_version: i64,
    /// `applied_count` embodied in the last persisted `projection_snapshot`:
    /// the base of the snapshot-write interval.  The orchestrator writes a new
    /// snapshot once `applied_count - snapshot_applied_count` reaches the
    /// interval (a count of EVENTS).  `snapshot_version` cannot serve as that
    /// base: it and `last_event_id` are snowflake ids (ms timestamp << 22), so
    /// their difference is not an event count.  0 when no snapshot backs the
    /// cache (no snapshot, version-0 WAL refold, chain walk); a legacy row with
    /// no `meta.applied_count` also reads 0, which only makes the next write
    /// earlier.  Written only together with `snapshot_version`: when a
    /// rebuild is installed (seeded from the snapshot, or 0) and on a
    /// successful save; never on a failed save.
    pub snapshot_applied_count: i64,
    /// Last time the O(events) consistency `COUNT(*)` ran for this execution
    /// (noetl/ai-meta#101 block b throughput).  That count grows with the log
    /// (≈27ms at 60k events) and would dominate the hot path if run on every
    /// trigger, so it's throttled; between checks the incremental apply + the
    /// immediate `trigger_event_id`-straggler handling carry correctness.  Not
    /// serialized (in-memory only).
    pub last_count_check: Option<std::time::Instant>,
    /// Worker-driven drive (noetl/ai-meta#108 slice 3): true while an
    /// `system/orchestrate` command is dispatched to the pool but its result
    /// has not yet been applied.  Set when the scheduler dispatches, cleared
    /// when the completion is applied.  Serialises drives per execution so two
    /// near-simultaneous triggers (or the reconcile poller) don't dispatch two
    /// orchestrate commands → double-issue the same next commands.  In-memory
    /// only; a server restart re-derives the drive from the event log.
    pub orchestrate_in_flight: bool,
    /// When [`Self::orchestrate_in_flight`] was set (noetl/server#447).
    ///
    /// ⚠ Observation only — nothing reads this to decide anything. The guard is
    /// cleared on apply and nowhere else, so a drive that is never applied holds
    /// it forever; this timestamp is what lets the reconcile poller *report*
    /// that, without changing when the guard is released.
    ///
    /// Clearing the guard on age would be a semantics change (it trades a silent
    /// hang for possible duplicate work) and is deliberately NOT done here.
    pub orchestrate_in_flight_since: Option<std::time::Instant>,
    /// A trigger arrived while `orchestrate_in_flight` was set and was dropped
    /// (noetl/ai-meta#155).
    ///
    /// The in-flight guard exists so two near-simultaneous triggers do not
    /// double-issue a drive, and it returns `Ok(0)` on the loser.  But the
    /// winning drive was computed against the head as it stood when it was
    /// dispatched, so when the loser carried a *newer* head its work is simply
    /// lost: no next command is issued, and no further real event fires a
    /// trigger, so the execution sits until the 8s `RECONCILE_INTERVAL` poller
    /// notices.  Measured: a single such drop cost 8316ms on an otherwise
    /// ~1.3s/hop flow.
    ///
    /// Setting this on the drop, and re-driving when the guard clears, turns
    /// that 8s wait into an immediate re-dispatch.  In-memory only, like the
    /// guard it shadows; a server restart re-derives the drive from the log.
    pub orchestrate_retrigger_pending: bool,
    /// At least this much control flow and this many commands have been
    /// written. Nothing is decided from a state that lacks some of it.
    /// In-memory only, like the two fields below.
    pub applied: crate::engine::state::Progress,
    /// The dispatched drive whose result may be applied.
    pub ticket: Option<DriveTicket>,
    /// Highest dispatch id seen. Results up to it are void, except that of
    /// [`Self::ticket`].
    pub fence: i64,
    /// Since when `state` has lacked a row its recorded control flow needs.
    pub flow_fault_since: Option<std::time::Instant>,
    // ⚠ `consecutive_reconcile_noops` USED to live here and was removed on
    // 2026-09-24. Storing the budget in this slot was the defect: there are six
    // `orch_cache.evict` sites and each reset it to zero, so it never reached
    // the cap. It now lives in `DriveTombstones`, which survives eviction. Do
    // not re-add it here.
}

/// Per-execution chain head for the one-level event chain (RFC #115 Phase 2,
/// noetl/ai-meta#115 §4).  Maps `execution_id → event_id of the last event
/// appended to the chain`.  The event-write chokepoint
/// ([`crate::handlers::event_write::emit_events`]) reads the head as the next
/// row's `prev_event_id`, then advances it — so the per-execution events form a
/// singly-linked list walkable pointer-by-pointer, no `noetl.event` scan.
///
/// In-memory only and **no DB read on the hot path**: a cold slot (execution's
/// first event, or an execution whose earlier events were handled by a
/// different replica / before a restart) yields `None`, i.e. a chain root.
/// This shares the locality assumption the existing [`OrchStateCache`] already
/// relies on — an execution's drive is serialised on one replica — so the chain
/// is continuous for the single-writer / single-replica topology the kind gate
/// validates.  Restart-spanning repair is a Phase 3 builder concern (it
/// re-walks from a durable head); nothing reads `prev_event_id` yet, so a chain
/// restart here is additive metadata, never a regression.
/// Supplies an execution's chain head from durable storage, for the case the
/// in-memory map has never seen it.
///
/// ⚠⚠ This exists because the map is the ONLY source of the chain edge, and it is
/// per-process and non-durable. After a restart, the next event for a
/// still-running execution was therefore stamped `prev_event_id = NULL` — a second
/// chain ROOT for an execution already hours old. Measured in kind 2026-09-28:
/// **534 of 595 executions carry more than one null-prev root**, and 643,420 of
/// 645,677 rows carry no prev at all.
///
/// The downstream cost was not cosmetic. A chain store built on those rows roots
/// each partition wherever the server last restarted, and a reader of it sees a
/// running execution whose history begins there.
#[async_trait::async_trait]
pub trait ChainHeadHydrator: Send + Sync {
    /// The execution's current head (its greatest `event_id`), or `None` when the
    /// execution genuinely has no events.
    ///
    /// ⚠ Must return `None` ONLY for a genuinely empty execution. A read failure
    /// has to be distinguishable, because `None` here means "this event is the
    /// root" and stamping a root onto event 4,000 is the defect this fixes.
    /// Implementations report failure by returning [`HydrateOutcome::Failed`].
    async fn head_of(&self, execution_id: i64) -> HydrateOutcome;
}

/// What a hydration attempt produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HydrateOutcome {
    /// The execution has this head.
    Head(i64),
    /// The execution genuinely has no events, so the next one IS the root.
    Empty,
    /// The lookup failed. ⚠ NOT the same as `Empty`: the caller must not stamp a
    /// root on the strength of a failed read.
    Failed,
    /// ⚠⚠ MORE THAN ONE TIP — the chain is ALREADY broken before we got here, and
    /// this is the re-rooting defect showing up at hydration time
    /// (noetl/ai-meta#362).
    ///
    /// We still return a head, and deliberately so. The alternative on ambiguity is
    /// to stamp `prev = NULL`, which creates *another* root and makes the one thing
    /// we are trying to protect strictly worse. Linking to an existing event cannot
    /// increase the root count and reduces the tip count by one, so it is a repair,
    /// not a guess about correctness.
    ///
    /// `chosen` is the highest-id tip: deterministic, and the most likely real head
    /// since ids are minted in rough time order even though commit order is not.
    /// It is a SEPARATE variant rather than a plain `Head` so the condition is
    /// countable — a repair that looks identical to a healthy hydration is a repair
    /// nobody ever investigates.
    HeadAmbiguous { chosen: i64, tips: usize },
}

impl HydrateOutcome {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Head(_) => "head",
            Self::Empty => "empty",
            Self::Failed => "failed",
            Self::HeadAmbiguous { .. } => "head_ambiguous",
        }
    }
    /// Every label, pinned at 0 so absence never reads as zero.
    pub const ALL_LABELS: [&'static str; 5] =
        ["head", "empty", "failed", "cache_hit", "head_ambiguous"];

    /// The head to stamp, if this outcome supplies one.
    ///
    /// ⚠ `Failed` and `Empty` both yield `None` but mean opposite things, and the
    /// caller must already have distinguished them before calling this — `Empty`
    /// means "stamp a root", `Failed` means "do not stamp anything".
    pub fn head(&self) -> Option<i64> {
        match self {
            Self::Head(h) => Some(*h),
            Self::HeadAmbiguous { chosen, .. } => Some(*chosen),
            Self::Empty | Self::Failed => None,
        }
    }
}

pub struct ChainHeads {
    map: std::sync::Mutex<std::collections::HashMap<i64, i64>>,
    /// Durable fallback for a cold map. `None` → today's behaviour exactly.
    hydrator: std::sync::Mutex<Option<Arc<dyn ChainHeadHydrator>>>,
    /// Multi-replica coherence backend (RFC #115 program-scale).  `local`
    /// (default) → disabled, the `map` is the whole story (today's behavior).
    /// `nats_kv` → the head is CAS-advanced in a shared KV bucket so 2+ replicas
    /// agree, and `map` becomes a write-through cache / degraded-mode fallback.
    coherence: Arc<crate::coherence::CoherenceKv>,
}

impl Default for ChainHeads {
    fn default() -> Self {
        Self {
            map: std::sync::Mutex::new(std::collections::HashMap::new()),
            hydrator: std::sync::Mutex::new(None),
            coherence: Arc::new(crate::coherence::CoherenceKv),
        }
    }
}

impl ChainHeads {
    /// Build with a shared coherence backend (used by [`AppState::new`]).
    pub fn with_coherence(coherence: Arc<crate::coherence::CoherenceKv>) -> Self {
        Self {
            map: std::sync::Mutex::new(std::collections::HashMap::new()),
            hydrator: std::sync::Mutex::new(None),
            coherence,
        }
    }

    /// Stamp the chain link for a batch of event ids emitted (in order) for one
    /// execution, advancing the head as it goes.  Returns, for each id, the
    /// `prev_event_id` it should carry (`None` for a chain root).
    ///
    /// Under `local` this is one short `std::Mutex` critical section (no `await`
    /// held).  Under `nats_kv` the head before the batch is obtained by a KV
    /// **compare-and-swap** so concurrent emits on different replicas serialise
    /// into a single per-execution chain; the `std::Mutex` is never held across
    /// the KV `await`.
    ///
    /// An empty `event_ids` is a no-op returning an empty vec.
    pub async fn link_batch(&self, execution_id: i64, event_ids: &[i64]) -> Vec<Option<i64>> {
        if event_ids.is_empty() {
            return Vec::new();
        }
        let new_head = *event_ids.last().expect("non-empty checked above");
        if self.coherence.enabled() {
            if let crate::coherence::KvRead::Hit(prev_head) =
                self.coherence.advance_head(execution_id, new_head).await
            {
                // Write-through the local cache (best-effort; KV is the truth).
                self.map.lock().unwrap().insert(execution_id, new_head);
                crate::metrics::record_replica_coherence("chain_head", "link_batch", "kv_ok");
                return Self::prevs_from(prev_head, event_ids);
            }
            crate::metrics::record_replica_coherence("chain_head", "link_batch", "kv_unavailable");
            // Fall through to the in-process map (degraded mode == local).
        }
        // ⭐⭐ Double-checked hydration. The map is per-process and non-durable, so a
        // miss after a restart is not "this execution is new" — it is "this process
        // has not seen this execution". Stamping `None` there roots the chain at
        // whatever event happens to be next.
        //
        // ⚠ The `std::Mutex` is NEVER held across the `await`: the map is checked,
        // the lock dropped, the durable head fetched, then the lock retaken and the
        // map re-checked, because another task may have filled it meanwhile.
        let cached = { self.map.lock().unwrap().get(&execution_id).copied() };
        let head = match cached {
            Some(h) => {
                crate::metrics::record_chain_head_hydrate("cache_hit");
                Some(h)
            }
            None => {
                let hydrator = { self.hydrator.lock().unwrap().clone() };
                match hydrator {
                    None => None,
                    Some(h) => match h.head_of(execution_id).await {
                        HydrateOutcome::Head(id) => {
                            crate::metrics::record_chain_head_hydrate("head");
                            Some(id)
                        }
                        HydrateOutcome::Empty => {
                            crate::metrics::record_chain_head_hydrate("empty");
                            None
                        }
                        // ⚠ A failed read must NOT become a root. Falling back to
                        // `None` here is exactly the bug: it is indistinguishable
                        // from a genuinely-new execution. The batch still gets
                        // stamped from the map (which is a miss, so `None`) because
                        // there is nothing better to do on the write path — but the
                        // failure is counted, so a store built on these rows is not
                        // silently trusted.
                        HydrateOutcome::Failed => {
                            crate::metrics::record_chain_head_hydrate("failed");
                            None
                        }
                        // ⚠⚠ The chain already has more than one tip. Take the
                        // chosen one: the alternative is `None`, which stamps a
                        // SECOND ROOT and makes the very invariant we are defending
                        // worse (noetl/ai-meta#362). Counted under its own label so
                        // a repair is never mistaken for a healthy hydration.
                        HydrateOutcome::HeadAmbiguous { chosen, tips } => {
                            crate::metrics::record_chain_head_hydrate("head_ambiguous");
                            tracing::warn!(target: "noetl_server::state", execution_id, tips,
                                chosen, "hydrated a forked chain; linking rather than re-rooting");
                            Some(chosen)
                        }
                    },
                }
            }
        };

        let mut map = self.map.lock().unwrap();
        // Re-check: a concurrent batch for this execution may have advanced the
        // head while the await was in flight. The map wins when it has a value,
        // because it reflects writes this process has already stamped.
        let head = map.get(&execution_id).copied().or(head);
        let prevs = Self::prevs_from(head, event_ids);
        map.insert(execution_id, new_head);
        prevs
    }

    /// Install the durable fallback. `None` leaves today's behaviour untouched.
    pub fn set_hydrator(&self, hydrator: Option<Arc<dyn ChainHeadHydrator>>) {
        *self.hydrator.lock().unwrap() = hydrator;
    }

    /// Given the head *before* a batch + the batch's ids (in order), the
    /// `prev_event_id` each id carries: the first points at the prior head, each
    /// subsequent at its predecessor in the batch.
    fn prevs_from(prev_head: Option<i64>, event_ids: &[i64]) -> Vec<Option<i64>> {
        let mut head = prev_head;
        let mut prevs = Vec::with_capacity(event_ids.len());
        for &eid in event_ids {
            prevs.push(head);
            head = Some(eid);
        }
        prevs
    }

    /// Drop a terminal execution's head (frees memory + the KV entry).  Called
    /// alongside [`OrchStateCache::evict`] on the terminal-event paths.
    pub async fn evict(&self, execution_id: i64) {
        self.map.lock().unwrap().remove(&execution_id);
        if self.coherence.enabled() {
            self.coherence.evict_head(execution_id).await;
        }
    }

    /// Current head for an execution, if any.  Under `nats_kv` the coherent KV
    /// value is authoritative (any replica resolves the same head); a KV miss is
    /// a genuine cold slot, KV-unavailable degrades to the in-process map.
    pub async fn head(&self, execution_id: i64) -> Option<i64> {
        if self.coherence.enabled() {
            match self.coherence.get_head(execution_id).await {
                crate::coherence::KvRead::Hit(v) => {
                    let local_had = self.map.lock().unwrap().insert(execution_id, v).is_some();
                    crate::metrics::record_replica_coherence(
                        "chain_head",
                        "head",
                        if local_had {
                            "kv_local_hit"
                        } else {
                            "kv_remote_hit"
                        },
                    );
                    return Some(v);
                }
                crate::coherence::KvRead::Miss => {
                    crate::metrics::record_replica_coherence("chain_head", "head", "kv_miss");
                    return None;
                }
                crate::coherence::KvRead::Unavailable => {
                    crate::metrics::record_replica_coherence(
                        "chain_head",
                        "head",
                        "kv_unavailable",
                    );
                    // Fall through to local.
                }
            }
        }
        self.map.lock().unwrap().get(&execution_id).copied()
    }
}

/// Per-execution **event tail** ring for the off-server drive tail-attach
/// accelerator (noetl/ai-meta#156).  In-memory only, populated by the server at
/// the `noetl_events` publish chokepoint ([`crate::handlers::event_write::emit_events`])
/// and drained at off-server drive dispatch ([`crate::handlers::events`]).
///
/// ## Why this exists
///
/// The off-server drive's per-hop latency is today coupled to **global**
/// `noetl_events` WAL volume, not to one execution's work: the worker serves a
/// hop only once the pool-side WAL drain (one ephemeral `DeliverAll` consumer
/// racing the entire stream under one mutex) has independently pulled + indexed
/// this hop's `expected_head`.  Under load the drain lags past the worker's ~1s
/// drive-retry budget and the hop drops to the server's 8s reconcile tick — the
/// per-hop variance #156 pins.
///
/// The server is the **producer** of every event the worker needs, and stamps
/// the same `to_stream_json()` payload it publishes to `noetl_events`.  Keeping
/// the most-recent `cap` of those payloads per execution lets the dispatch carry
/// the new tail to the worker directly, so the worker advances its WAL index
/// without waiting on the drain.  The ring is the only new state; it never reads
/// the DB and holds at most `cap` events per non-terminal execution.
///
/// ## Bounded + best-effort
///
/// The ring evicts oldest-first at `cap` and is dropped wholesale on a terminal
/// event (alongside [`ChainHeads::evict`]).  It is an **accelerator, not a source
/// of truth**: the worker's WAL index + drain remain authoritative.  If the
/// attached tail is insufficient to complete the chain to genesis (a gap, or a
/// post-restart cold worker index whose genesis predates the ring), the worker's
/// build is `Incomplete` and falls through to exactly today's retry/drain/
/// reconcile path — so correctness is preserved, worst case equals today.
#[derive(Default)]
pub struct ChainTails {
    map: std::sync::Mutex<
        std::collections::HashMap<i64, std::collections::VecDeque<serde_json::Value>>,
    >,
}

impl ChainTails {
    /// Append the just-published `noetl_events` payloads for one execution,
    /// evicting oldest-first so the ring never exceeds `cap`.  `cap == 0` is a
    /// no-op (the accelerator stays disabled regardless of the flag).  Called from
    /// the publish branch of the event-write chokepoint, in emit order.
    pub fn push(&self, execution_id: i64, payloads: &[serde_json::Value], cap: usize) {
        if cap == 0 || payloads.is_empty() {
            return;
        }
        let mut map = self.map.lock().unwrap();
        let ring = map.entry(execution_id).or_default();
        for p in payloads {
            ring.push_back(p.clone());
        }
        while ring.len() > cap {
            ring.pop_front();
        }
    }

    /// Snapshot the current tail for an execution (oldest→newest), or an empty
    /// vec when nothing is buffered.  Cloned out under the lock so the caller can
    /// attach it to the dispatch without holding the mutex across an `await`.
    pub fn snapshot(&self, execution_id: i64) -> Vec<serde_json::Value> {
        self.map
            .lock()
            .unwrap()
            .get(&execution_id)
            .map(|ring| ring.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Drop a terminal execution's ring — frees memory.  Called alongside
    /// [`ChainHeads::evict`] on the terminal-event paths.
    pub fn evict(&self, execution_id: i64) {
        self.map.lock().unwrap().remove(&execution_id);
    }
}

/// Where a worker-local drive claim stands (noetl/ai-meta#558).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalDrivePhase {
    /// The completion arrived marked for local drive; `begin` has not.
    Claimed,
    /// `begin` handed the drive input to the worker; the in-flight guard is held.
    Driving,
    /// Applied, aborted or refused.  Kept briefly so a late trigger for the same
    /// event (the materializer's post-write trigger under publish-only) does not
    /// dispatch a redundant system-pool drive.
    Done,
}

/// Worker-local drive claims, keyed by the trigger (`command.completed`)
/// event id (noetl/ai-meta#558).
///
/// The table only ever SUPPRESSES a trigger; it never drives.  Every path out of
/// it ends in either the worker's `apply` or today's dispatch:
/// - `Claimed` suppresses for `ttl`; past that it lapses and the trigger runs.
/// - `Driving` suppresses until the entry is moved on; the orchestrate in-flight
///   guard `begin` took bounds it (its 40 s stale expiry + the reconcile poller).
/// - `Done` suppresses for [`LocalDriveClaims::DONE_TTL`], then is collected.
#[derive(Default)]
pub struct LocalDriveClaims {
    map: std::sync::Mutex<
        std::collections::HashMap<i64, (i64, LocalDrivePhase, std::time::Instant)>,
    >,
}

impl LocalDriveClaims {
    /// How long a finished entry keeps suppressing a late trigger.
    pub const DONE_TTL: std::time::Duration = std::time::Duration::from_secs(60);
    /// Entries are swept on insert once the table is at least this large.
    const SWEEP_AT: usize = 1024;

    /// Record that `trigger_event_id` (a `command.completed` of `execution_id`)
    /// will be driven by the worker that produced it.
    pub fn claim(&self, trigger_event_id: i64, execution_id: i64, ttl: std::time::Duration) {
        let mut map = self.map.lock().unwrap();
        if map.len() >= Self::SWEEP_AT {
            Self::sweep(&mut map, ttl);
        }
        map.insert(
            trigger_event_id,
            (
                execution_id,
                LocalDrivePhase::Claimed,
                std::time::Instant::now(),
            ),
        );
    }

    /// True when a trigger for this event must be skipped.
    pub fn suppresses(&self, trigger_event_id: i64, ttl: std::time::Duration) -> bool {
        let map = self.map.lock().unwrap();
        match map.get(&trigger_event_id) {
            Some((_, LocalDrivePhase::Claimed, at)) => at.elapsed() < ttl,
            Some((_, LocalDrivePhase::Driving, _)) => true,
            Some((_, LocalDrivePhase::Done, at)) => at.elapsed() < Self::DONE_TTL,
            None => false,
        }
    }

    /// `begin`: move a live `Claimed` entry to `Driving`.  Returns the claim's
    /// execution id, or `None` when there is no claim to take (never claimed,
    /// already taken, or done) — the caller then falls back.
    pub fn begin(&self, trigger_event_id: i64) -> Option<i64> {
        let mut map = self.map.lock().unwrap();
        match map.get_mut(&trigger_event_id) {
            Some(entry) if entry.1 == LocalDrivePhase::Claimed => {
                entry.1 = LocalDrivePhase::Driving;
                entry.2 = std::time::Instant::now();
                Some(entry.0)
            }
            _ => None,
        }
    }

    /// The phase of an entry, if any (tests + `apply` validation).
    pub fn phase(&self, trigger_event_id: i64) -> Option<LocalDrivePhase> {
        self.map.lock().unwrap().get(&trigger_event_id).map(|e| e.1)
    }

    /// Mark an entry finished (applied, aborted or refused).
    pub fn done(&self, trigger_event_id: i64, execution_id: i64) {
        self.map.lock().unwrap().insert(
            trigger_event_id,
            (
                execution_id,
                LocalDrivePhase::Done,
                std::time::Instant::now(),
            ),
        );
    }

    fn sweep(
        map: &mut std::collections::HashMap<i64, (i64, LocalDrivePhase, std::time::Instant)>,
        ttl: std::time::Duration,
    ) {
        map.retain(|_, (_, phase, at)| match phase {
            LocalDrivePhase::Claimed => at.elapsed() < ttl,
            // A Driving entry older than the in-flight guard's stale window is
            // abandoned (the guard itself has expired by then).
            LocalDrivePhase::Driving => at.elapsed() < std::time::Duration::from_secs(120),
            LocalDrivePhase::Done => at.elapsed() < Self::DONE_TTL,
        });
    }

    /// Take every abandoned entry (noetl/ai-meta#561): a `Claimed` older than
    /// `claim_ttl` (the worker never called `begin`) or a `Driving` older than
    /// `drive_deadline` (it never applied or aborted).  Each is moved to `Done`, so
    /// a late `begin`/`apply` from that worker is refused, and returned as
    /// `(trigger_event_id, execution_id, was_driving)` for the caller to drive.
    pub fn take_abandoned(
        &self,
        claim_ttl: std::time::Duration,
        drive_deadline: std::time::Duration,
    ) -> Vec<(i64, i64, bool)> {
        let mut map = self.map.lock().unwrap();
        let mut out = Vec::new();
        for (trigger, entry) in map.iter_mut() {
            let abandoned = match entry.1 {
                LocalDrivePhase::Claimed => entry.2.elapsed() >= claim_ttl,
                LocalDrivePhase::Driving => entry.2.elapsed() >= drive_deadline,
                LocalDrivePhase::Done => false,
            };
            if abandoned {
                out.push((*trigger, entry.0, entry.1 == LocalDrivePhase::Driving));
                entry.1 = LocalDrivePhase::Done;
                entry.2 = std::time::Instant::now();
            }
        }
        out
    }

    /// Entry count (metrics / tests).
    pub fn len(&self) -> usize {
        self.map.lock().unwrap().len()
    }

    /// Whether the table is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Execute-time descriptor for the stateless off-server drive edge (RFC #115
/// Phase 4 remainder).  See the [`AppState::exec_descriptors`] field doc.
///
/// `Serialize`/`Deserialize` so the multi-replica coherence backend
/// ([`crate::coherence::CoherenceKv`]) can store it in a JetStream KV bucket
/// under `NOETL_REPLICA_COHERENCE=nats_kv`.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct ExecDescriptor {
    /// The execution's catalog id (immutable for the run).  Sourced from the
    /// `playbook_started` event at execute-time instead of from a rebuilt
    /// `WorkflowState`, so the drive needn't scan `noetl.event` for it.
    pub catalog_id: i64,
    /// The `playbook_started` event's `meta` (pool segment + W3C trace) — the
    /// same shape [`crate::handlers::execute::CommandRouting::from_started_meta`]
    /// reads, cached so follow-up command dispatch needn't reload the first
    /// event.
    pub routing_meta: Option<serde_json::Value>,
    /// Set once a terminal event (cancel / finalize / playbook completed|failed)
    /// is emitted for this execution.  The stateless drive checks this first and
    /// stops re-dispatching a terminal execution — replacing the
    /// `WorkflowState::is_terminal()` guard that needed a rebuilt state.
    pub terminal: bool,
}

/// Per-execution execute-time descriptor cache for the stateless off-server
/// drive edge (RFC #115 Phase 4 remainder, noetl/ai-meta#107 step 2).  In-memory
/// only and no DB read on the hot path: seeded at execute, read by the drive,
/// terminal-stamped at the emit chokepoint.  A cold slot (e.g. a server restart
/// mid-execution) yields `None`, and the drive falls back to the server-built
/// state path for that trigger — which re-seeds the descriptor — so correctness
/// never regresses below the server-built drive.
pub struct ExecDescriptors {
    map: std::sync::Mutex<std::collections::HashMap<i64, ExecDescriptor>>,
    /// Multi-replica coherence backend (RFC #115 program-scale).  `local`
    /// (default) → disabled (today's behavior).  `nats_kv` → the descriptor is a
    /// shared KV entry so a trigger landing on a replica that didn't seed the
    /// execution resolves it (and the terminal flag) coherently instead of
    /// taking a server-built cold fallback.
    coherence: Arc<crate::coherence::CoherenceKv>,
}

impl Default for ExecDescriptors {
    fn default() -> Self {
        Self {
            map: std::sync::Mutex::new(std::collections::HashMap::new()),
            coherence: Arc::new(crate::coherence::CoherenceKv),
        }
    }
}

impl ExecDescriptors {
    /// Build with a shared coherence backend (used by [`AppState::new`]).
    pub fn with_coherence(coherence: Arc<crate::coherence::CoherenceKv>) -> Self {
        Self {
            map: std::sync::Mutex::new(std::collections::HashMap::new()),
            coherence,
        }
    }

    /// Seed `catalog_id` + `routing_meta` at execute-time (or re-seed from the
    /// server-built fallback path after a cold-descriptor drive).  Fills the
    /// load-bearing fields without clobbering a `terminal` flag a concurrent
    /// cancel may already have stamped.  Under `nats_kv` the merge also rides a
    /// KV CAS so a seed + a terminal-stamp from different replicas converge.
    pub async fn seed(
        &self,
        execution_id: i64,
        catalog_id: i64,
        routing_meta: Option<serde_json::Value>,
    ) {
        {
            let mut map = self.map.lock().unwrap();
            let e = map.entry(execution_id).or_default();
            if catalog_id != 0 {
                e.catalog_id = catalog_id;
            }
            if routing_meta.is_some() {
                e.routing_meta = routing_meta.clone();
            }
        }
        if self.coherence.enabled() {
            self.coherence
                .seed_descriptor(execution_id, catalog_id, routing_meta)
                .await;
            crate::metrics::record_replica_coherence("descriptor", "seed", "kv_ok");
        }
    }

    /// Current descriptor snapshot for an execution, if seeded.  Under `nats_kv`
    /// the coherent KV value is authoritative: a KV hit that the local map
    /// missed is a **cross-replica resolve** (`kv_remote_hit`) — the descriptor
    /// another replica seeded, found without a server-built cold fallback.  A KV
    /// miss is a genuine cold slot (never-seeded or evicted everywhere); KV
    /// unavailable degrades to the in-process map.
    pub async fn get(&self, execution_id: i64) -> Option<ExecDescriptor> {
        let local = self.map.lock().unwrap().get(&execution_id).cloned();
        if self.coherence.enabled() {
            match self.coherence.get_descriptor(execution_id).await {
                crate::coherence::KvRead::Hit(desc) => {
                    crate::metrics::record_replica_coherence(
                        "descriptor",
                        "get",
                        if local.is_some() {
                            "kv_local_hit"
                        } else {
                            "kv_remote_hit"
                        },
                    );
                    self.map.lock().unwrap().insert(execution_id, desc.clone());
                    return Some(desc);
                }
                crate::coherence::KvRead::Miss => {
                    crate::metrics::record_replica_coherence("descriptor", "get", "kv_miss");
                    return None;
                }
                crate::coherence::KvRead::Unavailable => {
                    crate::metrics::record_replica_coherence("descriptor", "get", "kv_unavailable");
                    return local;
                }
            }
        }
        local
    }

    /// Stamp the terminal flag (emit chokepoint).  Creates the slot if cold so a
    /// cancel that lands before any drive still records the stop signal.
    pub async fn mark_terminal(&self, execution_id: i64) {
        self.map
            .lock()
            .unwrap()
            .entry(execution_id)
            .or_default()
            .terminal = true;
        if self.coherence.enabled() {
            self.coherence.mark_terminal_descriptor(execution_id).await;
            crate::metrics::record_replica_coherence("descriptor", "mark_terminal", "kv_ok");
        }
    }

    /// Drop a terminal execution's descriptor (frees memory + the KV entry).
    /// Called alongside [`OrchStateCache::evict`] on the terminal paths.
    pub async fn evict(&self, execution_id: i64) {
        self.map.lock().unwrap().remove(&execution_id);
        if self.coherence.enabled() {
            self.coherence.evict_descriptor(execution_id).await;
        }
    }
}

/// Bounded set of execution ids that have already emitted a terminal event
/// (`playbook.completed` / `playbook_failed` / `playbook_cancelled`), so the
/// event-write chokepoint can keep the **exactly-one-terminal-per-execution**
/// invariant under the duplicate-finalize race (noetl/ai-meta#118).
///
/// The race: under `NOETL_STATE_BUILDER=offserver` + `PUBLISH_ONLY` on a
/// **single replica**, a high-concurrency fan-out can drive the same execution
/// to terminal twice — the first drive emits the terminal event (chain-linked to
/// the head) and then evicts the chain head + descriptor; a straggler/late
/// trigger then falls through to the server-built path, rebuilds from the
/// materialized WAL that *hasn't caught up* (so the rebuilt state isn't terminal
/// yet — the materializer-lag window), drives again, and emits a SECOND terminal
/// event.  That second event reaches [`ChainHeads::link_batch`] after the head
/// was evicted → `prev_event_id = NULL` → a second chain root (the orphan), and
/// the off-server spine walk then can't reach it → a benign `event_scan`
/// fallback.  Multi-replica execution-affinity (noetl/ai-meta#116) already
/// serialises every finalize to the owning replica, so it never forks — this
/// guard is the single-replica equivalent: the first terminal wins, any later
/// terminal for the same execution is suppressed at the chokepoint *before* it
/// touches the chain.
///
/// In-memory + **bounded** (FIFO eviction past `capacity`) so it never
/// reintroduces the unbounded per-execution growth RFC #115 Phase 6 removed: the
/// only window that matters is the straggler + materializer-lag horizon
/// (seconds), so a few thousand recent ids is ample.  Process-local, like the
/// sibling [`OrchStateCache`] / [`ExecDescriptors`] in-memory maps — multi-replica
/// correctness comes from affinity, not from sharing this set.  A server restart
/// drops the set, but a post-restart straggler is then caught by the
/// server-built terminal guard (the rebuilt state is terminal once the WAL has
/// materialized), so correctness never regresses below today.
pub struct FinalizedGuard {
    inner: std::sync::Mutex<FinalizedInner>,
    capacity: usize,
}

struct FinalizedInner {
    set: std::collections::HashSet<i64>,
    queue: std::collections::VecDeque<i64>,
}

impl Default for FinalizedGuard {
    fn default() -> Self {
        // 8192 recent finalized executions — far past the straggler /
        // materializer-lag horizon, trivially small in memory (≈64 KiB of i64s).
        Self::new(8192)
    }
}

impl FinalizedGuard {
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: std::sync::Mutex::new(FinalizedInner {
                set: std::collections::HashSet::new(),
                queue: std::collections::VecDeque::new(),
            }),
            capacity,
        }
    }

    /// Record `execution_id` as finalized.  Returns `true` when it was **newly**
    /// inserted — i.e. this is the FIRST terminal event for the execution and the
    /// caller should write it.  Returns `false` when the execution was already
    /// finalized — a DUPLICATE terminal the caller must suppress so it can't
    /// orphan the chain.  FIFO-evicts the oldest id once `capacity` is exceeded.
    pub fn mark(&self, execution_id: i64) -> bool {
        let mut g = self.inner.lock().unwrap();
        if !g.set.insert(execution_id) {
            return false;
        }
        g.queue.push_back(execution_id);
        while g.queue.len() > self.capacity {
            if let Some(old) = g.queue.pop_front() {
                g.set.remove(&old);
            }
        }
        true
    }

    /// True if a terminal event has already been recorded for `execution_id`
    /// (within the bounded window).  Test/observability helper; the write path
    /// uses [`Self::mark`] for the atomic check-and-record.
    pub fn contains(&self, execution_id: i64) -> bool {
        self.inner.lock().unwrap().set.contains(&execution_id)
    }
}

/// Why an execution must not be re-driven.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TombstoneReason {
    /// A terminal event was written for it.
    Terminal,
    /// The reconcile poller hit `NOETL_RECONCILE_MAX_NOOPS` without progress.
    GaveUp,
}

/// Execution ids that must not be re-driven, and why — **state that outlives
/// the thing it describes**.
///
/// ⚠⚠ This exists because noetl/ai-meta#315 had two defects of exactly one
/// shape: the fact was stored inside the structure that gets evicted, so
/// evicting destroyed the fact.
///
/// 1. **Terminality.** `ExecDescriptor.terminal` was the only terminal guard,
///    and the terminal event **evicted the descriptor**. A later cold slot
///    re-seeded it with `terminal: false`, because a re-seed cannot know. The
///    flag was destroyed by the very event that set it, so the guard could
///    never fire again. Measured in prod: `stateless_terminal_skip` at **7
///    cumulative, delta +0** over 23 minutes, while executions carrying a
///    non-null `completed_at` were re-driven ~30x/hour.
///
/// 2. **The give-up budget.** `consecutive_reconcile_noops` lived in the
///    orch_cache slot, and give-up **evicted that slot**. The next
///    `orch_cache.entry` recreated it at zero, so give-up was a *sawtooth, not a
///    halt*: 225 polls x 8s ≈ 30 min, one give-up, budget back to zero, forever.
///    Measured in prod: **0.17 give-ups/min against 15.9 retries/min**, and 32
///    of 43 executions still being re-driven **14 hours** later.
///
/// Bounded on purpose. The eviction those defects performed was not pointless —
/// it was there to stop `orch_cache` growing without limit (#315's own title).
/// A tombstone is one `i64` and one enum, so a large cap is cheap, and FIFO
/// eviction keeps it bounded regardless.
///
/// ⚠ The self-heal the give-up comment promised is **preserved and made
/// deliberate**: a drive carrying a real `trigger_event_id` clears the
/// tombstone, so a later real event resumes the execution. A poller tick (which
/// passes `i64::MAX`) does not.
pub struct DriveTombstones {
    inner: std::sync::Mutex<(
        std::collections::HashMap<i64, TombstoneReason>,
        std::collections::VecDeque<i64>,
    )>,
    /// Consecutive-no-progress budgets, OUTSIDE the evictable orch_cache slot:
    /// the count, and when the streak began (noetl/ai-meta#315 — see
    /// [`Self::quiet_for`]).
    budgets: std::sync::Mutex<std::collections::HashMap<i64, (u32, std::time::Instant)>>,
    cap: usize,
}

impl Default for DriveTombstones {
    fn default() -> Self {
        Self::with_capacity(50_000)
    }
}

impl DriveTombstones {
    pub fn with_capacity(cap: usize) -> Self {
        Self {
            inner: std::sync::Mutex::new((
                std::collections::HashMap::new(),
                std::collections::VecDeque::new(),
            )),
            budgets: std::sync::Mutex::new(std::collections::HashMap::new()),
            cap: cap.max(1),
        }
    }

    /// Record that this execution must not be re-driven.
    pub fn mark(&self, execution_id: i64, reason: TombstoneReason) {
        // The budget has done its job; free it.
        self.budgets.lock().unwrap().remove(&execution_id);
        let mut g = self.inner.lock().unwrap();
        if g.0.insert(execution_id, reason).is_none() {
            g.1.push_back(execution_id);
            while g.1.len() > self.cap {
                if let Some(old) = g.1.pop_front() {
                    g.0.remove(&old);
                }
            }
        }
    }

    pub fn get(&self, execution_id: i64) -> Option<TombstoneReason> {
        self.inner.lock().unwrap().0.get(&execution_id).copied()
    }

    /// Deliberate self-heal: a real event resumes the execution.
    ///
    /// ⚠⚠ This drops the TOMBSTONE and deliberately leaves the BUDGET alone.
    /// It used to remove the budget too, and that made the cap unreachable for
    /// exactly the population it exists to bound — the third place this same
    /// defect hid. `dispatch_offserver_stateless_drive` calls this for EVERY
    /// real event, as the `else if` condition, so a single event anywhere in a
    /// 225-poll window reset the count to zero. Measured in prod 2026-09-24,
    /// 34 minutes after shipping noetl/ai-meta#462: `retrigger_recorded` ran at
    /// 79.6/min across ~101 in-flight executions — one real event per
    /// execution every ~76s against a budget needing 1800s of quiet. giveup
    /// stayed 0 and offserver_retry held 24.7/min, its pre-deploy rate.
    ///
    /// A real event is not progress. Progress is an APPLIED drive, and that
    /// already zeroes the budget via `reconcile_decision(advanced = true)`.
    /// An execution that keeps receiving events and still never advances is
    /// precisely what the cap is for.
    pub fn clear(&self, execution_id: i64) -> bool {
        let mut g = self.inner.lock().unwrap();
        if g.0.remove(&execution_id).is_some() {
            g.1.retain(|id| *id != execution_id);
            return true;
        }
        false
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap().0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The consecutive-no-progress budget for an execution.
    ///
    /// ⚠⚠ This lives HERE, not in the orch_cache slot, and that is the whole
    /// point. `consecutive_reconcile_noops` used to be a field on
    /// `ExecOrchState` — inside the slot — and there are **six**
    /// `orch_cache.evict` sites. Every one of them reset the budget to zero, so
    /// it could never reach the cap and the give-up never fired.
    ///
    /// Measured in production on 2026-09-24, 47 minutes after deploying the
    /// tombstone fix that hangs off give-up:
    ///
    /// ```text
    /// 05:39  giveup=0  tombstone=0  offserver_retry=473
    /// 05:54  giveup=0  tombstone=0  offserver_retry=787     (~21/min, unchanged)
    /// ```
    ///
    /// The cap was due at ~05:42 and did not fire. Moving the *record* of a
    /// give-up out of the slot was necessary but insufficient while the *budget*
    /// that triggers it still lived inside.
    pub fn noops(&self, execution_id: i64) -> u32 {
        self.budgets
            .lock()
            .unwrap()
            .get(&execution_id)
            .map_or(0, |b| b.0)
    }

    /// How long this execution's no-progress streak has lasted, in wall-clock
    /// time. `None` when it has none.
    ///
    /// ⚠ noetl/ai-meta#315. The cap counts POLLS, and "225 polls ≈ 30 min"
    /// holds only while a tick takes 8 s. The poller awaits every drive in
    /// series, so slow drives stretch the tick: measured on prod 2026-09-24 at
    /// ~299 s, which made the cap ~18.7 h. The streak's age is what the cap
    /// meant all along.
    pub fn quiet_for(&self, execution_id: i64) -> Option<std::time::Duration> {
        self.budgets
            .lock()
            .unwrap()
            .get(&execution_id)
            .map(|b| b.1.elapsed())
    }

    /// Store the budget, bounded the same way the tombstones are.
    pub fn set_noops(&self, execution_id: i64, n: u32) {
        let mut g = self.budgets.lock().unwrap();
        if n == 0 {
            g.remove(&execution_id);
            return;
        }
        if g.len() >= self.cap && !g.contains_key(&execution_id) {
            // Bounded: drop an arbitrary entry rather than grow without limit.
            if let Some(k) = g.keys().next().copied() {
                g.remove(&k);
            }
        }
        // The streak's start is kept across increments: it is when the streak
        // BEGAN that the time cap measures from.
        let since = g
            .get(&execution_id)
            .map_or_else(std::time::Instant::now, |b| b.1);
        g.insert(execution_id, (n, since));
    }

    pub fn budget_len(&self) -> usize {
        self.budgets.lock().unwrap().len()
    }
}

/// Per-execution orchestrator state cache.  The outer `std::Mutex` guards a
/// short get-or-insert; the inner per-execution `tokio::Mutex` is held across
/// the orchestrator's DB round-trips so a single execution's triggers serialise
/// (different executions never contend).
#[derive(Default)]
pub struct OrchStateCache {
    map: std::sync::Mutex<std::collections::HashMap<i64, Arc<tokio::sync::Mutex<ExecOrchState>>>>,
}

impl OrchStateCache {
    /// Get (or create) the per-execution state slot.
    pub fn entry(&self, execution_id: i64) -> Arc<tokio::sync::Mutex<ExecOrchState>> {
        self.map
            .lock()
            .unwrap()
            .entry(execution_id)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(ExecOrchState::default())))
            .clone()
    }

    /// Drop a terminal execution's cached state (frees memory).
    pub fn evict(&self, execution_id: i64) {
        self.map.lock().unwrap().remove(&execution_id);
    }

    /// Snapshot of the currently-cached (i.e. non-terminal, not-yet-evicted)
    /// execution ids.  The background reconcile poller iterates these to
    /// force-advance any execution that got stuck — e.g. a cursor that missed a
    /// non-triggering straggler and stopped emitting events, so no trigger would
    /// otherwise retry.  Cheap: a short lock + clone of the keys.
    pub fn active_executions(&self) -> Vec<i64> {
        self.map.lock().unwrap().keys().copied().collect()
    }
}

impl AppState {
    /// Create a new application state.
    ///
    /// # Arguments
    ///
    /// * `db` - Legacy database connection pool (kept for handlers
    ///   not yet migrated to [`Self::pools`] — see field doc).
    /// * `pools` - Sharded pool map.  In single-pool fallback
    ///   mode this is constructed from the same `db` connection
    ///   via [`DbPoolMap::new`] with an empty [`crate::config::ShardingConfig`];
    ///   callers should use [`AppState::new_legacy`] when they
    ///   don't have a separate `ShardingConfig` to pass.
    /// * `config` - Application configuration
    ///
    /// Reads `server_machine_id` from `config.server_machine_id`
    /// (envy: `NOETL_SERVER_MACHINE_ID`).  When unset, derives a
    /// 10-bit id from the process hostname via FNV-1a — fine for
    /// local dev; the deployment manifest should set the env var
    /// explicitly per replica in production.
    ///
    /// # Returns
    ///
    /// A new `AppState` instance.
    ///
    /// # Panics
    ///
    /// Panics if the configured `server_machine_id` exceeds the
    /// 10-bit max (1023).  The caller should validate at
    /// config-load time; this is the last-resort guard.
    pub fn new(db: DbPool, pools: DbPoolMap, config: AppConfig) -> Self {
        let machine_id = config.server_machine_id.unwrap_or_else(|| {
            let hostname = std::env::var("HOSTNAME")
                .or_else(|_| std::env::var("COMPUTERNAME"))
                .unwrap_or_else(|_| "noetl-server-local".to_string());
            derive_machine_id(&hostname)
        });
        let snowflake = SnowflakeGenerator::new(machine_id)
            .expect("server_machine_id must fit in 10 bits; validate config at startup");
        tracing::info!(
            machine_id = snowflake.machine_id(),
            source = if config.server_machine_id.is_some() {
                "NOETL_SERVER_MACHINE_ID"
            } else {
                "derived from HOSTNAME"
            },
            "Snowflake generator initialized"
        );

        // Phase F R2: shard configuration.  Single-shard default
        // (no enforcement) when neither env var is set — that
        // keeps current single-replica deployments working
        // without any change.  Validation: shard_index <
        // shard_count must hold; startup panics otherwise so we
        // fail fast on a config bug rather than silently
        // mis-routing requests.
        let shard_count = config.shard_count.unwrap_or(1);
        // noetl/ai-meta#116: derive shard_index from the pod's hostname ordinal
        // (StatefulSet `name-N`) when asked, so one manifest with identical env
        // gives each pod a distinct shard.  An explicit NOETL_SHARD_INDEX always
        // wins; a hostname with no trailing ordinal falls back to 0.
        let shard_index = config.shard_index.unwrap_or_else(|| {
            if config.shard_index_from_hostname {
                let hostname = std::env::var("HOSTNAME")
                    .or_else(|_| std::env::var("COMPUTERNAME"))
                    .unwrap_or_default();
                crate::affinity::shard_index_from_hostname(&hostname).unwrap_or(0)
            } else {
                0
            }
        });
        let shard = ShardConfig::new(shard_index, shard_count).unwrap_or_else(|e| {
            panic!("invalid shard config (NOETL_SHARD_INDEX / NOETL_SHARD_COUNT): {e}")
        });
        tracing::info!(
            shard_index = shard.shard_index,
            shard_count = shard.shard_count,
            sharding_enabled = shard.shard_count > 1,
            source = if config.shard_index.is_some() || config.shard_count.is_some() {
                "NOETL_SHARD_INDEX / NOETL_SHARD_COUNT"
            } else {
                "default (no sharding)"
            },
            "Shard configuration initialized"
        );

        let shard = Arc::new(shard);

        // Execution-affinity router (RFC noetl/ai-meta#116).  Single-owner write
        // ordering for the off-server drive: every trigger for an execution is
        // routed to the replica that `owns()` it.  Inert unless the flag is on,
        // shard_count > 1, and a peer template is set — so prod is unchanged.
        let affinity = Arc::new(crate::affinity::ExecutionAffinity::new(
            config.execution_affinity,
            config.peer_url_template.clone(),
            shard.clone(),
        ));
        tracing::info!(
            execution_affinity = config.execution_affinity,
            affinity_active = affinity.active(),
            peer_url_template = config.peer_url_template.as_deref().unwrap_or("(unset)"),
            "Execution-affinity router initialized"
        );

        // Multi-replica coherence backend (RFC #115 program-scale,
        // noetl/ai-meta#107).  `local` (default) → disabled, so `ChainHeads` +
        // Cross-replica coherence is local-only since the NATS removal — the
        // shared JetStream KV backing went with it (noetl/ai-meta#212). The seam
        // is kept; see `crate::coherence`.
        let coherence = Arc::new(crate::coherence::CoherenceKv::new());
        tracing::info!(
            replica_coherence = ?config.replica_coherence,
            coherence_enabled = coherence.enabled(),
            "Replica coherence backend initialized"
        );

        // noetl/ai-meta#194 L1 T4 — the command-bus transport, REQUIRED since
        // noetl/ai-meta#243.  An unset or dead value used to become `nats`
        // silently, which meant a server that started cleanly, published
        // nothing, and stalled every execution with no error anywhere.  Failing
        // at startup is the point: loud, immediate, and it names the fix.
        let command_bus_mode = match crate::command_bus::CommandBusMode::from_env_value(
            config.command_bus.as_deref().unwrap_or(""),
        ) {
            Ok(m) => m,
            Err(e) => {
                // `AppState::new` returns Self, so the fail-fast is a logged
                // panic: the pod CrashLoopBackOffs with an actionable message
                // instead of serving traffic it cannot dispatch.  Loud and
                // recoverable by fixing the env — which is the entire point of
                // noetl/ai-meta#243.
                tracing::error!(error = %e, "command bus misconfigured — refusing to start");
                panic!("{e}");
            }
        };
        let ehdb_command_publisher = if command_bus_mode.publishes_ehdb() {
            let addrs = crate::command_bus::parse_writer_addrs(
                config.command_bus_writer_addrs.as_deref().unwrap_or(""),
            );
            let shard_count = config.command_shard_count.unwrap_or(1);
            if addrs.is_empty() {
                tracing::warn!(
                    ?command_bus_mode,
                    "NOETL_COMMAND_BUS selects EHDB but NOETL_COMMAND_BUS_WRITER_ADDRS is empty; \
                     EHDB command publishes will be skipped"
                );
                None
            } else {
                tracing::info!(
                    ?command_bus_mode,
                    shard_count,
                    writers = addrs.len(),
                    "EHDB command bus enabled"
                );
                Some(Arc::new(crate::command_bus::EhdbCommandPublisher::new(
                    shard_count,
                    addrs,
                )))
            }
        } else {
            None
        };

        // noetl/ai-meta#212 L1 T3 — the events-bus transport, REQUIRED since
        // noetl/ai-meta#243.  Exactly the shape of the command bus above, and for
        // the same reason: the old default `nats` meant unset, a typo and a stale
        // `nats` all produced a server that started clean and wrote the durable
        // event log nowhere.  Failing at startup is the point.
        let event_bus_mode = match crate::event_bus::EventBusMode::from_env_value(
            &std::env::var("NOETL_EVENT_BUS").unwrap_or_default(),
        ) {
            Ok(m) => m,
            Err(e) => {
                tracing::error!(error = %e, "event bus misconfigured — refusing to start");
                panic!("{e}");
            }
        };
        let ehdb_event_publisher = if event_bus_mode.publishes_ehdb() {
            let publisher = crate::event_bus::EhdbEventPublisher::from_env();
            crate::metrics::set_ehdb_event_publisher_configured(publisher.is_configured());
            // The failure/skip series are pinned unconditionally in `main`, not
            // here: this branch only runs when EHDB is selected, so pinning here
            // left them absent on exactly the configuration whose `no_transport`
            // reason needed reading (noetl/ai-meta#238).
            if publisher.is_configured() {
                tracing::info!(?event_bus_mode, "EHDB events bus enabled");
                Some(Arc::new(publisher))
            } else {
                // Loud, because in `ehdb` mode this is the difference between
                // publishing the durable event log and dropping it on the floor.
                tracing::error!(
                    ?event_bus_mode,
                    "NOETL_EVENT_BUS selects EHDB but NOETL_EVENT_BUS_WRITER_ADDRS is empty; \
                     EHDB event publishes will be skipped"
                );
                None
            }
        } else {
            None
        };

        // Built before the struct literal takes `db`.
        let chain_source = crate::db::queries::event_chain::chain_source_from_env(&db);

        Self {
            db,
            pools,
            config: Arc::new(config),
            snowflake: Arc::new(snowflake),
            command_bus_mode,
            ehdb_command_publisher,
            event_bus_mode,
            ehdb_event_publisher,
            shard,
            affinity,
            start_time: std::time::Instant::now(),
            orch_cache: Arc::new(OrchStateCache::default()),
            drive_tombstones: Arc::new(DriveTombstones::default()),
            // ⭐ Two independent gates, both default-off: NOETL_CHAIN_ADVANCE
            // (is chain-following wanted) and NOETL_CHAIN_SOURCE (where the
            // chain comes from). Either unset leaves this None and the poller
            // on today's path.
            chain_source,
            chain_heads: Arc::new(ChainHeads::with_coherence(coherence.clone())),
            chain_tails: Arc::new(ChainTails::default()),
            local_drive: Arc::new(LocalDriveClaims::default()),
            exec_descriptors: Arc::new(ExecDescriptors::with_coherence(coherence)),
            finalized_guard: Arc::new(FinalizedGuard::default()),
        }
    }

    /// Convenience constructor for tests + paths that haven't
    /// loaded a [`ShardingConfig`] yet.  Wraps the legacy `db`
    /// pool in a single-pool [`DbPoolMap`] (no per-shard pools,
    /// no separate cluster pool — the same `db` handle covers
    /// every accessor).
    ///
    /// `main.rs` uses the full [`AppState::new`] with a pool map
    /// built from [`ShardingConfig::from_env`] so the production
    /// path honors `NOETL_SHARDS` if set.  Test code that
    /// already has a `DbPool` in hand uses this shim.
    pub fn new_legacy(db: DbPool, config: AppConfig) -> Self {
        let pools = DbPoolMap::from_single_pool(db.clone());
        Self::new(db, pools, config)
    }

    /// Get the server uptime in seconds.
    pub fn uptime_seconds(&self) -> u64 {
        self.start_time.elapsed().as_secs()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ChainHeads, ChainTails, ExecDescriptors, FinalizedGuard, LocalDriveClaims, LocalDrivePhase,
    };

    // Note: Full tests require a database connection
    // These are placeholder tests for documentation

    #[test]
    fn test_uptime() {
        // AppState::new requires a real DB pool, so we can't easily test here
        // This is a documentation placeholder
    }

    // noetl/ai-meta#156: the per-execution event-tail ring is a bounded,
    // oldest-first FIFO, snapshot-able, evicted on terminal.
    #[test]
    fn local_drive_claims_lifecycle() {
        let c = LocalDriveClaims::default();
        let ttl = std::time::Duration::from_secs(5);
        assert!(!c.suppresses(1, ttl), "an unknown event never suppresses");
        assert_eq!(c.begin(1), None, "begin without a claim falls back");
        c.claim(1, 77, ttl);
        assert!(c.suppresses(1, ttl), "a live claim suppresses the trigger");
        assert_eq!(c.begin(1), Some(77));
        assert_eq!(c.begin(1), None, "a claim is taken once");
        assert!(c.suppresses(1, ttl), "a driving entry suppresses");
        c.done(1, 77);
        assert!(
            c.suppresses(1, ttl),
            "a done entry suppresses a late trigger"
        );
        assert_eq!(c.phase(1), Some(LocalDrivePhase::Done));
    }

    #[test]
    fn local_drive_take_abandoned_claimed_and_driving() {
        let c = LocalDriveClaims::default();
        let ttl = std::time::Duration::from_millis(1);
        let long = std::time::Duration::from_secs(60);
        c.claim(1, 10, ttl); // will be an abandoned Claimed
        c.claim(2, 20, ttl);
        assert_eq!(c.begin(2), Some(20)); // Driving
        c.claim(3, 30, ttl);
        c.done(3, 30); // Done: never taken
        std::thread::sleep(std::time::Duration::from_millis(5));
        // Driving within its deadline is left alone; the stale claim is taken.
        let got = c.take_abandoned(ttl, long);
        assert_eq!(got, vec![(1, 10, false)]);
        assert_eq!(c.phase(1), Some(LocalDrivePhase::Done));
        assert_eq!(c.begin(1), None, "a late begin from that worker is refused");
        // Past the drive deadline the Driving entry is taken too.
        let mut got = c.take_abandoned(ttl, ttl);
        got.sort();
        assert_eq!(got, vec![(2, 20, true)]);
        assert_eq!(c.phase(2), Some(LocalDrivePhase::Done));
        assert!(c.take_abandoned(ttl, ttl).is_empty(), "taken once");
    }

    #[test]
    fn local_drive_claim_lapses_after_ttl() {
        let c = LocalDriveClaims::default();
        let ttl = std::time::Duration::from_millis(1);
        c.claim(9, 1, ttl);
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert!(!c.suppresses(9, ttl), "a lapsed claim lets the trigger run");
        // begin on a lapsed claim still takes it: the worker is alive and asking,
        // and the in-flight guard serialises it against any trigger that ran.
        assert_eq!(c.begin(9), Some(1));
    }

    #[test]
    fn chain_tails_ring_is_bounded_fifo() {
        let tails = ChainTails::default();
        let ev = |id: i64| serde_json::json!({ "event_id": id });

        // cap == 0 → disabled, nothing buffered regardless of the flag.
        tails.push(1, &[ev(10)], 0);
        assert!(tails.snapshot(1).is_empty(), "cap 0 must buffer nothing");

        // Append within cap → snapshot is oldest→newest.
        tails.push(1, &[ev(10), ev(11)], 3);
        tails.push(1, &[ev(12)], 3);
        let ids: Vec<i64> = tails
            .snapshot(1)
            .iter()
            .map(|v| v["event_id"].as_i64().unwrap())
            .collect();
        assert_eq!(ids, vec![10, 11, 12]);

        // Exceeding cap evicts oldest-first.
        tails.push(1, &[ev(13), ev(14)], 3);
        let ids: Vec<i64> = tails
            .snapshot(1)
            .iter()
            .map(|v| v["event_id"].as_i64().unwrap())
            .collect();
        assert_eq!(ids, vec![12, 13, 14], "ring keeps the newest `cap` events");

        // Per-execution isolation.
        assert!(tails.snapshot(2).is_empty());

        // Terminal eviction frees the ring.
        tails.evict(1);
        assert!(tails.snapshot(1).is_empty());
    }

    // noetl/ai-meta#118: exactly-one-terminal-per-execution.  The chokepoint
    // calls `mark()` for every terminal event; the FIRST returns true (write it),
    // any later one returns false (suppress the duplicate before it can orphan
    // the chain).
    #[test]
    fn finalized_guard_first_terminal_wins_duplicate_suppressed() {
        let g = FinalizedGuard::new(8);
        assert!(!g.contains(7), "cold execution is not finalized");
        assert!(
            g.mark(7),
            "first terminal for an execution is newly inserted"
        );
        assert!(g.contains(7), "now recorded as finalized");
        // Every subsequent terminal for the SAME execution is a duplicate.
        assert!(!g.mark(7), "second terminal is a suppressed duplicate");
        assert!(!g.mark(7), "third terminal is still a suppressed duplicate");
        // A different execution is independent.
        assert!(
            g.mark(8),
            "a different execution's first terminal still wins"
        );
        assert!(!g.mark(8));
    }

    #[test]
    fn finalized_guard_is_bounded_fifo() {
        // Capacity 2: inserting a third id evicts the oldest, so its terminal
        // would be (correctly) treated as fresh again — acceptable because the
        // window only needs to span the seconds-long straggler horizon, far
        // inside any real capacity.  This asserts the bound holds (no unbounded
        // growth) rather than infinite memory.
        let g = FinalizedGuard::new(2);
        assert!(g.mark(1));
        assert!(g.mark(2));
        assert!(g.mark(3)); // evicts id 1 (oldest)
        assert!(!g.contains(1), "oldest id evicted past capacity");
        assert!(g.contains(2));
        assert!(g.contains(3));
        // id 1 fell out of the window, so it is seen as fresh again.
        assert!(g.mark(1), "evicted id is fresh again (bounded window)");
    }

    // RFC #115 Phase 4 remainder: the execute-time descriptor carries catalog_id
    // + routing so the off-server drive routes without rebuilding state.
    // `ChainHeads::default()` / `ExecDescriptors::default()` are
    // coherence-disabled (local), so these tests assert the in-process
    // behavior — the prod/default path the `nats_kv` backing must stay
    // bit-compatible with.
    #[tokio::test]
    async fn exec_descriptor_seed_get_and_terminal() {
        let d = ExecDescriptors::default();
        assert!(d.get(7).await.is_none(), "cold execution has no descriptor");

        d.seed(
            7,
            42,
            Some(serde_json::json!({"execution_pool": "default"})),
        )
        .await;
        let got = d.get(7).await.expect("seeded");
        assert_eq!(got.catalog_id, 42);
        assert_eq!(got.routing_meta.unwrap()["execution_pool"], "default");
        assert!(!got.terminal, "freshly seeded is not terminal");

        // A terminal stamp (emit chokepoint) flips the flag without clobbering
        // the seeded facts.
        d.mark_terminal(7).await;
        let got = d.get(7).await.expect("still present");
        assert!(got.terminal, "terminal flag set");
        assert_eq!(
            got.catalog_id, 42,
            "catalog_id preserved across terminal stamp"
        );

        d.evict(7).await;
        assert!(d.get(7).await.is_none(), "evicted");
    }

    #[tokio::test]
    async fn exec_descriptor_seed_preserves_terminal_and_does_not_zero_catalog() {
        let d = ExecDescriptors::default();
        // A cancel can stamp terminal before any drive seeded catalog_id.
        d.mark_terminal(9).await;
        // A late seed (e.g. the recovery rebuild) must keep the terminal flag and
        // must not zero catalog_id when passed 0.
        d.seed(9, 0, None).await;
        let got = d.get(9).await.expect("present");
        assert!(got.terminal, "terminal flag survives a seed");
        assert_eq!(
            got.catalog_id, 0,
            "catalog_id stays 0 (nothing real to seed yet)"
        );
        // A real seed fills catalog_id, still keeping terminal.
        d.seed(9, 55, Some(serde_json::json!({"x": 1}))).await;
        let got = d.get(9).await.expect("present");
        assert_eq!(got.catalog_id, 55);
        assert!(got.terminal);
    }

    // RFC #115 §4: the per-execution chain head turns a stream of emitted event
    // ids into a walkable singly-linked list.
    #[tokio::test]
    async fn chain_head_links_first_event_is_root() {
        let heads = ChainHeads::default();
        // First batch: the execution's first event has no predecessor (root).
        let prevs = heads.link_batch(7, &[100]).await;
        assert_eq!(prevs, vec![None], "execution's first event is a chain root");
        assert_eq!(heads.head(7).await, Some(100));
    }

    #[tokio::test]
    async fn chain_head_links_batch_in_order() {
        let heads = ChainHeads::default();
        // A multi-row batch (e.g. a cursor fan-out's N command.issued events)
        // links each row to the previous one in order; the first to the head.
        let prevs = heads.link_batch(7, &[10, 11, 12]).await;
        assert_eq!(prevs, vec![None, Some(10), Some(11)]);
        assert_eq!(
            heads.head(7).await,
            Some(12),
            "head advances to the last id"
        );
        // A following batch continues the chain from the advanced head.
        let prevs = heads.link_batch(7, &[20, 21]).await;
        assert_eq!(prevs, vec![Some(12), Some(20)]);
        assert_eq!(heads.head(7).await, Some(21));
    }

    #[tokio::test]
    async fn chain_head_is_per_execution() {
        let heads = ChainHeads::default();
        heads.link_batch(1, &[10, 11]).await;
        heads.link_batch(2, &[90]).await;
        // Distinct executions never share a head.
        assert_eq!(heads.head(1).await, Some(11));
        assert_eq!(heads.head(2).await, Some(90));
        let p1 = heads.link_batch(1, &[12]).await;
        let p2 = heads.link_batch(2, &[91]).await;
        assert_eq!(p1, vec![Some(11)]);
        assert_eq!(p2, vec![Some(90)]);
    }

    #[tokio::test]
    async fn chain_head_walk_reconstructs_full_sequence_no_gaps() {
        // Property the kind validation asserts in SQL: walking prev_event_id
        // from the head reconstructs the full per-execution sequence with no
        // gaps.  Model it over the in-memory linker.
        let heads = ChainHeads::default();
        let ids = [5_i64, 6, 7, 8, 9];
        let prevs = heads.link_batch(42, &ids).await;
        // Build the prev map the chain would persist.
        let mut prev_of = std::collections::HashMap::new();
        for (id, prev) in ids.iter().zip(&prevs) {
            prev_of.insert(*id, *prev);
        }
        // Walk backward from the head.
        let mut walked = Vec::new();
        let mut cur = heads.head(42).await;
        while let Some(id) = cur {
            walked.push(id);
            cur = prev_of.get(&id).copied().flatten();
        }
        walked.reverse();
        assert_eq!(walked, ids, "pointer walk == full emit sequence, no gaps");
    }

    #[tokio::test]
    async fn chain_head_evict_drops_state() {
        let heads = ChainHeads::default();
        heads.link_batch(7, &[10]).await;
        assert_eq!(heads.head(7).await, Some(10));
        heads.evict(7).await;
        assert_eq!(
            heads.head(7).await,
            None,
            "evicted execution starts a fresh chain"
        );
        // After eviction the next event is treated as a root again.
        let prevs = heads.link_batch(7, &[20]).await;
        assert_eq!(prevs, vec![None]);
    }

    #[tokio::test]
    async fn chain_head_empty_batch_is_noop() {
        let heads = ChainHeads::default();
        assert_eq!(heads.link_batch(7, &[]).await, Vec::<Option<i64>>::new());
        assert_eq!(heads.head(7).await, None);
    }

    /// Walk `prev_event_id` backward from `head`, returning the reconstructed
    /// sequence (root-first).  Returns `None` if the walk hits a non-genesis
    /// event whose `prev` is `NULL` — exactly the off-server `chain_walk_from`
    /// →`build_spine_to` `Incomplete` condition (the WAL-chain-incomplete loop).
    /// `genesis` is the lowest id (`playbook_started`) whose `NULL` prev is the
    /// legitimate chain root.
    fn walk_chain(
        head: Option<i64>,
        prev_of: &std::collections::HashMap<i64, Option<i64>>,
        genesis: i64,
    ) -> Option<Vec<i64>> {
        let mut walked = Vec::new();
        let mut cur = head;
        while let Some(id) = cur {
            walked.push(id);
            match prev_of.get(&id).copied().flatten() {
                Some(prev) => cur = Some(prev),
                None if id == genesis => cur = None, // reached the real root
                None => return None,                 // orphaned non-genesis head
            }
        }
        walked.reverse();
        Some(walked)
    }

    /// noetl/ai-meta#121: a `command.claimed` written through a path that
    /// bypasses the chain-link chokepoint (the gate-off in-tx claim INSERT)
    /// gets `prev_event_id = NULL` AND never advances the head, so the next
    /// event (`command.started`) links back to `command.issued`, skipping the
    /// orphaned claim.  The off-server spine walk from the orphan head then
    /// can't reach genesis → `Incomplete` → re-drive loop.  This test models
    /// the orphan (the bug) and the linked sequence (the fix), asserting the
    /// pointer walk only completes once the claim is linked.
    #[tokio::test]
    async fn chain_head_claim_orphan_vs_linked() {
        // Snowflake-ish ascending ids for one execution.
        let (started, issued, claimed, cmd_started) = (100_i64, 101, 102, 103);

        // --- BUG: command.claimed bypasses link_batch (raw in-tx INSERT). ---
        // The chokepoint links playbook_started, command.issued, then (skipping
        // the claim) command.started off the un-advanced head (= command.issued).
        let buggy = ChainHeads::default();
        let mut prev_of = std::collections::HashMap::new();
        for (id, prev) in [started, issued]
            .iter()
            .zip(buggy.link_batch(7, &[started, issued]).await)
        {
            prev_of.insert(*id, prev);
        }
        // The claim is written WITHOUT the chokepoint: NULL prev, head untouched.
        prev_of.insert(claimed, None);
        // command.started links off the still-at-`issued` head, skipping claimed.
        for (id, prev) in [cmd_started]
            .iter()
            .zip(buggy.link_batch(7, &[cmd_started]).await)
        {
            prev_of.insert(*id, prev);
        }
        assert_eq!(prev_of[&cmd_started], Some(issued), "started skips claimed");
        assert_eq!(prev_of[&claimed], None, "claimed is an orphan (NULL prev)");
        // If the orphan ever becomes the head, the off-server walk can't complete.
        assert_eq!(
            walk_chain(Some(claimed), &prev_of, started),
            None,
            "orphan claim head → WAL chain incomplete (the re-drive loop)"
        );

        // --- FIX: command.claimed flows through link_batch like every event. ---
        let fixed = ChainHeads::default();
        let mut prev_of = std::collections::HashMap::new();
        let seq = [started, issued, claimed, cmd_started];
        for (id, prev) in seq.iter().zip(fixed.link_batch(7, &seq).await) {
            prev_of.insert(*id, prev);
        }
        assert_eq!(
            prev_of[&claimed],
            Some(issued),
            "claim links to command.issued"
        );
        assert_eq!(
            prev_of[&cmd_started],
            Some(claimed),
            "started links to claim"
        );
        assert_eq!(fixed.head(7).await, Some(cmd_started));
        // The off-server spine walk now reconstructs the full sequence — complete.
        assert_eq!(
            walk_chain(fixed.head(7).await, &prev_of, started),
            Some(seq.to_vec()),
            "linked claim → off-server chain-walk completes (no re-drive loop)"
        );
    }
}
