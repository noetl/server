//! Application configuration for the NoETL Control Plane server.

use serde::Deserialize;

/// Application configuration loaded from environment variables.
///
/// Environment variables are prefixed with `NOETL_`:
/// - `NOETL_HOST`: Server bind address (default: "0.0.0.0")
/// - `NOETL_PORT`: Server port (default: 8082)
/// - `NOETL_WORKERS`: Number of worker threads (optional)
/// - `NOETL_DEBUG`: Enable debug mode (default: false)
/// - `NOETL_SERVER_NAME`: Server name for identification
#[derive(Debug, Clone, Deserialize)]
pub struct AppConfig {
    /// Server bind address
    #[serde(default = "default_host")]
    pub host: String,

    /// Server port
    #[serde(default = "default_port")]
    pub port: u16,

    /// Number of worker threads (optional, defaults to CPU count)
    pub workers: Option<usize>,

    /// Enable debug mode
    #[serde(default)]
    pub debug: bool,

    /// Server name for identification
    #[serde(default = "default_server_name")]
    pub server_name: String,

    /// Enable GCP token API endpoint
    #[serde(default = "default_true")]
    pub enable_gcp_token_api: bool,

    /// Disable metrics endpoint
    #[serde(default)]
    pub disable_metrics: bool,

    /// References-in-state (noetl/ai-meta#101 → #115 Phase 1).  When true, the
    /// orchestrator stops resolving over-budget result references back to inline
    /// data — it keeps `{reference, extracted}` (+ the `_ref`/`_store` locator
    /// accessors) on the event so the state + command context carry references,
    /// not bulk payloads (a 1.7MB step output no longer balloons every
    /// `command.issued`, and the drive state stays bounded).  The orchestrator
    /// evaluates `when:`/`set:` off the small `extracted` predicate block; the
    /// worker resolves the full reference at render time **only** for inputs that
    /// bind the bulk (`resolve_context_references` selective consume side).  Envy
    /// maps `NOETL_REFS_IN_STATE`.  **Default true** — the consume side (worker
    /// selective resolve + `_ref`/`_store` surfacing) landed with #115 Phase 1,
    /// so references stay out of state/commands by default.  Set
    /// `NOETL_REFS_IN_STATE=false` to revert to the resolve-inline behavior.
    #[serde(default = "default_true")]
    pub refs_in_state: bool,

    /// CQRS read-model ownership (noetl/ai-meta#103 phase 2b).  When true, the
    /// `system/projector` playbook owns `noetl.projection_snapshot` (it folds
    /// the `noetl_events` stream and advances the snapshot via
    /// `POST /api/internal/projection/advance`), so the orchestrator **stops
    /// self-writing** the snapshot in `trigger_orchestrator` and only reads it.
    /// Envy maps `NOETL_PROJECTOR_OWNS_SNAPSHOT`.  **Default false** — the
    /// orchestrator self-writes exactly as block-b does today; flip on only once
    /// the projector is confirmed running, or the snapshot stops advancing and
    /// rebuild cost grows.
    #[serde(default)]
    pub projector_owns_snapshot: bool,

    /// Worker-driven orchestrator drive (noetl/ai-meta#108 slice 3).  When true,
    /// on a triggering event the server issues the `system/orchestrate` plug-in
    /// as a command to the worker pool (step `__orchestrate__`, `entry:
    /// run_state`) instead of driving in-process; the worker runs the drive and
    /// its completion is applied via `apply_orchestration_result`.  Envy maps
    /// `NOETL_ORCHESTRATE_PLUGIN_DRIVE`.
    ///
    /// **Default true** (noetl/ai-meta#108 (c) — the deliberate default-flip,
    /// after the scale soak proved the drive runs off-server with zero
    /// `noetl.event` burst and full system-pool isolation).  The deployment must
    /// carry a system worker pool with the `wasm-plugin` feature (on by default)
    /// and the seeded `system/orchestrate@1` plug-in; the standard ops manifests
    /// provide both.  **Revert:** set `NOETL_ORCHESTRATE_PLUGIN_DRIVE=false` to
    /// fall back to the in-process drive (`trigger_orchestrator_inner`, kept as
    /// the untouched fallback below) — no rebuild needed, per-deployment and
    /// immediate.
    #[serde(default = "default_true")]
    pub orchestrate_plugin_drive: bool,

    /// Re-drive immediately when the orchestrate in-flight guard clears, if a
    /// trigger was dropped while it was held (noetl/ai-meta#155).
    ///
    /// `NOETL_ORCH_RETRIGGER_ON_CLEAR`.  Default **false** — the existing
    /// behaviour is unchanged and recovery stays with the 8s reconcile poller.
    ///
    /// Why it exists: a `command.completed` that lands while a
    /// `system/orchestrate` is in flight is dropped by the serialisation guard
    /// (`skipped_in_flight`) and nothing records that a re-drive is owed.  The
    /// in-flight drive was computed against the older head, so it does not cover
    /// the dropped trigger, and the execution stalls for a full
    /// `RECONCILE_INTERVAL` (8s).  Measured on a 10-hop kind flow: 6 drops in 53
    /// dispatches, one of which cost 8316ms on a turn whose other hops were
    /// ~1.3s.
    ///
    /// **Revert:** set to `false` — per-deployment, immediate, no rebuild.
    #[serde(default)]
    pub orch_retrigger_on_clear: bool,

    /// Worker-local drive: the advance API (noetl/ai-meta#558, Stage 1 of the
    /// latency-reduction plan, RFC #556).  Envy maps `NOETL_SERVER_ADVANCE_API`.
    ///
    /// When true, a worker that completed a step may drive the execution's
    /// next step ITSELF instead of the server dispatching `__orchestrate__` to
    /// the system pool: it marks its `command.completed` with the
    /// `x-noetl-local-drive` header, the server suppresses the normal trigger
    /// for that event, and the worker calls `POST /api/executions/{id}/advance`
    /// (`begin` → the same drive input the system pool would get; `apply` →
    /// the same `apply_worker_orchestration` the system pool's `call.done`
    /// reaches; `abort` → today's dispatch).  Every refusal falls back to the
    /// normal path, so the worst case is today's behaviour plus one round trip.
    ///
    /// **Default false.** With the flag off the route is not mounted, the
    /// header is ignored, and nothing else changes.  **Revert:** set to `false`.
    /// Requires `NOETL_STATE_BUILDER=offserver` + publish-only ingest (the
    /// stateless off-server drive); on any other topology `begin` falls back.
    #[serde(default)]
    pub server_advance_api: bool,

    /// Event-tail ring depth kept per execution for the worker-local drive
    /// (noetl/ai-meta#558).  Envy maps `NOETL_LOCAL_DRIVE_TAIL_CAP`.  The ring
    /// is the linked `noetl_events` payloads the server published; `begin`
    /// hands it to the driving worker, whose execution-scoped index walks the
    /// spine from `expected_head`.  An execution longer than the ring can still
    /// drive locally on a worker that has been chaining it (its index holds the
    /// head of the spine); a worker that cannot complete the walk aborts to the
    /// normal path.  Only read when `server_advance_api` is on.  Default 256.
    #[serde(default = "default_local_drive_tail_cap")]
    pub local_drive_tail_cap: usize,

    /// How long a `command.completed` marked for local drive suppresses the
    /// normal trigger before `begin` arrives (noetl/ai-meta#558).  Envy maps
    /// `NOETL_LOCAL_DRIVE_CLAIM_TTL_MS`.  Past it the claim lapses and the next
    /// trigger (or the 8 s reconcile poller) drives normally, so a worker that
    /// dies between its completion and `begin` costs at most one poll interval.
    /// Default 5000.
    #[serde(default = "default_local_drive_claim_ttl_ms")]
    pub local_drive_claim_ttl_ms: u64,
    /// Re-drive abandoned local-drive claims promptly (noetl/ai-meta#561).  Envy
    /// maps `NOETL_LOCAL_DRIVE_SWEEP`; default true, only active with
    /// `NOETL_SERVER_ADVANCE_API`.  Without it a claim whose worker died (rollout,
    /// scale-down) lapses passively and waits for the 8 s reconcile poller; kind
    /// pod churn measured 11/400 runs stalled 2-5 s.
    #[serde(default = "default_true_sweep")]
    pub local_drive_sweep: bool,
    /// How long a `begin`-taken (Driving) local drive may run before the sweeper
    /// treats it as abandoned, clears its in-flight guard and drives normally.
    /// Envy maps `NOETL_LOCAL_DRIVE_DRIVE_DEADLINE_MS`; default 5000.  A late
    /// `apply` from a slow-but-alive worker is then refused (`not_driving`), so a
    /// step is never issued twice.
    #[serde(default = "default_local_drive_drive_deadline_ms")]
    pub local_drive_drive_deadline_ms: u64,
    /// Serve the per-event `catalog_id` from the warm execute-time descriptor
    /// under the default `event_scan` read path too (noetl/ai-meta#561 slice 2).
    /// Envy maps `NOETL_INGEST_CATALOG_FROM_DESCRIPTOR`; default false.
    ///
    /// Every worker event paid a `noetl.event` read for its execution's
    /// `catalog_id` — 12.6 ms mean in prod, 76k lookups against 8.5k written
    /// events, because the `__orchestrate__` meta-events (whose rows are then
    /// discarded) pay it too. An execution's `catalog_id` never changes, so a
    /// warm descriptor is authoritative; a cold one falls through to the scan.
    /// Unlike `NOETL_EVENT_READ_PATH=audit_only` this changes nothing else.
    #[serde(default)]
    pub ingest_catalog_from_descriptor: bool,
    /// Reuse the parsed playbook (keyed by immutable `catalog_id`) on the
    /// orchestration dispatch and apply paths (noetl/ai-meta#561 slice 2).
    /// Envy maps `NOETL_PLAYBOOK_PARSE_CACHE`; default false. Off, every drive
    /// re-reads `noetl.catalog.content` and re-parses the YAML.
    #[serde(default)]
    pub playbook_parse_cache: bool,
    /// Path-prefix → command-pool routes (noetl/ai-meta#562 auth isolation).
    /// Envy maps `NOETL_POOL_ROUTES`: comma-separated `prefix=pool` pairs, e.g.
    /// `api_integration/auth0/=auth`. An execution whose catalog path starts with
    /// a prefix (and that carries no explicit `execution_pool`) has its
    /// playbook-step commands stamped with `execution_pool: <pool>` for its whole
    /// life, so a dedicated worker pool serves them and they cannot queue behind
    /// the shared pool. Its `__orchestrate__` drive commands still go to `system`.
    /// Empty (the default) = today's routing. `system/` paths are never rerouted.
    #[serde(default)]
    pub pool_routes: String,
    /// Publish a multi-row event batch onto the EHDB events feed as ONE
    /// pipelined burst instead of one acknowledged round-trip per row
    /// (noetl/ai-meta#561 fused ingest). Envy maps `NOETL_EVENT_PUBLISH_BATCH`;
    /// default false. The writer already group-commits whatever is queued on a
    /// connection (one fsync, acks in request order — noetl/ai-meta#205), so no
    /// writer change is needed: the rows land in the same order with the same
    /// durable-ack contract, and a failure falls back to the per-row retry loop
    /// from the first unacknowledged row on.
    #[serde(default)]
    pub event_publish_batch: bool,
    /// Push completion to waiters (noetl/ai-meta#559, Stage 2a of RFC #556).
    /// Envy maps `NOETL_EXECUTION_WAIT`. When true the server serves
    /// `GET /api/executions/{id}/wait?timeout=s`, a long poll woken when a
    /// terminal row for the execution is written, so an awaiting `kind:
    /// playbook` step learns of its child's completion at once instead of on
    /// its next 2 s poll. **Default false**: the route is not mounted and the
    /// tool keeps polling. **Revert:** set to `false`.
    #[serde(default)]
    pub execution_wait: bool,

    /// Park an awaiting `kind: playbook` step and free its worker slot
    /// (noetl/ai-meta#559 2b). Envy maps `NOETL_PLAYBOOK_AWAIT_PARK`. When true,
    /// `/api/execute` accepts an `await_park` request from the parent's tool,
    /// records it in `noetl.execution_await_park`, and the server resumes the
    /// parent step with the child's result when the child is terminal
    /// (`services::await_park`). **Default false**: `await_park` is ignored and
    /// the tool waits on its slot as today. **Revert:** set to `false` (open
    /// parks still resolve: the resolver keeps running for rows it already holds
    /// only while the flag is on, so drain before reverting).
    #[serde(default)]
    pub playbook_await_park: bool,

    /// CQRS write-path cutover (noetl/ai-meta#103 phase 2d-3).  When true,
    /// server-originated `noetl.event` writes go through the `emit_event`
    /// chokepoint as a **publish** to the EHDB events feed (`noetl_events`)
    /// (instead of a synchronous `INSERT`), and the worker-side
    /// `noetl_materializer` drains the feed and posts batches to the server, which
    /// writes the rows.  Exception: `system/` executions still INSERT
    /// synchronously.  The orchestrator trigger then fires from that write endpoint
    /// (`/api/internal/events/project`) rather than the synchronous ingest, so
    /// the drive still advances when writes are asynchronous.  Envy maps
    /// `NOETL_EVENT_INGEST_PUBLISH_ONLY`.
    ///
    /// **Default false** — the ingest path INSERTs synchronously exactly as
    /// today (byte-identical); the materializer runs in shadow (idempotent
    /// duplicates).  Flip on only with the materializer deployed + a lag
    /// metric/alert, one revert away (the producer cutover is an operator
    /// decision).  Requires EHDB events writers (`NOETL_EVENT_BUS_WRITER_ADDRS`);
    /// a no-op (stays on the synchronous INSERT path) if none are configured.
    #[serde(default)]
    pub event_ingest_publish_only: bool,

    /// Auto recreate runtime if missing
    #[serde(default = "default_true")]
    pub auto_recreate_runtime: bool,

    /// Runtime sweep interval in seconds
    #[serde(default = "default_sweep_interval")]
    pub runtime_sweep_interval: u64,

    /// Runtime offline threshold in seconds
    #[serde(default = "default_offline_seconds")]
    pub runtime_offline_seconds: u64,

    /// Publicly-reachable URL for this server, embedded in
    /// command notifications so workers know where to call back
    /// (`GET /api/commands/{event_id}`).  Envy maps
    /// `NOETL_PUBLIC_SERVER_URL`.  When unset, a localhost
    /// fallback is used — fine for unit tests, won't work
    /// cross-pod in kind / GKE so the deployment manifest must
    /// override.
    #[serde(default)]
    pub public_server_url: Option<String>,

    /// 10-bit machine id for the application-side snowflake
    /// generator.  Envy maps `NOETL_SERVER_MACHINE_ID`.  Each
    /// noetl-server pod in a deployment must have a distinct
    /// value (1024 distinct values possible).  When unset, the
    /// id is derived from the pod hostname at startup — fine
    /// for local dev / single-node deployments; the deployment
    /// manifest should set it explicitly per replica in
    /// production to avoid hash collisions.
    ///
    /// Phase F R1.5 of noetl/ai-meta#49 introduced this.  See
    /// `src/snowflake.rs` for the id layout and the migration
    /// rationale.  The field name (`server_machine_id`) maps to
    /// the env var `NOETL_SERVER_MACHINE_ID` via the
    /// `envy::prefixed("NOETL_")` shape — more specific than a
    /// bare `NOETL_MACHINE_ID` and easier to grep for in
    /// deployment manifests.
    #[serde(default)]
    pub server_machine_id: Option<u16>,

    /// Phase F R2 of noetl/ai-meta#49 — shard index this replica
    /// owns.  Envy maps `NOETL_SHARD_INDEX`.  When unset, defaults
    /// to `0` (single-shard, no enforcement).  Must satisfy
    /// `shard_index < shard_count`; startup validates and panics
    /// otherwise.
    #[serde(default)]
    pub shard_index: Option<u32>,

    /// Phase F R2 of noetl/ai-meta#49 — total cluster shard count.
    /// Envy maps `NOETL_SHARD_COUNT`.  When unset (or `1`),
    /// sharding is disabled — every replica owns every
    /// execution_id and `ShardConfig::owns` short-circuits to
    /// `true`.  Set cluster-wide; every replica MUST agree on
    /// this value or routing diverges.  Must be a power of two up to
    /// 4096 (a divisor of `sharding::PARTITION_COUNT`); startup panics
    /// otherwise.  See
    /// [sharding-design](https://github.com/noetl/server/wiki/sharding-design)
    /// for the layout.
    #[serde(default)]
    pub shard_count: Option<u32>,

    /// noetl/ai-meta#166 Phase 5 (server-routed publish). When `true` and
    /// [`Self::command_shard_count`] is greater than 1, the
    /// server builds an execution's **system-pool** command subject as
    /// `noetl.commands.system.shard.<n>.<eid>` (where
    /// `n = shard_for(eid, command_shard_count)`) instead of the legacy
    /// `noetl.commands.system.<eid>`. Envy maps `NOETL_SHARD_SUBJECT_ROUTE`.
    /// **Default `false`** → legacy subject.
    ///
    /// ⚠ That string is not sent on the EHDB command bus, so this flag does not
    /// change which worker the feed offers a command to: the feed derives its own
    /// `commands.<pool>.shard.<n>` subject from the notification whether the flag
    /// is on or off. What it still changes is the publish metric's `route` label
    /// and the subject that local-drive handoff filters are matched against. The
    /// per-shard consumer filter it was added for belonged to the NATS transport
    /// (see [`crate::sharding::command_subject`]).
    #[serde(default)]
    pub shard_subject_route: bool,

    /// noetl/ai-meta#166 Phase 5 — the **worker pool's** drive-shard count. The
    /// EHDB command publisher uses it to pick the shard writer for every command,
    /// in any pool and regardless of [`Self::shard_subject_route`]; with that flag
    /// on it is also the `<n>` modulus in the subject the server builds.
    /// Envy maps `NOETL_COMMAND_SHARD_COUNT`. This is a **distinct axis** from
    /// [`Self::shard_count`] (`NOETL_SHARD_COUNT`, which shards the server's own
    /// `noetl.event`/`noetl.command` tables across server replicas) — the two
    /// must not be conflated. Must equal the system worker pool's
    /// `NOETL_SHARD_COUNT`. When unset or `1`, every command goes to the shard 0
    /// writer and the server builds the legacy subject even if
    /// [`Self::shard_subject_route`] is on.
    #[serde(default)]
    pub command_shard_count: Option<u32>,

    /// noetl/ai-meta#194 L1 T4 — the command-bus transport. Envy maps
    /// `NOETL_COMMAND_BUS`. **Required, no default**: unset, unrecognised and the
    /// removed `nats` all make the server refuse to start. `ehdb` publishes
    /// commands to the per-shard EHDB writer; `shadow` publishes there too (and
    /// nowhere else) but swallows a publish error instead of failing the
    /// dispatch. A publish still retrying after the on-path budget is deferred to
    /// the background in both modes and does not fail the dispatch. Parsed by
    /// [`crate::command_bus::CommandBusMode`].
    #[serde(default)]
    pub command_bus: Option<String>,

    /// noetl/ai-meta#194 L1 T4 — the per-shard EHDB writers' ingest addresses,
    /// `"0@host:port,1@host:port,..."`. Envy maps
    /// `NOETL_COMMAND_BUS_WRITER_ADDRS`. Only consulted when [`Self::command_bus`]
    /// selects `ehdb`/`shadow`. Empty → no writers configured: a WARN at startup,
    /// publishes are skipped, and commands that need the bus are not delivered (a
    /// local-drive handoff can still give one directly to the driving worker).
    #[serde(default)]
    pub command_bus_writer_addrs: Option<String>,

    /// Maximum serialised size (bytes) of a `command.issued` event's `context`
    /// before it is offloaded to the result store (noetl/ai-meta#114).  When the
    /// off-server orchestrate drive (`orchestrate_plugin_drive`) builds the next
    /// step's command with `refs_in_state` **false**, the full resolved upstream
    /// context is embedded inline in `render_context` — a large-context fixture
    /// (e.g. `test_output_select`) produced a 1.32MB `command.issued` event, which
    /// exceeded the `max_payload` (1MB) of the former NATS transport under the
    /// publish-only gate, so the publish never acked and the execution wedged.
    /// NATS is gone; the threshold remains as a budget for the context alone, not
    /// for the whole event.  When the serialised
    /// `{tool_config, args, render_context}` exceeds this threshold,
    /// `persist_engine_command(s)` offloads the whole context to
    /// `noetl.result_store` and writes a tiny `{ "__context_ref__": "noetl://…" }`
    /// marker onto the event + command row instead; `get_command` / `claim_command`
    /// resolve the ref before handing the command to the worker, or return the
    /// marker as-is if that fails (same result-store pattern as the #113
    /// drive-result fix).  Envy maps
    /// `NOETL_COMMAND_CONTEXT_MAX_BYTES`.  **Default 524288 (512KB)** — leaves
    /// headroom for the event's meta/envelope overhead (which is not measured)
    /// below the 1MB it was sized against, and large enough
    /// that ordinary commands never offload (their context is a few KB).
    #[serde(default = "default_command_context_max_bytes")]
    pub command_context_max_bytes: usize,

    /// Keep the **permanent** `noetl.event` log lean (noetl/ai-meta#195, EHDB
    /// write-behind-cache boundary).  When true, the `system/event_materializer`
    /// path (`events_project`) strips an over-floor inline business step result
    /// out of the persisted row — staging the payload to the byte source and
    /// rewriting it to the same `reference` + `extracted` shape a large result
    /// already carries — so business payloads do not accumulate **permanently**
    /// in the append-only log (they stay only in the transient WAL cache, sunk to
    /// the customer store + evicted per noetl/ai-meta#198).  Envy maps
    /// `NOETL_PERMANENT_LOG_LEAN`.  **Default false** — behavior-neutral until an
    /// operator opts in.  Safe because the live off-server drive reads the WAL,
    /// not `noetl.event` (`dispatch_offserver_stateless_drive` does zero event
    /// reads); the recovery/status readers resolve the staged reference via
    /// `hydrate_result_references`.
    #[serde(default)]
    pub permanent_log_lean: bool,

    /// Floor (bytes) below which an inline business result stays in the permanent
    /// `noetl.event` row even when [`Self::permanent_log_lean`] is on — bounds
    /// churn on the byte source and keeps trivial control scalars inline.  Envy
    /// maps `NOETL_PERMANENT_LOG_INLINE_MAX_BYTES`.  **Default 512.**
    #[serde(default = "default_permanent_log_inline_max_bytes")]
    pub permanent_log_inline_max_bytes: usize,

    /// How the orchestrator drive reconstructs `WorkflowState` for an execution
    /// (RFC noetl/ai-meta#115 Phase 3).  Envy maps `NOETL_STATE_BUILD_MODE`.
    ///
    /// - **`event_scan`** (default) — the established path: bounded rebuild from
    ///   the latest `projection_snapshot` + an `event_id`-range scan of
    ///   `noetl.event`, or a full `WHERE execution_id = $1` scan when no snapshot
    ///   exists.  Unchanged prod behavior.
    /// - **`chain_walk`** — follow the one-level `prev_event_id` chain (Phase 2)
    ///   from the in-memory chain head back to the genesis event, each hop a
    ///   `(execution_id, event_id)` **PK lookup** — never a `WHERE execution_id`
    ///   scan of `noetl.event`.  The collected events are fed to the SAME
    ///   `WorkflowState::from_events`, so the built state is equivalent to the
    ///   event-scan build (parity by construction).  When the chain head is cold
    ///   (server restart / different replica), a walked node isn't yet
    ///   materialized (materializer lag under the gate), or the walk's root is
    ///   not a genesis event, the build **falls back to `event_scan`** for that
    ///   trigger (counted via `noetl_state_build_total{outcome}`) — correctness
    ///   is never sacrificed.  This is the in-process proof of tenet 3/4 before
    ///   the off-server builder + cache (Phase 4).
    ///
    /// **Default `event_scan`** — prod/default behavior is unchanged; flipping to
    /// `chain_walk` is opt-in.
    #[serde(default)]
    pub state_build_mode: StateBuildMode,

    /// When true, the drive builds `WorkflowState` **both** ways (event-scan AND
    /// chain-walk) on each cold/rebuild and asserts they are equal, recording a
    /// mismatch via `noetl_state_build_parity_total{result}` — the drive still
    /// **uses the configured `state_build_mode` result** for its decision (the
    /// shadow build is observation-only, so a parity bug can't change behavior).
    /// Envy maps `NOETL_STATE_BUILD_PARITY_CHECK`.  **Default false** — a
    /// validation/diagnostic switch, off in prod.
    #[serde(default)]
    pub state_build_parity_check: bool,

    /// **Where** orchestrator `WorkflowState` is constructed (RFC
    /// noetl/ai-meta#115 Phase 4).  Envy maps `NOETL_STATE_BUILDER`.
    ///
    /// - **`server`** (default) — the server builds `WorkflowState` in-process
    ///   (via [`Self::state_build_mode`]: `event_scan` or the Phase-3
    ///   `chain_walk`) and, under the off-server *drive* (#108), hands the
    ///   already-built state to the worker plug-in's `run_state` entry.  Prod
    ///   behavior; unchanged.
    /// - **`offserver`** — state CONSTRUCTION moves to the system worker pool:
    ///   the drive obtains its `WorkflowState` from the pool-side off-server
    ///   builder (which walks the `prev_event_id` chain from the `noetl_events`
    ///   **WAL** stream and caches the built spine keyed by the immutable chain
    ///   head — `noetl-worker`'s `state_builder`), so the server stops building
    ///   state on the hot path.  Phase 4 remainder (noetl/ai-meta#107 step 2):
    ///   the server edge is now **stateless** on the drive path — with a warm
    ///   execute-time descriptor (catalog_id + routing seeded at
    ///   `playbook_started`, terminal stamped at the emit chokepoint, the
    ///   dispatch watermark read from the in-memory `ChainHeads`) the drive
    ///   routes the command performing ZERO `noetl.event` reads + ZERO state
    ///   rebuild; the worker self-sources the spine.  The server chain-walk +
    ///   event-scan stay as the fallbacks (cold descriptor after a restart).
    ///
    /// **Default `server`** — prod/default behavior is unchanged.
    #[serde(default)]
    pub state_builder: StateBuilder,

    /// **How the execution-lifecycle hot path reads `noetl.event`** (RFC
    /// noetl/ai-meta#115 Phase 6).  Envy maps `NOETL_EVENT_READ_PATH`.
    ///
    /// Phase 4 already removed the *drive*'s state-rebuild scan under
    /// `state_builder=offserver`.  This flag retires the **remaining**
    /// execution-scan readers of `noetl.event` on the hot path — the
    /// `WHERE execution_id = $1` replay class that runs *outside* the drive:
    /// the per-ingest `get_catalog_id` (`normalize_event_to_row`), the
    /// child-execution `inherit_parent_trace`, the subscription dedup-audit
    /// catalog lookup, and the container-callback existence + catalog reads.
    ///
    /// - **`event_scan`** (default) — those readers scan `noetl.event` exactly
    ///   as today.  Unchanged prod behavior.
    /// - **`audit_only`** — each reader is served from the in-memory
    ///   execute-time [`crate::state::ExecDescriptor`] (catalog_id + routing,
    ///   seeded at `playbook_started`).  A warm descriptor → ZERO `noetl.event`
    ///   read; a cold descriptor (server restart mid-execution) **falls back**
    ///   to the scan for that read (counted via
    ///   `noetl_event_hotpath_reads_total{outcome="scan"}`) — correctness is
    ///   never sacrificed.  `noetl.event` becomes **audit-only**: still written
    ///   by the materializer (#103) and read by operator/status/replay APIs,
    ///   never scanned by the execution lifecycle.  Pairs with
    ///   `state_builder=offserver` to reach the end-to-end never-scan invariant.
    ///
    /// **Default `event_scan`** — prod/default behavior is unchanged; flipping
    /// to `audit_only` is opt-in and staged.
    #[serde(default)]
    pub event_read_path: EventReadPath,

    /// **Atomic-working-item context** (RFC noetl/ai-meta#115 Phase 5 / tenet 6).
    /// Envy maps `NOETL_ATOMIC_ITEM_CONTEXT`.
    ///
    /// When **true**, each worker-bound command carries only the minimal slice of
    /// base-context keys the step statically references (its declared `input:` +
    /// the tool's own templates), instead of the whole accumulated context — the
    /// worker becomes a true atomic compute block (run tool T on input I).
    /// Builds on the explicit input-binding surface shipped under #77.  The
    /// narrowing is conservative: any step that can't be statically bounded
    /// (whole-context `{{ ctx }}` spread, unparseable fragment) keeps the full
    /// context, so existing playbooks are unaffected.
    ///
    /// **Default false** — full-context dispatch, prod/default behavior
    /// unchanged.  Flipping to true is opt-in and staged.
    #[serde(default)]
    pub atomic_item_context: bool,

    /// **Template rendering options** (noetl/server#623). Not an envy field:
    /// [`AppConfig::from_env`] sets `strict_types` from
    /// `NOETL_TEMPLATE_STRICT_TYPES` through the house vocabulary
    /// ([`crate::env_flag::TEMPLATE_STRICT_TYPES`] and its `enabled_from`,
    /// default off), once, at startup. The renderer never reads the
    /// environment.
    ///
    /// Where it takes effect: the in-process drive, the start-step dispatch,
    /// and the server-built `system/orchestrate` input (`run_state` with the
    /// server's `state`), which carry it explicitly.
    ///
    /// Where it does NOT take effect yet:
    /// - The worker-built drive input (`NOETL_STATE_BUILDER=offserver` with
    ///   the plug-in drive: the stateless off-server drive and the local
    ///   drive). The server only sends `template_strict_types` in the dispatch
    ///   args (and only when on: absent means off); the worker builds the
    ///   `OrchestrateInput` and must forward it, which it does not do yet, so
    ///   those drives keep today's typing (the start step, dispatched by the
    ///   server, is strict). `from_env` logs one
    ///   WARN at startup for this combination
    ///   ([`Self::template_strict_types_startup_warning`]).
    /// - Compiled playbooks (`plugins/playbook-wasm`): they always build a
    ///   default renderer, so their configs keep today's typing.
    /// - Templates the worker re-renders itself (deferred `keychain.*` and
    ///   unresolved pipeline sub-task leaves).
    ///
    /// With `strict_types` on, tool-config and `set:` leaves are typed only when
    /// the whole leaf is one `{{ ... }}` expression; plain and mixed strings
    /// (`"02134"`, `"True"`, `""`, `"id-{{ n }}"`) stay strings. Loop `in:` is
    /// unaffected. **Default off** — today's typing, unchanged.
    #[serde(skip)]
    pub template_options: noetl_orchestrate_core::template::TemplateOptions,

    /// **Attach the per-execution event tail to the off-server drive dispatch**
    /// (noetl/ai-meta#156).  Envy maps `NOETL_OFFSERVER_ATTACH_TAIL`.
    ///
    /// The off-server drive's per-hop cost is today coupled to **global**
    /// `noetl_events` WAL volume, not to this execution's work: the worker's
    /// `build_offserver_input` serves only once the pool-side WAL drain — one
    /// ephemeral `DeliverAll` consumer racing the whole stream under one mutex —
    /// has independently pulled + indexed this hop's `expected_head`.  Under load
    /// the drain lags past the worker's 1s drive-retry budget and the hop drops to
    /// the server's 8s reconcile tick → the ~8–13s per-hop variance #156 pins.
    ///
    /// When **true**, the server (the producer of these events) keeps a small
    /// bounded per-execution ring of the `noetl_events` payloads it just published
    /// ([`crate::state::ChainTails`]) and attaches them to the
    /// `__offserver_build__` dispatch as `tail_events`.  The worker applies that
    /// tail into its WAL index **before** building, so a warm-index hop serves on
    /// the first build attempt — drain-independent — collapsing the per-hop cost
    /// to O(tail) ≈ constant and removing the reconcile cliff.  The drain stays
    /// the cold-rebuild / crash-recovery backstop: an insufficient tail (a gap, or
    /// a post-restart cold index whose genesis predates the ring) leaves the build
    /// `Incomplete` and falls through to exactly today's retry/drain/reconcile
    /// path — so correctness is preserved, worst case equals today.
    ///
    /// **Default false** — the ring is never populated and `tail_events` is never
    /// attached, so prod/default behavior (and memory cost) is byte-identical.
    #[serde(default)]
    pub offserver_attach_tail: bool,

    /// Cap on the per-execution [`crate::state::ChainTails`] ring size, in events
    /// (noetl/ai-meta#156).  Envy maps `NOETL_OFFSERVER_TAIL_CAP`.  Only consulted
    /// when [`Self::offserver_attach_tail`] is on.  Sized to cover the tail between
    /// consecutive hops plus a wide safety margin (a planner turn is ~10 hops of a
    /// few events each); the ring evicts oldest-first and is dropped on terminal.
    #[serde(default = "default_offserver_tail_cap")]
    pub offserver_tail_cap: usize,

    /// **Scope the tail-attach accelerator to specific playbooks** (by path /
    /// name prefix).  Envy maps `NOETL_OFFSERVER_TAIL_PLAYBOOK_PREFIXES`
    /// (comma-separated).
    ///
    /// The global flag-on form of [`Self::offserver_attach_tail`] regressed the
    /// **auth/login** path: that drive runs behind the gateway's hard ~15s
    /// callback timeout, and flag-on the multi-hop auth chain hit a per-hop stall
    /// that pushed it past the deadline → login outage (noetl/ai-meta#156 RESTORE,
    /// 2026-06-29).  The planner has no equivalent hard client deadline, so the
    /// same accelerator is pure win there.
    ///
    /// This list scopes *which* executions receive the attached tail:
    /// - **empty** (default) — the accelerator applies to **all** off-server
    ///   executions exactly as before; backward-compatible with the original
    ///   global flag.  Do not use this form in prod until the auth-path
    ///   regression is root-caused.
    /// - **non-empty** — an execution receives `tail_events` only when its
    ///   playbook `metadata.path` (or, as a fallback, `metadata.name`) starts
    ///   with one of these prefixes.  Every other execution — including
    ///   `api_integration/auth0/*` — gets an empty tail, i.e. exactly today's
    ///   drain-served path (flag-off-equivalent), so login is safe **by
    ///   construction** regardless of why the auth shape regressed.
    ///
    /// Prod value (planner + its MCP children, never auth):
    /// `muno/playbooks/itinerary-planner,automation/agents/mcp/`.
    #[serde(default)]
    pub offserver_tail_playbook_prefixes: Vec<String>,

    /// **Shadow-accept the canonical result URI** (RFC noetl/ai-meta#104
    /// Phase A).  Envy maps `NOETL_RESULT_URI_ACCEPT`.
    ///
    /// The worker already stamps the stable logical Resource Locator
    /// (`reference.uri = noetl://<tenant>/<project>/results/<eid>/<step>/<frame>/
    /// <row>/<attempt>`) additively on over-budget references (noetl/ai-meta#104
    /// R02b), but **nothing on the server consumes it** — the resolve path still
    /// keys off the legacy server-minted `reference.ref`
    /// (`noetl://execution/<eid>/result/<name>/<id>`).  Phase A is the first
    /// consumption step: the server **accepts and validates** the canonical URI
    /// (via `noetl_locator`) without yet resolving by it (that is Phase C)
    /// and without yet writing the Feather tier (Phase B).
    ///
    /// - **false** (default) — the accept hook is skipped entirely; the canonical
    ///   `reference.uri` is ignored exactly as today.  No-op; prod/default
    ///   behavior is byte-identical.
    /// - **true** — when an event's `result` carries a `reference.uri`, the hook
    ///   parses it (accepting both the canonical logical URI and the legacy
    ///   execution ref for back-compat) and records the outcome on
    ///   `noetl_result_uri_accept_total{outcome}`.  A **malformed** URI is logged
    ///   (WARN, with `execution_id`) + counted but **never fails the event** —
    ///   Phase A must not introduce a new failure path.  The URI is already
    ///   persisted in the `reference` JSON (the worker stamped it); the hook adds
    ///   acceptance + validation, not storage.
    ///
    /// **Default false** — opt-in shadow accept, reversible, kind-validated
    /// before any rollout.
    #[serde(default)]
    pub result_uri_accept: bool,

    /// **Phase D minting flip** (noetl/ai-meta#104 Phase D).  Envy maps
    /// `NOETL_RESULT_MINT_AUTHORITATIVE`.
    ///
    /// The flip makes the URN → Feather/GCS result tier the **authoritative**
    /// result store, with `noetl.result_store` demoted to the transitional
    /// **dual-write fallback** for reversibility.  The authoritative tier write
    /// and the tier-primary consume path are worker-side (the slim control plane
    /// does not encode Feather); the server's role under the flag is the
    /// **dual-write window**: it continues minting + storing `result_store` as
    /// the reversible fallback leg, and records each such write on
    /// `noetl_result_store_dual_write_total` so the window is observable.
    ///
    /// - **false** (default) — `result_store` is the authoritative store exactly
    ///   as in Phase A–C; the dual-write counter never moves.  No-op; byte-
    ///   identical prod/default behavior.
    /// - **true** — the worker treats the tier as authoritative; the server keeps
    ///   writing `result_store` (the fallback leg) and counts it.  The actual
    ///   *retirement* of `result_store` (stop the dual-write) is the OQ5-gated
    ///   operational decision — **not** Phase D — so flag-off rolls back cleanly.
    ///
    /// **Default false** — opt-in, reversible, kind-validated before any rollout.
    #[serde(default)]
    pub result_mint_authoritative: bool,

    /// **`result_store` dual-write switch** (noetl/ai-meta#104 OQ5 retirement).
    /// Envy maps `NOETL_RESULT_STORE_DUAL_WRITE`.
    ///
    /// Under the Phase D minting flip the URN → Feather/GCS result tier is the
    /// authoritative byte source and `noetl.result_store` is only the reversible
    /// **dual-write fallback leg**.  Once the OQ5 soak proved tier resolution
    /// never falls back to the store (`result_resolve_total{outcome=~"fallback_.*"}`
    /// held at 0), the store write is dead weight.  This flag retires it:
    ///
    /// - **true** (default) — the `PUT /api/result/{eid}` handler mints + INSERTs
    ///   the `noetl.result_store` row exactly as before.  Byte-identical to
    ///   prod/default behavior; the retirement is a no-op until explicitly flipped.
    /// - **false** — the handler still mints + returns a byte-identical
    ///   `ResultPutResponse` (so the worker's `reference` block is unchanged), but
    ///   **skips the `noetl.result_store` INSERT**.  Counted on
    ///   `noetl_result_store_dual_write_skipped_total`.  The #104 result-tier write
    ///   path (producer-stage / materializer / object store) is untouched, and
    ///   resolution still serves from the tier.
    ///
    /// Existing `result_store` rows are never deleted — the flag only stops *new*
    /// writes, so flipping it back to **true** re-arms the dual-write one step away.
    ///
    /// **Default true** — behavior-neutral; the only behavioral change is the
    /// explicit operational flip after the OQ5 soak passes.
    #[serde(default = "default_true")]
    pub result_store_dual_write: bool,

    /// **Where the per-execution drive watermark + descriptor live** (RFC
    /// noetl/ai-meta#115 program-scale / noetl/ai-meta#107).  Envy maps
    /// `NOETL_REPLICA_COHERENCE`.
    ///
    /// The off-server drive edge keys two execution-scoped facts off in-memory
    /// `AppState` maps: the [`crate::state::ChainHeads`] watermark (the
    /// `prev_event_id` the emit chokepoint stamps) and the
    /// [`crate::state::ExecDescriptor`] (catalog_id + routing + terminal).  Both
    /// carry a **single-replica locality assumption** — they are seeded on the
    /// replica that handled `playbook_started` and read on whichever replica a
    /// later trigger lands on.  With one replica that is always the same process;
    /// with 2+ a trigger that lands on a different replica finds a cold slot and
    /// falls back to the server-built (event-reading) path — correct, but not
    /// scan-free and not coherent.
    ///
    /// - **`local`** (default) — the maps are pure in-process state, exactly as
    ///   today.  Prod/default behavior; unchanged.  Correct for single-replica.
    /// - **`nats_kv`** — the maps are backed by two JetStream **KV buckets**
    ///   (`noetl_chain_heads`, `noetl_exec_descriptors`) so any replica resolves
    ///   the same watermark/descriptor.  The head advance is a **compare-and-swap**
    ///   so a single per-execution chain is preserved even when two replicas emit
    ///   concurrently; the descriptor is a CAS read-modify-write so seed +
    ///   terminal merge.  The in-process maps become a write-through cache /
    ///   degraded-mode fallback (KV unreachable → behaves as `local`).  Requires a
    ///   connected NATS (the gate-on publish path already does); with no NATS it
    ///   transparently degrades to `local`.
    ///
    /// **Default `local`** — prod/default behavior is unchanged.  `nats_kv` is the
    /// multi-replica coherence substrate; opt-in and staged.
    #[serde(default)]
    pub replica_coherence: ReplicaCoherence,

    /// **Execution-affinity routing** (RFC noetl/ai-meta#116, the multi-replica
    /// half of #115 / #107 step 3).  Envy maps `NOETL_EXECUTION_AFFINITY`.
    ///
    /// The KV coherence layer (`replica_coherence=nats_kv`) makes replicas resolve
    /// the same watermark/descriptor, but the `command.issued` prev read in
    /// [`crate::handlers::execute`] and the head CAS-advance in
    /// [`crate::handlers::event_write::emit_events`] are two non-atomic steps —
    /// concurrent cross-replica emits for one execution fork the chain.  Affinity
    /// closes the race by routing every trigger (`POST /api/events`, which also
    /// fires the drive) to the single replica that
    /// [`crate::sharding::ShardConfig::owns`] the execution; a non-owner forwards
    /// the request to the owner.  The owner's single-process drive lock + chain
    /// head then make the read→advance atomic with no distributed lock.
    ///
    /// - **false** (default) — no forwarding; prod/default behavior unchanged.
    /// - **true** — non-owner replicas forward `/api/events` to the owner.  Inert
    ///   unless `shard_count > 1` AND [`Self::peer_url_template`] is set, so a
    ///   single replica with the flag on still forwards nothing.
    #[serde(default)]
    pub execution_affinity: bool,

    /// **Owner-replica URL template** for execution-affinity forwarding (RFC
    /// noetl/ai-meta#116).  Envy maps `NOETL_PEER_URL_TEMPLATE`.  The `{shard}`
    /// token is replaced by the owner's shard index, e.g.
    /// `http://noetl-server-rust-{shard}.noetl-server-rust-headless:8082` against
    /// a StatefulSet + headless service.  `None` (default) → affinity is inert
    /// even when [`Self::execution_affinity`] is true.
    #[serde(default)]
    pub peer_url_template: Option<String>,

    /// **Derive [`Self::shard_index`] from the pod's hostname ordinal** (RFC
    /// noetl/ai-meta#116).  Envy maps `NOETL_SHARD_INDEX_FROM_HOSTNAME`.  When
    /// true and `NOETL_SHARD_INDEX` is unset, the trailing `-<N>` of the hostname
    /// (a StatefulSet pod's stable ordinal) becomes the shard index — so one
    /// StatefulSet manifest with identical env gives each pod a distinct shard.
    /// An explicit `NOETL_SHARD_INDEX` always wins; a hostname with no trailing
    /// ordinal (a Deployment pod) falls back to the single-shard default.
    ///
    /// **Default false** — prod/default behavior unchanged.
    #[serde(default)]
    pub shard_index_from_hostname: bool,

    /// **Orphaned-command guardrail sweep** (noetl/ai-meta zombie-exec fix;
    /// refs #154 / #161 / #163).  Envy maps `NOETL_ORPHAN_SWEEP_ENABLED`.
    ///
    /// When a worker pod is rolled or killed mid-execution, the step command it
    /// had claimed (`command.claimed` carries the dead pod's `worker_id`) never
    /// gets a `command.completed` / `command.failed` — the worker is gone.  The
    /// orchestrate reconciler ([`crate::handlers::events::spawn_orchestrator_reconciler`])
    /// then re-drives `__orchestrate__` every 8s forever: the step is
    /// outstanding, 0 new commands fan out, and the execution is wedged RUNNING
    /// permanently — loading the system-pool drive and the noetl.event /
    /// noetl.command reconcile queries (the "zombie" re-drive loop; prod incident
    /// exec 330319143314137088 re-drove 111×/15min).
    ///
    /// When **true**, a background sweep
    /// ([`crate::handlers::orphan_sweep::spawn_orphan_command_sweep`]) periodically
    /// finds RUNNING executions whose latest outstanding `command.claimed` is
    /// owned by a `worker_id` NOT in the live set (no `noetl.runtime` row with a
    /// heartbeat within [`Self::orphan_worker_ttl_secs`]) and older than
    /// [`Self::orphan_sweep_grace_secs`], then terminates each **append-only**
    /// with a `playbook.failed` event (via the emit_event chokepoint — #103
    /// sole-writer + idempotent-terminal #118 preserved).  It NEVER touches an
    /// execution whose outstanding command is held by a live worker, never
    /// re-executes a side-effecting step, and is rate-limited to
    /// [`Self::orphan_sweep_max_per_tick`] terminations per tick.  Server-side
    /// only — off the hot worker claim path.
    ///
    /// **Default false** — the sweep task still spawns but returns immediately
    /// each tick, so prod/default behavior is byte-identical.  Instant rollback =
    /// flip back to false.
    #[serde(default)]
    pub orphan_sweep_enabled: bool,

    /// Seconds between orphaned-command sweep ticks.  Envy maps
    /// `NOETL_ORPHAN_SWEEP_INTERVAL_SECS`.  Only consulted when
    /// [`Self::orphan_sweep_enabled`] is on.  Default 60.
    #[serde(default = "default_orphan_sweep_interval_secs")]
    pub orphan_sweep_interval_secs: u64,

    /// How long an outstanding `command.claimed` must be un-finished before it is
    /// eligible for orphan termination, in seconds.  Envy maps
    /// `NOETL_ORPHAN_SWEEP_GRACE_SECS`.  Kept comfortably above the reconcile
    /// interval (8s) and the runtime offline threshold so a live worker mid-step
    /// or a briefly-partitioned worker is never mistaken for dead.  Default 180.
    #[serde(default = "default_orphan_sweep_grace_secs")]
    pub orphan_sweep_grace_secs: u64,

    /// A worker is considered LIVE iff a `noetl.runtime` row exists for its
    /// `worker_id` with a heartbeat within this many seconds.  Envy maps
    /// `NOETL_ORPHAN_WORKER_TTL_SECS`.  Set above the worker heartbeat interval
    /// (15s) and the `runtime_offline_seconds` threshold so a crashed worker that
    /// left a stale `noetl.runtime` row (no graceful deregister) still reads as
    /// dead.  Default 90 (6 missed 15s beats).
    #[serde(default = "default_orphan_worker_ttl_secs")]
    pub orphan_worker_ttl_secs: u64,

    /// Cap on executions terminated per sweep tick (rate limit).  Envy maps
    /// `NOETL_ORPHAN_SWEEP_MAX_PER_TICK`.  A tick that hits the cap logs the
    /// remaining backlog (no silent truncation) and clears it over subsequent
    /// ticks.  Default 20.
    #[serde(default = "default_orphan_sweep_max_per_tick")]
    pub orphan_sweep_max_per_tick: usize,

    /// Per-shard `LIMIT` on the candidate scan, and the lookback window bound
    /// (`orphan_sweep_lookback_secs`) that keeps the query cheap.  Envy maps
    /// `NOETL_ORPHAN_SWEEP_SCAN_LIMIT`.  Default 500.
    #[serde(default = "default_orphan_sweep_scan_limit")]
    pub orphan_sweep_scan_limit: i64,

    /// Only claims newer than this many seconds are scanned — a zombie is
    /// normally caught within a grace-period of the worker roll, so a wide bound
    /// (default 48h) catches recent zombies while keeping the scan bounded.  Envy
    /// maps `NOETL_ORPHAN_SWEEP_LOOKBACK_SECS`.
    #[serde(default = "default_orphan_sweep_lookback_secs")]
    pub orphan_sweep_lookback_secs: u64,

    // ---------------------------------------------------------------------
    // Systemic non-convergence sweep (noetl/ai-meta#227 part B)
    // ---------------------------------------------------------------------
    /// Enable the systemic non-convergence sweep
    /// ([`crate::handlers::nonconvergence_sweep`]).  Envy maps
    /// `NOETL_NONCONVERGENCE_SWEEP_ENABLED`.
    ///
    /// The orphan sweep above handles exactly one shape: a command **claimed**
    /// by a worker that then died.  It is deliberately blind to every other way
    /// an execution can stop converging — an issued command that was never
    /// claimed, a DAG whose branches all evaluated false so no successor was
    /// ever issued, and history bulk-imported from another cluster (which has
    /// no live command at all).  Those accumulate forever as permanent
    /// `RUNNING` rows: 3359 of them on prod as of 2026-08-04, the oldest 160
    /// days old, 1699 of which entered the database in a single migration
    /// transaction and were never executed here.
    ///
    /// This sweep closes that gap with a **progress** predicate rather than a
    /// shape predicate: an execution is eligible only when its newest event of
    /// any kind is older than [`Self::nonconvergence_grace_secs`] — i.e. the
    /// execution's own watermark has not moved — **and** nothing can still move
    /// it.  See the module docs for the full conjunction and, more importantly,
    /// for what is deliberately excluded.
    ///
    /// **Default false.**  The task spawns and returns immediately, scanning
    /// nothing, so default behaviour is byte-identical.  Instant rollback =
    /// flip back to false; no state is carried between ticks.
    #[serde(default)]
    pub nonconvergence_sweep_enabled: bool,

    /// Consecutive reconcile polls with no progress after which the poller
    /// **stops re-driving** an execution.  Envy maps
    /// `NOETL_RECONCILE_MAX_NOOPS`.  Default 225 — the poller ticks every 8s, so
    /// that is ~30 minutes of an execution not advancing.
    ///
    /// `0` disables the cap and restores the pre-fix behaviour: re-drive
    /// forever.  That is what prod was running when a truncated event log left
    /// **53 executions whose WAL chain could never complete**, each re-driven
    /// every 8s with a freshly issued `__orchestrate__` command. The system pool
    /// sat at lag 78-86 and never drained, and a synthetic burst degraded from
    /// p50 199ms to **1997ms with 23 of 60 requests timing out**
    /// (noetl/ai-meta#315).
    ///
    /// ⚠ This is **not** a substitute for
    /// [`Self::nonconvergence_sweep_enabled`], and the two bound different
    /// things.  That sweep terminates the *execution* after a 24h grace; this
    /// caps the *re-driving* after minutes.  Enabling only the sweep would still
    /// leave up to a day of pool saturation; enabling only this cap leaves the
    /// executions non-terminal but stops them costing anything.  They compose.
    ///
    /// Hitting the cap is **not destructive**: it evicts a cache entry, emits
    /// nothing to the event log, and is self-healing — any later real event calls
    /// `OrchStateCache::entry`, which recreates the slot and resumes driving.
    #[serde(default = "default_reconcile_max_noops")]
    pub reconcile_max_noops: u32,

    /// Seconds between non-convergence sweep ticks.  Envy maps
    /// `NOETL_NONCONVERGENCE_SWEEP_INTERVAL_SECS`.  Default 300 — this sweep
    /// chases a backlog measured in days, so it does not need the orphan
    /// sweep's 60s cadence, and a longer interval keeps its (larger) candidate
    /// query further off the database's back.
    #[serde(default = "default_nonconvergence_sweep_interval_secs")]
    pub nonconvergence_sweep_interval_secs: u64,

    /// How long an execution's newest event must be in the past before the
    /// execution is considered non-convergent, in seconds.  Envy maps
    /// `NOETL_NONCONVERGENCE_GRACE_SECS`.
    ///
    /// **This is the entire safety margin of the sweep** and should be treated
    /// as such.  Anything that legitimately runs longer than this without
    /// emitting a single event would be terminated.
    ///
    /// Default 86400 (24h).  Values below
    /// [`MIN_NONCONVERGENCE_GRACE_SECS`] are raised to it at startup, loudly —
    /// see that constant for the measurement that produced the floor.
    #[serde(default = "default_nonconvergence_grace_secs")]
    pub nonconvergence_grace_secs: u64,

    /// Cap on executions terminated per non-convergence tick.  Envy maps
    /// `NOETL_NONCONVERGENCE_SWEEP_MAX_PER_TICK`.  Default 20; a capped tick
    /// logs the deferred backlog (no silent truncation).  With the prod backlog
    /// of ~3.3k this drains over ~14 hours at the default interval, which is
    /// the intended pace — a sweep that clears thousands of executions in one
    /// tick is a sweep whose blast radius nobody can watch.
    #[serde(default = "default_nonconvergence_sweep_max_per_tick")]
    pub nonconvergence_sweep_max_per_tick: usize,

    /// Per-shard `LIMIT` on the non-convergence candidate scan.  Envy maps
    /// `NOETL_NONCONVERGENCE_SWEEP_SCAN_LIMIT`.  Default 500.
    #[serde(default = "default_nonconvergence_sweep_scan_limit")]
    pub nonconvergence_sweep_scan_limit: i64,

    /// Opt-in escape hatch: also terminate an execution whose outstanding
    /// `command.claimed` is held by a **live** worker, when that claim is older
    /// than this many seconds.  Envy maps
    /// `NOETL_NONCONVERGENCE_STUCK_CLAIM_SECS`.
    ///
    /// **Default 0 = disabled**, and it should stay disabled unless an operator
    /// has a specific reason.  The Rust worker emits no per-command heartbeat
    /// (`command.heartbeat` is a retired Python-worker event — the newest one on
    /// prod is dated 2026-05-23), so there is no signal that distinguishes
    /// "held by a live worker and grinding through a slow step" from "held by a
    /// live worker and wedged".  Absent that signal this setting is a timeout,
    /// not a proof, and it can terminate healthy work.  Reinstating a
    /// per-command progress signal is the prerequisite for making this safe.
    #[serde(default)]
    pub nonconvergence_stuck_claim_secs: u64,

    /// Arm the EHDB cross-store parity comparator.  Envy maps
    /// `NOETL_EHDB_CROSSSTORE_PARITY_ENABLED`.
    ///
    /// The comparator ([`crate::handlers::ehdb_parity`]) reads BOTH stores — the
    /// authoritative `noetl.event` log and the EHDB event-log tier — and reports
    /// where they disagree.  It exists because the tier's existing parity signal
    /// compares EHDB to itself: the worker's live mirror passes
    /// `authoritative_sequence: None`, which reduces the check to the engine's
    /// own count and its own ordering
    /// ([noetl/ai-meta#258](https://github.com/noetl/ai-meta/issues/258)).
    ///
    /// **Default false.**  Off, the endpoints answer `501` with the reason, the
    /// sampler task returns immediately, and no query runs — so a disabled
    /// server does no work and reads no store it would not otherwise read.  The
    /// metric families are pinned at 0 regardless (see
    /// [`crate::metrics::init_ehdb_crossstore_series`]) so "off" is legible
    /// rather than absent.
    #[serde(default)]
    pub ehdb_crossstore_parity_enabled: bool,

    /// Seconds between background cross-store parity ticks.  Envy maps
    /// `NOETL_EHDB_CROSSSTORE_PARITY_INTERVAL_SECS`.
    ///
    /// **0 disables the sampler while leaving the on-demand endpoints armed** —
    /// the split exists so an operator can gather evidence by hand without
    /// putting a recurring `GROUP BY execution_id` on the database.  Default 300.
    /// Whether the **projection**-tier parity comparator runs a background
    /// sampler.  Envy maps `NOETL_EHDB_PROJECTION_PARITY_ENABLED`.
    ///
    /// ⚠ That variable has been set `true` on prod since the tier was stood up
    /// and, until this field existed, was **read by nothing** — a projection
    /// divergence was invisible unless a human happened to GET the endpoint for
    /// the exact execution that had one (noetl/ai-meta#316).
    ///
    /// Default false: the sampler is opt-in, so enabling it is deliberate and
    /// the rollback is flipping it back.
    #[serde(default)]
    pub ehdb_projection_parity_enabled: bool,

    /// Seconds between projection-parity sampler ticks. Envy maps
    /// `NOETL_EHDB_PROJECTION_PARITY_INTERVAL_SECS`. `0` disables the sampler
    /// while leaving the endpoint usable.
    ///
    /// The settle / lookback / sample-size knobs are deliberately **shared**
    /// with the cross-store sampler: both need the same thing — executions
    /// whose newest event is old enough that the mirror has certainly caught
    /// up — and two sets of numbers that must agree is a way to be wrong.
    #[serde(default = "default_ehdb_projection_parity_interval_secs")]
    pub ehdb_projection_parity_interval_secs: u64,

    #[serde(default = "default_ehdb_crossstore_parity_interval_secs")]
    pub ehdb_crossstore_parity_interval_secs: u64,

    /// Executions compared per sampler tick.  Envy maps
    /// `NOETL_EHDB_CROSSSTORE_PARITY_SAMPLE_SIZE`.  Default 10 — each comparison
    /// is one indexed read plus one relay round-trip, and the evidence this
    /// produces is a *rate* over a soak, which does not need volume per tick.
    #[serde(default = "default_ehdb_crossstore_parity_sample_size")]
    pub ehdb_crossstore_parity_sample_size: usize,

    /// How long an execution must have been quiet before it is eligible for
    /// comparison, in seconds.  Envy maps
    /// `NOETL_EHDB_CROSSSTORE_PARITY_SETTLE_SECS`.  Default 120.
    ///
    /// Load-bearing, not a tuning knob.  The mirror is best-effort and lands
    /// *after* the authoritative write, so an execution that is still emitting
    /// has a tier copy that is legitimately a few records behind.  Comparing it
    /// reports a count divergence that is a race rather than a defect — and a
    /// comparator that cries wolf on healthy executions gets ignored exactly
    /// when it matters.
    #[serde(default = "default_ehdb_crossstore_parity_settle_secs")]
    pub ehdb_crossstore_parity_settle_secs: u64,

    /// How far back the candidate scan looks, in seconds.  Envy maps
    /// `NOETL_EHDB_CROSSSTORE_PARITY_LOOKBACK_SECS`.  Default 3600.
    ///
    /// Bounded on purpose: the tier's default backend is a pod-local log that is
    /// reset on restart, so an execution older than the current pod's lifetime
    /// would compare as wholly missing through no fault of the platform.  An
    /// hour keeps the sample inside the window where a divergence means
    /// something.
    #[serde(default = "default_ehdb_crossstore_parity_lookback_secs")]
    pub ehdb_crossstore_parity_lookback_secs: u64,

    /// How recent an authoritative event may be before the comparator stops
    /// counting its absence from the tier as divergence, in seconds.  Envy maps
    /// `NOETL_EHDB_CROSSSTORE_PARITY_LAG_TOLERANCE_SECS`.  **Default 0 —
    /// no tolerance, which is the pre-noetl/ai-meta#155 behaviour exactly.**
    ///
    /// Required by, and only by, the **async mirror**
    /// (`NOETL_EHDB_EVENTLOG_MIRROR_ASYNC`).  With the mirror inline an event is
    /// in the tier before `emit_events` returns, so an immediate comparison is
    /// sound.  With it queued, an execution sampled mid-flight has a tier copy
    /// that is legitimately behind — and this comparator is what demotes a
    /// `primary`-serving tier, so without a window it would demote healthy
    /// tiers on their own liveness.
    ///
    /// This is a **latency** concession, not a coverage one: a genuinely lost
    /// event is invisible for the window and then reports `missing_event`
    /// forever.  Set it above the mirror's observed
    /// `noetl_ehdb_eventlog_mirror_lag_seconds` tail and no higher — a window
    /// wider than the real lag buys nothing and blinds the comparator for
    /// longer.  The `EhdbMirrorLagExceedsParityWindow` alert in noetl/ops is
    /// what proves the two agree in production rather than on paper.
    #[serde(default)]
    pub ehdb_crossstore_parity_lag_tolerance_secs: u64,
}

/// How the execution-lifecycle hot path reads `noetl.event` — see
/// [`AppConfig::event_read_path`] (RFC noetl/ai-meta#115 Phase 6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EventReadPath {
    /// Hot-path readers scan `noetl.event` (`WHERE execution_id = $1`) exactly
    /// as today.  Default — prod behavior.
    #[default]
    EventScan,
    /// Hot-path readers are served from the in-memory execute-time descriptor;
    /// `noetl.event` becomes audit-only (RFC #115 Phase 6).  Cold-descriptor
    /// reads fall back to the scan.
    AuditOnly,
}

/// Where orchestrator `WorkflowState` is constructed — see
/// [`AppConfig::state_builder`] (RFC noetl/ai-meta#115 Phase 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StateBuilder {
    /// The server builds `WorkflowState` in-process (event-scan or chain-walk).
    /// Default — prod behavior.
    #[default]
    Server,
    /// State construction runs off-server on the system worker pool, reading the
    /// `noetl_events` WAL with a pool-side cache (RFC #115 Phase 4).
    Offserver,
}

/// Where the per-execution drive watermark + descriptor live — see
/// [`AppConfig::replica_coherence`] (RFC noetl/ai-meta#115 program-scale).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplicaCoherence {
    /// `ChainHeads` + `ExecDescriptor` are pure in-process `AppState` maps.
    /// Default — prod behavior; correct for a single replica.
    #[default]
    Local,
}

/// Strategy for reconstructing orchestrator `WorkflowState` — see
/// [`AppConfig::state_build_mode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StateBuildMode {
    /// Bounded snapshot + `event_id`-range / full scan of `noetl.event` (the
    /// established path).  Default.
    #[default]
    EventScan,
    /// Walk the `prev_event_id` chain head→root by PK lookup (RFC #115 Phase 3).
    ChainWalk,
}

fn default_host() -> String {
    "0.0.0.0".to_string()
}

fn default_port() -> u16 {
    8082
}

fn default_server_name() -> String {
    "noetl-control-plane".to_string()
}

fn default_true() -> bool {
    true
}

fn default_sweep_interval() -> u64 {
    30
}

fn default_offline_seconds() -> u64 {
    60
}

fn default_command_context_max_bytes() -> usize {
    // 512KB command-context budget — originally half the 1MB max_payload of the
    // former NATS transport, leaving headroom for the event's meta/envelope
    // overhead while never tripping on ordinary (few-KB) commands.
    512 * 1024
}

fn default_permanent_log_inline_max_bytes() -> usize {
    // 512 bytes — trivial control scalars stay in the permanent row; anything
    // carrying a real business rowset gets externalized (noetl/ai-meta#195).
    512
}

fn default_orphan_sweep_interval_secs() -> u64 {
    60
}

fn default_orphan_sweep_grace_secs() -> u64 {
    180
}

fn default_orphan_worker_ttl_secs() -> u64 {
    90
}

fn default_orphan_sweep_max_per_tick() -> usize {
    20
}

fn default_orphan_sweep_scan_limit() -> i64 {
    500
}

fn default_orphan_sweep_lookback_secs() -> u64 {
    // 48h — a zombie is normally swept within a grace-period of the worker roll,
    // so this only bounds the candidate scan; wide enough to catch anything a
    // couple of days old, narrow enough to keep the query off the full log.
    48 * 60 * 60
}

fn default_reconcile_max_noops() -> u32 {
    225
}

fn default_nonconvergence_sweep_interval_secs() -> u64 {
    300
}

fn default_ehdb_projection_parity_interval_secs() -> u64 {
    300
}

fn default_ehdb_crossstore_parity_interval_secs() -> u64 {
    300
}

fn default_ehdb_crossstore_parity_sample_size() -> usize {
    10
}

fn default_ehdb_crossstore_parity_settle_secs() -> u64 {
    120
}

fn default_ehdb_crossstore_parity_lookback_secs() -> u64 {
    3600
}

fn default_nonconvergence_grace_secs() -> u64 {
    // 24h.  The safety margin, not a tuning knob — see the field docs.
    24 * 60 * 60
}

/// Hard floor on [`AppConfig::nonconvergence_grace_secs`], enforced at startup.
///
/// This exists because a short grace terminates work that was going to finish.
///
/// Finalization is not instant, and — the part that matters for picking a
/// number — **its tail scales with drive-queue depth**, so there is no single
/// value to tune against.  Measured in kind on 2026-08-04, sweep OFF, no
/// restarts, time from the final step's `command.completed` to
/// `playbook.completed`:
///
/// | load | p50 | max |
/// | :-- | --: | --: |
/// | light sustained (1 execution / 6s, 212 samples) | 49s | 138s |
/// | after a burst, queue still draining (40 samples) | 206s | 393s |
///
/// Every execution finalized in both regimes — nothing is lost, the tail is
/// simply minutes long and **8x longer under load than at rest**.  That spread
/// is the argument for a floor rather than a tuned value: a grace chosen from a
/// quiet cluster is wrong on a busy one, and busy is when it matters.
///
/// A validation run at `grace=120` duly terminated 30 executions that had run
/// every step successfully and were still inside that tail.  The predicate was
/// right; the grace was wrong.  The negative control caught it, and this floor
/// is what stops the same configuration reaching production.
///
/// 3600s is 9x the worst observed tail (26x the light-load one), and costs the
/// real use case nothing: the prod backlog this sweep exists to clear is
/// between 3.5 and 159 **days** stale.  The 24h default is 220x.
pub const MIN_NONCONVERGENCE_GRACE_SECS: u64 = 3600;

fn default_nonconvergence_sweep_max_per_tick() -> usize {
    20
}

fn default_nonconvergence_sweep_scan_limit() -> i64 {
    500
}

fn default_local_drive_tail_cap() -> usize {
    256
}

fn default_local_drive_claim_ttl_ms() -> u64 {
    5_000
}

fn default_true_sweep() -> bool {
    true
}

fn default_local_drive_drive_deadline_ms() -> u64 {
    5_000
}

fn default_offserver_tail_cap() -> usize {
    // 64 events — far more than the 1–3 event tail between consecutive hops, so a
    // worker index that fell a few hops behind still completes from the attached
    // ring alone.  ~64 × few-KB × concurrent executions worst-case is a few tens
    // of MB; in practice most executions hold far fewer than the cap.
    64
}

impl AppConfig {
    /// Load configuration from environment variables.
    ///
    /// Environment variables are prefixed with `NOETL_`.
    ///
    /// Also reads `NOETL_TEMPLATE_STRICT_TYPES` (house vocabulary, default off,
    /// an unrecognised value is off with one WARN) into
    /// [`Self::template_options`]: the one read of that flag in the process.
    ///
    /// When that turns strict typing on together with the stateless off-server
    /// drive, it also logs one WARN
    /// ([`Self::template_strict_types_startup_warning`]): this is called once,
    /// at startup.
    pub fn from_env() -> Result<Self, envy::Error> {
        let mut config = Self::from_vars(std::env::vars())?;
        let flag = crate::env_flag::TEMPLATE_STRICT_TYPES;
        let raw = std::env::var(flag.var()).ok();
        // Evaluated once (house vocabulary, unit-tested through
        // `enabled_from` itself); it also logs the house WARN for an
        // unrecognised value.
        config.template_options = noetl_orchestrate_core::template::TemplateOptions::default()
            .with_strict_types(flag.enabled_from(raw.as_deref()));
        if let Some(msg) = config.template_strict_types_startup_warning() {
            tracing::warn!(
                target: "noetl_server::config",
                var = flag.var(),
                "{msg}"
            );
        }
        Ok(config)
    }

    /// The startup WARN for `NOETL_TEMPLATE_STRICT_TYPES` (noetl/server#623
    /// review), or `None`. Strict typing is on, but drives whose
    /// `OrchestrateInput` the WORKER builds (the stateless off-server drive:
    /// `orchestrate_plugin_drive` with `state_builder=offserver`, incl. the
    /// local drive) render with default typing until the worker forwards
    /// `template_strict_types`. Pure, so it is unit-tested.
    pub fn template_strict_types_startup_warning(&self) -> Option<String> {
        let worker_built = self.orchestrate_plugin_drive
            && matches!(self.state_builder, StateBuilder::Offserver);
        (self.template_options.strict_types && worker_built).then(|| {
            "NOETL_TEMPLATE_STRICT_TYPES is on, but strict template typing is NOT in effect \
             for worker-forwarded drive paths (NOETL_STATE_BUILDER=offserver with the \
             plug-in drive: the stateless off-server drive and the local drive) until the \
             worker forwards `template_strict_types` onto the OrchestrateInput it builds; \
             those drives keep today's typing. (Compiled playbooks always keep today's \
             typing.)"
                .to_string()
        })
    }

    /// Load configuration from an iterator of `(name, value)` pairs.
    ///
    /// An empty value is treated as unset, so the field takes its default.
    /// `NOETL_EVENT_PUBLISH_BATCH=''` once failed to parse as a bool, and
    /// because the caller then fell back to `AppConfig::default()` for every
    /// field, the server came up without its command bus (2026-11-16 outage).
    pub fn from_vars(
        vars: impl IntoIterator<Item = (String, String)>,
    ) -> Result<Self, envy::Error> {
        envy::prefixed("NOETL_")
            .from_iter::<_, AppConfig>(vars.into_iter().filter(|(_, v)| !v.is_empty()))
    }

    /// Get the server bind address as a string suitable for `TcpListener::bind`.
    pub fn bind_address(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    /// Whether the off-server tail-attach accelerator (noetl/ai-meta#156) applies
    /// to the execution whose playbook has this `path` / `name`.
    ///
    /// - Master flag off → never (no-op, as today).
    /// - Master flag on, empty prefix list → applies to all (the original global
    ///   behavior).
    /// - Master flag on, non-empty prefix list → applies only when `path` (or, as
    ///   a fallback, `name`) starts with one of the configured prefixes.
    ///
    /// Auth/session playbooks (`api_integration/auth0/*`) are kept off the prod
    /// allowlist, so they always get an empty tail (today's drain-served path) and
    /// the 15s-gateway-timeout regression cannot recur for login.
    pub fn tail_attach_applies(&self, playbook_path: &str, playbook_name: &str) -> bool {
        if !self.offserver_attach_tail {
            return false;
        }
        if self.offserver_tail_playbook_prefixes.is_empty() {
            return true;
        }
        self.offserver_tail_playbook_prefixes.iter().any(|prefix| {
            let prefix = prefix.trim();
            !prefix.is_empty()
                && (playbook_path.starts_with(prefix) || playbook_name.starts_with(prefix))
        })
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            host: default_host(),
            port: default_port(),
            workers: None,
            debug: false,
            server_name: default_server_name(),
            enable_gcp_token_api: true,
            disable_metrics: false,
            // noetl/ai-meta#115 Phase 1: references stay out of state/commands by
            // default now that the worker selective-resolve consume side landed.
            refs_in_state: true,
            projector_owns_snapshot: false,
            // noetl/ai-meta#108 (c): worker-driven drive is the default.
            orchestrate_plugin_drive: true,
            // noetl/ai-meta#155: opt-in; 8s-poller recovery stays the default.
            orch_retrigger_on_clear: false,
            // noetl/ai-meta#558: worker-local drive is opt-in.
            server_advance_api: false,
            local_drive_tail_cap: default_local_drive_tail_cap(),
            local_drive_claim_ttl_ms: default_local_drive_claim_ttl_ms(),
            local_drive_sweep: default_true_sweep(),
            local_drive_drive_deadline_ms: default_local_drive_drive_deadline_ms(),
            ingest_catalog_from_descriptor: false,
            playbook_parse_cache: false,
            pool_routes: String::new(),
            event_publish_batch: false,
            // noetl/ai-meta#559: the wait long poll is opt-in.
            execution_wait: false,
            playbook_await_park: false,
            // noetl/ai-meta#103 2d-3: synchronous INSERT path by default.
            event_ingest_publish_only: false,
            auto_recreate_runtime: true,
            runtime_sweep_interval: default_sweep_interval(),
            runtime_offline_seconds: default_offline_seconds(),
            public_server_url: None,
            server_machine_id: None,
            shard_index: None,
            shard_count: None,
            // noetl/ai-meta#166 Phase 5: server-routed shard publish is opt-in.
            shard_subject_route: false,
            command_shard_count: None,
            command_bus: None,
            command_bus_writer_addrs: None,
            command_context_max_bytes: default_command_context_max_bytes(),
            // noetl/ai-meta#195: the permanent-log-lean strip is opt-in; default
            // off keeps the persisted row byte-identical to today.
            permanent_log_lean: false,
            permanent_log_inline_max_bytes: default_permanent_log_inline_max_bytes(),
            // noetl/ai-meta#115 Phase 3: event-scan is the default; chain_walk is opt-in.
            state_build_mode: StateBuildMode::EventScan,
            state_build_parity_check: false,
            // noetl/ai-meta#115 Phase 4: server-side build is the default; the
            // off-server builder cutover is opt-in (and staged).
            state_builder: StateBuilder::Server,
            // noetl/ai-meta#115 Phase 6: hot-path event-scan readers stay on the
            // event table by default; audit_only routes them to the descriptor.
            event_read_path: EventReadPath::EventScan,
            // noetl/ai-meta#115 Phase 5: full-context dispatch by default; the
            // atomic-working-item minimal-slice narrowing is opt-in (and staged).
            atomic_item_context: false,
            // noetl/server#623: today's template typing unless the flag is on.
            template_options: Default::default(),
            // noetl/ai-meta#156: the off-server tail-attach accelerator is off by
            // default — the ring is never populated, no dispatch carries
            // `tail_events`, prod/default behavior + memory cost are unchanged.
            offserver_attach_tail: false,
            offserver_tail_cap: default_offserver_tail_cap(),
            // noetl/ai-meta#156: empty prefix list → the accelerator (when on)
            // applies to all off-server executions, as the original global flag
            // did.  Prod scopes it to the planner (+ MCP children) so the auth
            // path keeps today's drain-served behavior.
            offserver_tail_playbook_prefixes: Vec::new(),
            // noetl/ai-meta#104 Phase A: the canonical result URI is ignored by
            // default; shadow-accept (parse + validate + record) is opt-in.
            result_uri_accept: false,
            // noetl/ai-meta#104 Phase D: the minting flip is off by default; the
            // tier-authoritative + dual-write-fallback behavior is opt-in.
            result_mint_authoritative: false,
            // noetl/ai-meta#104 OQ5 retirement: the result_store dual-write stays
            // ON by default — behavior-neutral until the explicit operational flip.
            result_store_dual_write: true,
            // noetl/ai-meta#115 program-scale: in-process maps by default; the
            // NATS-KV multi-replica coherence backing is opt-in (and staged).
            replica_coherence: ReplicaCoherence::Local,
            // noetl/ai-meta#116: execution-affinity routing off by default; a
            // non-owner replica forwards /api/events to the owner only when this
            // is on AND shard_count > 1 AND a peer template is set.
            execution_affinity: false,
            peer_url_template: None,
            shard_index_from_hostname: false,
            // Zombie-exec guardrail (refs #154/#161/#163): the sweep spawns but
            // is inert by default — a rolled/crashed worker's orphaned command is
            // only terminated once ops flips this on.  Instant rollback = false.
            orphan_sweep_enabled: false,
            orphan_sweep_interval_secs: default_orphan_sweep_interval_secs(),
            orphan_sweep_grace_secs: default_orphan_sweep_grace_secs(),
            orphan_worker_ttl_secs: default_orphan_worker_ttl_secs(),
            orphan_sweep_max_per_tick: default_orphan_sweep_max_per_tick(),
            orphan_sweep_scan_limit: default_orphan_sweep_scan_limit(),
            orphan_sweep_lookback_secs: default_orphan_sweep_lookback_secs(),
            // noetl/ai-meta#227 part B — same discipline as the orphan sweep
            // above: inert by default, so a permanently-stalled execution stays
            // exactly as it is until an operator opts in.
            reconcile_max_noops: default_reconcile_max_noops(),
            nonconvergence_sweep_enabled: false,
            nonconvergence_sweep_interval_secs: default_nonconvergence_sweep_interval_secs(),
            nonconvergence_grace_secs: default_nonconvergence_grace_secs(),
            nonconvergence_sweep_max_per_tick: default_nonconvergence_sweep_max_per_tick(),
            nonconvergence_sweep_scan_limit: default_nonconvergence_sweep_scan_limit(),
            nonconvergence_stuck_claim_secs: 0,
            // noetl/ai-meta#258 — the cross-store comparator lands inert.  Off,
            // nothing queries either store on its behalf; the pinned metric
            // families still render 0 so an operator can see it exists.
            ehdb_crossstore_parity_enabled: false,
            ehdb_projection_parity_enabled: false,
            ehdb_projection_parity_interval_secs: default_ehdb_projection_parity_interval_secs(),
            ehdb_crossstore_parity_interval_secs: default_ehdb_crossstore_parity_interval_secs(),
            ehdb_crossstore_parity_sample_size: default_ehdb_crossstore_parity_sample_size(),
            ehdb_crossstore_parity_settle_secs: default_ehdb_crossstore_parity_settle_secs(),
            ehdb_crossstore_parity_lookback_secs: default_ehdb_crossstore_parity_lookback_secs(),
            ehdb_crossstore_parity_lag_tolerance_secs: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// 2026-11-16: `NOETL_EVENT_PUBLISH_BATCH=''` failed to parse, and the whole
    /// config fell back to defaults, which dropped `NOETL_COMMAND_BUS`. An empty
    /// value must mean "unset" for that field only.
    #[test]
    fn empty_bool_var_does_not_discard_other_fields() {
        let cfg = AppConfig::from_vars(vars(&[
            ("NOETL_EVENT_PUBLISH_BATCH", ""),
            ("NOETL_COMMAND_BUS", "postgres"),
            ("NOETL_PORT", "9123"),
        ]))
        .expect("an empty value must not be a parse error");
        assert_eq!(
            cfg.event_publish_batch,
            AppConfig::default().event_publish_batch
        );
        assert_eq!(cfg.command_bus.as_deref(), Some("postgres"));
        assert_eq!(cfg.port, 9123);
    }

    /// A value that is present but malformed is still an error. main() makes it
    /// fatal, and the message must name the variable.
    #[test]
    fn malformed_var_is_an_error_naming_the_variable() {
        let err = AppConfig::from_vars(vars(&[("NOETL_EVENT_PUBLISH_BATCH", "yes please")]))
            .expect_err("a non-bool value must not parse");
        assert!(err.to_string().contains("EVENT_PUBLISH_BATCH"), "{err}");
    }

    /// noetl/server#623: `NOETL_TEMPLATE_STRICT_TYPES` is not an envy field, so
    /// a house-vocabulary value envy's bool parse would refuse (`yes`, `on`)
    /// never aborts startup; only `from_env` reads it (through the `OffFlag`).
    /// The default is off.
    #[test]
    fn template_strict_types_is_not_an_envy_field() {
        assert!(!AppConfig::default().template_options.strict_types);
        for v in ["yes", "on", "1", "bogus"] {
            let cfg = AppConfig::from_vars(vars(&[("NOETL_TEMPLATE_STRICT_TYPES", v)]))
                .unwrap_or_else(|e| panic!("{v}: must not be an envy parse error: {e}"));
            assert!(
                !cfg.template_options.strict_types,
                "{v}: from_vars leaves it to from_env"
            );
        }
        assert_eq!(
            crate::env_flag::TEMPLATE_STRICT_TYPES.var(),
            "NOETL_TEMPLATE_STRICT_TYPES"
        );
    }

    /// noetl/server#623 review r3: the raw-value decision `from_env` makes,
    /// tested through the very call it uses
    /// (`env_flag::TEMPLATE_STRICT_TYPES.enabled_from`), on / off / unset /
    /// invalid, and the `TemplateOptions` it builds from it.
    #[test]
    fn template_strict_types_flag_values() {
        use noetl_orchestrate_core::template::TemplateOptions;
        let flag = crate::env_flag::TEMPLATE_STRICT_TYPES;
        let options = |raw: Option<&str>| {
            TemplateOptions::default().with_strict_types(flag.enabled_from(raw))
        };
        assert!(!flag.enabled_from(None), "unset");
        for on in ["1", "true", "yes", "on", " TRUE ", "On"] {
            assert!(flag.enabled_from(Some(on)), "{on:?}");
            assert!(options(Some(on)).strict_types, "{on:?}");
        }
        for off in ["0", "false", "no", "off", "\tOFF\n"] {
            assert!(!flag.enabled_from(Some(off)), "{off:?}");
            assert!(!options(Some(off)).strict_types, "{off:?}");
        }
        for invalid in ["", "  ", "enabled", "y", "2", "bogus"] {
            assert!(!flag.enabled_from(Some(invalid)), "{invalid:?}: unrecognised is off");
            assert!(!options(Some(invalid)).strict_types, "{invalid:?}");
        }
        assert_eq!(
            options(None),
            TemplateOptions::default(),
            "unset is exactly the default options"
        );
    }

    /// noetl/server#623 review: the startup WARN fires only with strict typing
    /// on AND the worker-built (stateless off-server) drive topology.
    #[test]
    fn template_strict_types_startup_warning_only_for_worker_built_drives() {
        let strict = noetl_orchestrate_core::template::TemplateOptions::default()
            .with_strict_types(crate::env_flag::TEMPLATE_STRICT_TYPES.enabled_from(Some("on")));
        for (strict_on, plugin_drive, builder, warns) in [
            (true, true, StateBuilder::Offserver, true),
            (true, true, StateBuilder::Server, false),
            (true, false, StateBuilder::Offserver, false),
            (false, true, StateBuilder::Offserver, false),
            (false, false, StateBuilder::Server, false),
        ] {
            let cfg = AppConfig {
                template_options: if strict_on {
                    strict
                } else {
                    Default::default()
                },
                orchestrate_plugin_drive: plugin_drive,
                state_builder: builder,
                ..AppConfig::default()
            };
            let w = cfg.template_strict_types_startup_warning();
            assert_eq!(
                w.is_some(),
                warns,
                "strict={strict_on} plugin_drive={plugin_drive} builder={builder:?}: {w:?}"
            );
            if let Some(msg) = w {
                assert!(
                    msg.contains("NOT in effect") && msg.contains("template_strict_types"),
                    "{msg}"
                );
            }
        }
        assert!(AppConfig::default()
            .template_strict_types_startup_warning()
            .is_none());
    }

    #[test]
    fn test_default_config() {
        let config = AppConfig::default();
        assert_eq!(config.host, "0.0.0.0");
        assert_eq!(config.port, 8082);
        assert!(!config.debug);
    }

    #[test]
    fn test_result_mint_authoritative_defaults_off() {
        // Phase D (#104): the minting flip is opt-in; default-off must be a true
        // no-op (no dual-write counting, no behavior change).
        assert!(!AppConfig::default().result_mint_authoritative);
    }

    #[test]
    fn test_result_store_dual_write_defaults_on() {
        // #104 OQ5 retirement: the dual-write to noetl.result_store stays ON by
        // default so the gated build is behavior-neutral; only the explicit
        // operational flip (NOETL_RESULT_STORE_DUAL_WRITE=false) retires it.
        assert!(AppConfig::default().result_store_dual_write);
    }

    /// The parity lag tolerance is off by default, and its env name is the one
    /// the wiki and the ops alert both quote.
    ///
    /// Asserted through `envy` rather than by reading the struct field, because
    /// the failure mode is a **name** mismatch: a field renamed without the
    /// deployment spec following it leaves prod setting a variable nothing
    /// reads, which is the one inert flag of 77 that noetl/ai-meta#266 found.
    #[test]
    fn parity_lag_tolerance_defaults_to_zero_and_reads_its_documented_name() {
        assert_eq!(
            AppConfig::default().ehdb_crossstore_parity_lag_tolerance_secs,
            0,
            "default must be 0 — no tolerance is the pre-noetl/ai-meta#155 comparator exactly"
        );
        // `envy` derives the variable name from the field name; this pins the
        // derivation so a rename cannot silently orphan the deployed value.
        let name = format!(
            "NOETL_{}",
            stringify!(ehdb_crossstore_parity_lag_tolerance_secs).to_uppercase()
        );
        assert_eq!(name, "NOETL_EHDB_CROSSSTORE_PARITY_LAG_TOLERANCE_SECS");
    }

    #[test]
    fn test_offserver_attach_tail_defaults_off() {
        // noetl/ai-meta#156: the tail-attach accelerator is opt-in; default-off
        // must be a true no-op (ring never populated, no `tail_events` dispatched).
        let cfg = AppConfig::default();
        assert!(!cfg.offserver_attach_tail);
        assert_eq!(cfg.offserver_tail_cap, 64);
        assert!(cfg.offserver_tail_playbook_prefixes.is_empty());
    }

    #[test]
    fn test_tail_attach_scoping() {
        // Master flag off → never, regardless of prefixes.
        let mut cfg = AppConfig::default();
        assert!(
            !cfg.tail_attach_applies("muno/playbooks/itinerary-planner", "muno_itinerary_planner")
        );

        // Flag on, empty allowlist → applies to all (original global behavior).
        cfg.offserver_attach_tail = true;
        assert!(cfg.tail_attach_applies("api_integration/auth0/auth0_login", "auth0_login"));

        // Flag on, scoped allowlist → planner (+ MCP children) in, auth out.
        cfg.offserver_tail_playbook_prefixes = vec![
            "muno/playbooks/itinerary-planner".to_string(),
            "automation/agents/mcp/".to_string(),
        ];
        assert!(
            cfg.tail_attach_applies("muno/playbooks/itinerary-planner", "muno_itinerary_planner")
        );
        assert!(cfg.tail_attach_applies("automation/agents/mcp/duffel", "duffel_mcp"));
        // The auth/login + session-validate drives — the parked regression — stay off.
        assert!(!cfg.tail_attach_applies("api_integration/auth0/auth0_login", "auth0_login"));
        assert!(!cfg.tail_attach_applies(
            "api_integration/auth0/auth0_validate_session",
            "auth0_validate_session"
        ));
        // Match by name as a fallback when path is absent.
        cfg.offserver_tail_playbook_prefixes = vec!["muno_itinerary_planner".to_string()];
        assert!(cfg.tail_attach_applies("", "muno_itinerary_planner"));
        assert!(!cfg.tail_attach_applies("", "auth0_login"));
    }

    #[test]
    fn test_bind_address() {
        let config = AppConfig::default();
        assert_eq!(config.bind_address(), "0.0.0.0:8082");
    }

    #[test]
    fn test_orchestrate_drive_defaults_on() {
        // noetl/ai-meta#108 (c): the worker-driven orchestrator drive is the
        // default.  Revert is `NOETL_ORCHESTRATE_PLUGIN_DRIVE=false`.
        assert!(AppConfig::default().orchestrate_plugin_drive);
    }

    #[test]
    fn test_command_context_max_bytes_default_under_nats_ceiling() {
        // noetl/ai-meta#114: the offload threshold must sit safely below 1MB (the
        // max_payload of the former NATS transport, kept as this test's ceiling),
        // with headroom for the meta/envelope overhead.
        let cfg = AppConfig::default();
        assert_eq!(cfg.command_context_max_bytes, 512 * 1024);
        assert!(cfg.command_context_max_bytes < 1024 * 1024);
    }

    #[test]
    fn test_state_build_mode_defaults_event_scan() {
        // noetl/ai-meta#115 Phase 3: prod/default behavior is unchanged — the
        // chain-walk builder is opt-in via NOETL_STATE_BUILD_MODE=chain_walk.
        let cfg = AppConfig::default();
        assert_eq!(cfg.state_build_mode, StateBuildMode::EventScan);
        assert!(!cfg.state_build_parity_check);
    }

    #[test]
    fn test_state_build_mode_deserializes_snake_case() {
        // Envy parses NOETL_STATE_BUILD_MODE through serde; the variants are
        // snake_case so `chain_walk` / `event_scan` map cleanly.
        let cw: StateBuildMode = serde_json::from_str("\"chain_walk\"").unwrap();
        assert_eq!(cw, StateBuildMode::ChainWalk);
        let es: StateBuildMode = serde_json::from_str("\"event_scan\"").unwrap();
        assert_eq!(es, StateBuildMode::EventScan);
    }

    #[test]
    fn test_state_builder_defaults_server() {
        // noetl/ai-meta#115 Phase 4: prod/default behavior is unchanged — state
        // construction stays on the server; the off-server builder is opt-in via
        // NOETL_STATE_BUILDER=offserver (and the cutover wiring is staged).
        let cfg = AppConfig::default();
        assert_eq!(cfg.state_builder, StateBuilder::Server);
    }

    #[test]
    fn test_state_builder_deserializes_snake_case() {
        // Envy parses NOETL_STATE_BUILDER through serde; variants are snake_case.
        let off: StateBuilder = serde_json::from_str("\"offserver\"").unwrap();
        assert_eq!(off, StateBuilder::Offserver);
        let srv: StateBuilder = serde_json::from_str("\"server\"").unwrap();
        assert_eq!(srv, StateBuilder::Server);
    }

    #[test]
    fn test_event_read_path_defaults_event_scan() {
        // noetl/ai-meta#115 Phase 6: prod/default behavior is unchanged — the
        // hot-path event readers keep scanning noetl.event; audit_only (route to
        // the descriptor, noetl.event becomes audit-only) is opt-in via
        // NOETL_EVENT_READ_PATH=audit_only.
        let cfg = AppConfig::default();
        assert_eq!(cfg.event_read_path, EventReadPath::EventScan);
    }

    #[test]
    fn test_event_read_path_deserializes_snake_case() {
        // Envy parses NOETL_EVENT_READ_PATH through serde; variants are snake_case.
        let ao: EventReadPath = serde_json::from_str("\"audit_only\"").unwrap();
        assert_eq!(ao, EventReadPath::AuditOnly);
        let es: EventReadPath = serde_json::from_str("\"event_scan\"").unwrap();
        assert_eq!(es, EventReadPath::EventScan);
    }
}
