//! One truthy parse for the house-rule `NOETL_*` booleans (noetl/server#473,
//! re-implemented from main).
//!
//! # What this module is
//!
//! * [`parse`] — the vocabulary. TRUTHY `1|true|yes|on`, FALSY `0|false|no|off`,
//!   after `str::trim` (Unicode `White_Space`) and an **ASCII** case fold. No
//!   `enabled`. Anything else is `None`: the default is the caller's decision.
//! * [`OffFlag`] — a default-off operational switch. Its constructor is private
//!   and `const`, and asserts the spec is default-off, `Operational` and
//!   house-parsed, so an `OffFlag` for a default-on flag, a gate, or an envy field
//!   is a **compile error**. There is deliberately no default-on API.
//! * [`FLAGS`], [`NON_BOOLEAN`], [`NON_FLAG`], [`DERIVED`] — an inventory of every
//!   repo-owned `NOETL_*` name (non-test `src/` and the local
//!   `orchestrate-core/src`), one [`FlagSpec`] **per boolean read site**. The unit
//!   tests below keep it complete. The guards are lexical: they are an inventory,
//!   not parser enforcement (that is follow-up F6).
//!
//! # What this module is not
//!
//! For the [`OffFlag`] migrations it changes no resulting value (the three F3
//! core gates below are the deliberate exception: they now also open on the
//! other truthy spellings). The migrated sites already accepted exactly
//! this vocabulary and already read every other value as off (or, for
//! `parse_flag`, refused it). The only observable addition is one WARN per
//! variable per process when an [`OffFlag`] sees an unrecognised value.
//!
//! Gates — route mounts, trust, credentials, code admission, the envy `bool`
//! fields — are recorded in [`FLAGS`] with their existing parse and are **not**
//! read through this module. Converting one needs the owner's explicit OK. The
//! owner-approved exception is F3: the three `orchestrate-core` code-admission
//! gates read [`parse`] fail closed ([`ParseKind::CoreHouse`]).

use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

/// The house vocabulary. `None` for anything unrecognised, including empty.
///
/// The one implementation lives in `noetl_orchestrate_core::env_flag` (F3), so
/// the core's code-admission gates and the server's flags share it.
pub use noetl_orchestrate_core::env_flag::parse;

/// Who reads the variable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// Read in this crate's `src/`.
    Server,
    /// Read in the local `orchestrate-core/src`, on behalf of the server.
    Core,
    /// Read inside a dependency crate; recorded, not parsed or converted here.
    External(External),
}

/// Dependency crates whose boolean reads the server reaches through an API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum External {
    Ehdb,
}

/// How the site parses the value today.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseKind {
    /// [`parse`], unknown → off. Only [`OffFlag`]s.
    House,
    /// [`parse`], unknown → `Err` (`event_archive::parse_flag`).
    HouseStrict,
    /// [`parse`] in `orchestrate-core` via `env_flag::enabled`: truthy → on,
    /// everything else (unset, falsy, unknown) → off, no WARN. The F3 core gates.
    CoreHouse,
    /// Deserialised by envy into an `AppConfig` `bool`: `true`/`false` only,
    /// anything else aborts startup.
    Envy,
    /// A site-local parse, described verbatim. Untouched by this module.
    Raw(&'static str),
}

/// What the flag controls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// An operational switch; may be house-parsed.
    Operational,
    /// Auth, trust, credentials, code admission, route exposure or dispatch.
    /// Parse and file unchanged; converting one needs the owner's explicit OK.
    Gate,
    /// A non-gate envy `bool` field of `AppConfig` (deferred to F1).
    Envy,
    /// Read inside a dependency crate.
    External,
}

/// One boolean read site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlagSpec {
    pub var: &'static str,
    pub site: &'static str,
    pub origin: Origin,
    pub parse: ParseKind,
    pub class: Class,
    pub default_on: bool,
    pub reason: &'static str,
}

/// A default-off, house-parsed operational switch.
///
/// Built only here, only in `const` items, through a constructor that refuses
/// (at compile time) any spec that is default-on, not `Operational`, or not
/// [`ParseKind::House`].
#[derive(Debug, Clone, Copy)]
pub struct OffFlag(&'static FlagSpec);

impl OffFlag {
    const fn new(s: &'static FlagSpec) -> Self {
        assert!(!s.default_on, "OffFlag requires a default-off spec");
        assert!(
            matches!(s.class, Class::Operational),
            "OffFlag requires an Operational spec"
        );
        assert!(
            matches!(s.parse, ParseKind::House),
            "OffFlag requires a House-parsed spec"
        );
        OffFlag(s)
    }

    /// The variable name.
    pub fn var(&self) -> &'static str {
        self.0.var
    }

    /// The registry entry behind this flag.
    pub fn spec(&self) -> &'static FlagSpec {
        self.0
    }

    /// Unset or non-UTF-8 → `false`; unrecognised → `false` plus one WARN per
    /// variable per process; otherwise [`parse`].
    pub fn enabled(&self) -> bool {
        self.enabled_from(std::env::var(self.0.var).ok().as_deref())
    }

    /// [`enabled`](Self::enabled) for an already-read raw value (`None` =
    /// unset): the same answer and the same once-per-variable WARN for an
    /// unrecognised value, without touching the environment.
    pub fn enabled_from(&self, raw: Option<&str>) -> bool {
        if let Some(v) = raw {
            if !v.trim().is_empty() && parse(v).is_none() {
                warn_once(self.0.var, v);
            }
        }
        Self::eval(raw)
    }

    /// The pure core of [`enabled`](Self::enabled): no environment, no logging.
    pub(crate) fn eval(raw: Option<&str>) -> bool {
        raw.and_then(parse).unwrap_or(false)
    }
}

fn warn_once(var: &'static str, raw: &str) {
    static WARNED: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    let first = WARNED
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .map(|mut seen| seen.insert(var))
        .unwrap_or(false);
    if first {
        tracing::warn!(
            target: "noetl_server::env_flag",
            var,
            value = ?raw,
            "{var} has an unrecognised value; treated as off \
             (use 1/true/yes/on or 0/false/no/off)"
        );
    }
}

/// Specs for the migrated sites. One per read site.
mod spec {
    use super::{Class, FlagSpec, Origin, ParseKind};

    const fn house(var: &'static str, site: &'static str, reason: &'static str) -> FlagSpec {
        FlagSpec {
            var,
            site,
            origin: Origin::Server,
            parse: ParseKind::House,
            class: Class::Operational,
            default_on: false,
            reason,
        }
    }

    pub const CHAIN_ADVANCE: FlagSpec = house(
        crate::chain_advance::CHAIN_ADVANCE_ENV,
        "src/chain_advance.rs::chain_advance_enabled",
        "migrated: shape A",
    );
    pub const EXECUTION_STATUS_FROM_STEPS: FlagSpec = house(
        "NOETL_EXECUTION_STATUS_FROM_STEPS",
        "src/db/queries/event.rs::status_from_steps_enabled",
        "migrated: shape A",
    );
    pub const RESULT_TIER_GC: FlagSpec = house(
        "NOETL_RESULT_TIER_GC",
        "src/services/result_tier_gc.rs::gc_enabled",
        "migrated: shape A; data-safety",
    );
    pub const STATE_SHARD_GC: FlagSpec = house(
        "NOETL_STATE_SHARD_GC",
        "src/services/result_tier_gc.rs::state_shard_gc_enabled",
        "migrated: shape A; data-safety",
    );
    pub const RESULT_TIER_GC_SINK_GATE: FlagSpec = house(
        "NOETL_RESULT_TIER_GC_SINK_GATE",
        "src/services/result_tier_gc.rs::sink_gate_enabled",
        "migrated: shape A; data-safety",
    );
    pub const EHDB_FLOOR_EXACT: FlagSpec = house(
        crate::services::event_archive::FLOOR_EXACT_ENV,
        "src/services/event_archive.rs::floor_exact_enabled",
        "migrated: shape A; data-safety",
    );
    pub const EHDB_CROSSSTORE_PARITY_CONTENT: FlagSpec = house(
        crate::handlers::ehdb_parity::CONTENT_PARITY_ENV,
        "src/handlers/ehdb_parity.rs::content_parity_enabled",
        "migrated: shape B'",
    );
    pub const EHDB_PROJECTION_PARITY_ENABLED: FlagSpec = house(
        crate::handlers::ehdb_projection_parity::PARITY_ENABLED_ENV,
        "src/handlers/ehdb_projection_parity.rs::parity_enabled",
        "migrated: shape B (direct read only)",
    );
    pub const EHDB_EVENTLOG_MIRROR_ASYNC: FlagSpec = house(
        crate::handlers::ehdb_eventlog_mirror_queue::ASYNC_ENV,
        "src/handlers/ehdb_eventlog_mirror_queue.rs::init",
        "migrated: shape B (env_bool deleted)",
    );
    pub const EHDB_PROJECTION_MIRROR_ASYNC: FlagSpec = house(
        crate::handlers::ehdb_projection_mirror_queue::ASYNC_ENV,
        "src/handlers/ehdb_projection_mirror_queue.rs::init",
        "migrated: shape B (env_bool deleted)",
    );
    pub const TEMPLATE_STRICT_TYPES: FlagSpec = house(
        "NOETL_TEMPLATE_STRICT_TYPES",
        "src/config/app.rs::AppConfig::from_env",
        "new (noetl/server#623): exact-token-only template typing; read once at startup",
    );
}

pub const CHAIN_ADVANCE: OffFlag = OffFlag::new(&spec::CHAIN_ADVANCE);
pub const EXECUTION_STATUS_FROM_STEPS: OffFlag = OffFlag::new(&spec::EXECUTION_STATUS_FROM_STEPS);
pub const RESULT_TIER_GC: OffFlag = OffFlag::new(&spec::RESULT_TIER_GC);
pub const STATE_SHARD_GC: OffFlag = OffFlag::new(&spec::STATE_SHARD_GC);
pub const RESULT_TIER_GC_SINK_GATE: OffFlag = OffFlag::new(&spec::RESULT_TIER_GC_SINK_GATE);
pub const EHDB_FLOOR_EXACT: OffFlag = OffFlag::new(&spec::EHDB_FLOOR_EXACT);
pub const EHDB_CROSSSTORE_PARITY_CONTENT: OffFlag =
    OffFlag::new(&spec::EHDB_CROSSSTORE_PARITY_CONTENT);
pub const EHDB_PROJECTION_PARITY_ENABLED: OffFlag =
    OffFlag::new(&spec::EHDB_PROJECTION_PARITY_ENABLED);
pub const EHDB_EVENTLOG_MIRROR_ASYNC: OffFlag = OffFlag::new(&spec::EHDB_EVENTLOG_MIRROR_ASYNC);
pub const EHDB_PROJECTION_MIRROR_ASYNC: OffFlag = OffFlag::new(&spec::EHDB_PROJECTION_MIRROR_ASYNC);
/// `NOETL_TEMPLATE_STRICT_TYPES` (noetl/server#623): read once by
/// `AppConfig::from_env` into `AppConfig::template_options`, never per render.
pub const TEMPLATE_STRICT_TYPES: OffFlag = OffFlag::new(&spec::TEMPLATE_STRICT_TYPES);

/// Every [`OffFlag`]; the typed-coverage guard pairs these with [`FLAGS`].
pub const OFF_FLAGS: &[OffFlag] = &[
    CHAIN_ADVANCE,
    EXECUTION_STATUS_FROM_STEPS,
    RESULT_TIER_GC,
    STATE_SHARD_GC,
    RESULT_TIER_GC_SINK_GATE,
    EHDB_FLOOR_EXACT,
    EHDB_CROSSSTORE_PARITY_CONTENT,
    EHDB_PROJECTION_PARITY_ENABLED,
    EHDB_EVENTLOG_MIRROR_ASYNC,
    EHDB_PROJECTION_MIRROR_ASYNC,
    TEMPLATE_STRICT_TYPES,
];

// ---------------------------------------------------------------------------
// Registry (design §5). Per read site, not unique by variable. Sites outside the
// migrated set are `file:line` at the time of writing and are informational.
// ---------------------------------------------------------------------------

const fn raw(
    var: &'static str,
    site: &'static str,
    parse: &'static str,
    class: Class,
    default_on: bool,
    reason: &'static str,
) -> FlagSpec {
    FlagSpec {
        var,
        site,
        origin: Origin::Server,
        parse: ParseKind::Raw(parse),
        class,
        default_on,
        reason,
    }
}

const fn core_gate(var: &'static str, site: &'static str, reason: &'static str) -> FlagSpec {
    FlagSpec {
        var,
        site,
        origin: Origin::Core,
        parse: ParseKind::CoreHouse,
        class: Class::Gate,
        default_on: false,
        reason,
    }
}

const fn envy(
    var: &'static str,
    site: &'static str,
    class: Class,
    default_on: bool,
    reason: &'static str,
) -> FlagSpec {
    FlagSpec {
        var,
        site,
        origin: Origin::Server,
        parse: ParseKind::Envy,
        class,
        default_on,
        reason,
    }
}

const fn ehdb_external(site: &'static str) -> FlagSpec {
    FlagSpec {
        var: "NOETL_CHAIN_POPULATE",
        site,
        origin: Origin::External(External::Ehdb),
        parse: ParseKind::Raw("ehdb_l0::chain_populator::populator_enabled()"),
        class: Class::External,
        default_on: false,
        reason: "external: ehdb_l0 chain populator, owned by F5",
    }
}

const fn strict(var: &'static str, site: &'static str) -> FlagSpec {
    FlagSpec {
        var,
        site,
        origin: Origin::Server,
        parse: ParseKind::HouseStrict,
        class: Class::Operational,
        default_on: false,
        reason: "migrated: shape C via parse_flag; data-safety",
    }
}

const EQ_TRUE: &str = "== \"true\"";
const TRIM_EQ_TRUE: &str = "trim() == \"true\"";
const HOUSE_SHAPE_A: &str = "trim+ascii_lower in 1|true|yes|on (shape A)";

/// Every repo-owned boolean read site. Kept one row per site for review.
#[rustfmt::skip]
pub const FLAGS: &[FlagSpec] = &[
    // ---- Migrated: 11 sites, 12 variables ----
    spec::CHAIN_ADVANCE,
    spec::EXECUTION_STATUS_FROM_STEPS,
    spec::RESULT_TIER_GC,
    spec::STATE_SHARD_GC,
    spec::RESULT_TIER_GC_SINK_GATE,
    spec::EHDB_FLOOR_EXACT,
    spec::EHDB_CROSSSTORE_PARITY_CONTENT,
    spec::EHDB_PROJECTION_PARITY_ENABLED,
    spec::EHDB_EVENTLOG_MIRROR_ASYNC,
    spec::EHDB_PROJECTION_MIRROR_ASYNC,
    strict("NOETL_EHDB_ARCHIVE_ENABLED", "src/services/event_archive.rs::RetentionConfig::from_env"),
    strict("NOETL_EHDB_PRUNE_ENABLED", "src/services/event_archive.rs::RetentionConfig::from_env"),
    // ---- New house-parsed OffFlags (born on the house vocabulary) ----
    spec::TEMPLATE_STRICT_TYPES,
    // ---- Gates: route-mounting direct reads ----
    raw("NOETL_MCP_SERVER", "src/handlers/mcp_server.rs:83", EQ_TRUE, Class::Gate, false, "mounts /mcp route"),
    raw("NOETL_AGENT_ENDPOINT", "src/handlers/agent_endpoint.rs:101", EQ_TRUE, Class::Gate, false, "mounts agent endpoint routes"),
    raw("NOETL_DSL_KB", "src/handlers/dsl.rs:60", EQ_TRUE, Class::Gate, false, "mounts DSL knowledge-base routes"),
    raw("NOETL_REGISTRY_ENABLED", "src/lib.rs::registry_enabled", HOUSE_SHAPE_A, Class::Gate, false, "mounts /api/internal/registry routes, creates table"),
    raw("NOETL_CATALOG_CAS", "src/services/catalog_cas.rs:59", TRIM_EQ_TRUE, Class::Gate, false, "mounts catalog CAS routes"),
    raw("NOETL_EHGRAPH_EMBEDDED", "src/ehgraph_embedded.rs:104", EQ_TRUE, Class::Gate, false, "mounts embedded graph"),
    raw("NOETL_CATALOG_DISCOVERY", "src/services/catalog_peer.rs:126", TRIM_EQ_TRUE, Class::Gate, false, "mounts catalog discovery routes"),
    raw("NOETL_CATALOG_REMOTE_SERVE", "src/services/catalog_remote.rs:138", TRIM_EQ_TRUE, Class::Gate, false, "mounts remote serve to peers"),
    // ---- Gate: dispatch on an always-mounted route ----
    raw("NOETL_EVENTS_ARROW_INGEST", "src/handlers/events_arrow.rs:78", "trim+ascii_lower in enabled|true|1", Class::Gate, false, "dispatch: selects the Arrow ingest branch"),
    // ---- Gates: code admission in local orchestrate-core (F3: house vocabulary, fail closed) ----
    core_gate("NOETL_TOOL_KIND_MCP", "orchestrate-core/src/playbook.rs::ToolKindGates::from_lookup", "code admission: tool.kind mcp; F3, was == \"true\""),
    core_gate("NOETL_TOOL_KIND_AGENT", "orchestrate-core/src/playbook.rs::ToolKindGates::from_lookup", "code admission: tool.kind agent; F3, was == \"true\""),
    core_gate("NOETL_CHAIN_CERT", "orchestrate-core/src/chain_cert.rs::fold_skip_from_raw", "code admission: certified fold; F3, was exact 1|true|on"),
    // ---- Gates: trust, credential and code selection ----
    raw("NOETL_INSTANCE_REGISTRY", "src/instances/mod.rs:149", EQ_TRUE, Class::Gate, false, "trust: mounts instance registry routes"),
    raw("NOETL_INSTANCE_PUSH", "src/instances/mod.rs:747", EQ_TRUE, Class::Gate, false, "trust: push delivery to instances"),
    raw("NOETL_EHGRAPH_TOPOLOGY_WRITER", "src/instances/graph.rs:220", EQ_TRUE, Class::Gate, false, "trust: topology writer with token credential"),
    raw("NOETL_CATALOG_PINNING", "src/services/catalog_cas.rs:60", TRIM_EQ_TRUE, Class::Gate, false, "code selection: catalog pinning"),
    raw("NOETL_CATALOG_HOT_RELOAD", "src/services/catalog_cas.rs:61", TRIM_EQ_TRUE, Class::Gate, false, "code selection: catalog hot reload"),
    raw("NOETL_CATALOG_URI_FETCH", "src/services/catalog_peer.rs:137", TRIM_EQ_TRUE, Class::Gate, false, "trust: direct URI fetch of code"),
    raw("NOETL_CATALOG_REMOTE_CALLS", "src/services/catalog_remote.rs:136", TRIM_EQ_TRUE, Class::Gate, false, "trust: remote catalog calls to peers"),
    raw("NOETL_CATALOG_REMOTE_PUSH", "src/services/catalog_remote.rs:928", TRIM_EQ_TRUE, Class::Gate, false, "trust: held peer requests; mounts wait route"),
    raw("NOETL_ALLOW_INSECURE_DEFAULT_KEY", "src/main.rs:1235", HOUSE_SHAPE_A, Class::Gate, false, "credential: permits the all-zeros encryption key"),
    raw("NOETL_SECRET_AUDIT_REQUIRED", "src/services/secret_audit.rs:218", "exact 1|true|TRUE|yes|YES", Class::Gate, false, "credential: strict secret audit"),
    raw("NOETL_AUTH_VERIFY_SIGNATURE", "src/handlers/auth_verify.rs:86", "tri-state: shadow|log|observe; true|1|enforce|on; else off", Class::Gate, false, "trust: JWT signature enforcement"),
    // ---- Deferred to F1 (parse unchanged; converting them changes results) ----
    raw("NOETL_EHDB_EMBEDDED", "src/handlers/ehdb_embedded.rs:49", EQ_TRUE, Class::Operational, false, "deferred F1: strict == true"),
    raw("NOETL_EHDB_PROJECTION_SERVE_ON_BEHIND", "src/handlers/ehdb_projection_fold.rs:1654", EQ_TRUE, Class::Operational, false, "deferred F1: strict == true"),
    raw("NOETL_EHDB_MIRROR_REPAIR_SWEEP", "src/handlers/ehdb_mirror_repair_sweep.rs:80", TRIM_EQ_TRUE, Class::Operational, false, "deferred F1: strict trim == true"),
    raw("NOETL_EHDB_TAIL_REPLICATION", "src/handlers/ehdb_embedded.rs:1009", "eq_ignore_ascii_case(\"true\") || == \"1\"", Class::Operational, false, "deferred F1: no trim, no yes/on"),
    raw("NOETL_EHDB_REPLICA_BACKFILL", "src/handlers/ehdb_embedded.rs:1030", "eq_ignore_ascii_case(\"true\") || == \"1\"", Class::Operational, false, "deferred F1: no trim, no yes/on"),
    raw("NOETL_EHDB_SINK_MIRROR", "src/handlers/ehdb_eventlog_mirror.rs:565", "trim+ascii_lower in 1|true|on|enabled", Class::Operational, false, "deferred F1: accepts enabled"),
    raw("NOETL_EHDB_TAIL_CLEANUP", "src/handlers/ehdb_embedded.rs:998", "off iff eq_ignore_ascii_case(\"false\") || == \"0\"", Class::Operational, true, "deferred F1: default-on opt-out"),
    raw("NOETL_RUNTIME_REGISTRY", "src/runtime_registry.rs:72", "off iff exact false|0|off", Class::Operational, true, "deferred F1: default-on opt-out"),
    raw("NOETL_REFS_IN_STATE", "src/handlers/ehdb_projection_fold.rs:260", "trim().parse::<bool>(), else true", Class::Operational, true, "deferred F1: direct read of the envy field's var"),
    // ---- External: reached only through ehdb_l0 (recorded, not parsed) ----
    ehdb_external("src/db/queries/event_chain.rs:250"),
    ehdb_external("src/handlers/chain_retention.rs:221"),
    ehdb_external("src/handlers/chain_populate.rs:192"),
    // ---- AppConfig envy bool fields (true/false only; else startup aborts) ----
    envy("NOETL_DEBUG", "src/config/app.rs:28", Class::Envy, false, "debug mode"),
    envy("NOETL_ENABLE_GCP_TOKEN_API", "src/config/app.rs:36", Class::Gate, true, "route gate, currently unused"),
    envy("NOETL_DISABLE_METRICS", "src/config/app.rs:40", Class::Gate, false, "unmounts /metrics"),
    envy("NOETL_REFS_IN_STATE", "src/config/app.rs:56", Class::Envy, true, "references kept out of state"),
    envy("NOETL_PROJECTOR_OWNS_SNAPSHOT", "src/config/app.rs:68", Class::Envy, false, "projector owns snapshot"),
    envy("NOETL_ORCHESTRATE_PLUGIN_DRIVE", "src/config/app.rs:87", Class::Envy, true, "plugin drive"),
    envy("NOETL_ORCH_RETRIGGER_ON_CLEAR", "src/config/app.rs:106", Class::Envy, false, "retrigger on clear"),
    envy("NOETL_SERVER_ADVANCE_API", "src/config/app.rs:126", Class::Gate, false, "mounts the worker advance API"),
    envy("NOETL_LOCAL_DRIVE_SWEEP", "src/config/app.rs:153", Class::Envy, true, "local drive sweeper"),
    envy("NOETL_INGEST_CATALOG_FROM_DESCRIPTOR", "src/config/app.rs:172", Class::Envy, false, "catalog from descriptor"),
    envy("NOETL_PLAYBOOK_PARSE_CACHE", "src/config/app.rs:178", Class::Envy, false, "parsed playbook cache"),
    envy("NOETL_EVENT_PUBLISH_BATCH", "src/config/app.rs:197", Class::Envy, false, "batched event publish"),
    envy("NOETL_EXECUTION_WAIT", "src/config/app.rs:206", Class::Gate, false, "mounts /api/executions/{id}/wait"),
    envy("NOETL_PLAYBOOK_AWAIT_PARK", "src/config/app.rs:218", Class::Envy, false, "await park"),
    envy("NOETL_EVENT_INGEST_PUBLISH_ONLY", "src/config/app.rs:237", Class::Envy, false, "publish-only ingest"),
    envy("NOETL_AUTO_RECREATE_RUNTIME", "src/config/app.rs:241", Class::Envy, true, "recreate a missing runtime"),
    envy("NOETL_SHARD_SUBJECT_ROUTE", "src/config/app.rs:311", Class::Envy, false, "shard subject routing"),
    envy("NOETL_PERMANENT_LOG_LEAN", "src/config/app.rs:374", Class::Envy, false, "lean permanent log"),
    envy("NOETL_STATE_BUILD_PARITY_CHECK", "src/config/app.rs:416", Class::Envy, false, "state build parity check"),
    envy("NOETL_ATOMIC_ITEM_CONTEXT", "src/config/app.rs:488", Class::Envy, false, "atomic item context"),
    envy("NOETL_OFFSERVER_ATTACH_TAIL", "src/config/app.rs:516", Class::Envy, false, "attach tail events"),
    envy("NOETL_RESULT_URI_ACCEPT", "src/config/app.rs:582", Class::Envy, false, "result URI accept"),
    envy("NOETL_RESULT_MINT_AUTHORITATIVE", "src/config/app.rs:606", Class::Envy, false, "authoritative result mint"),
    envy("NOETL_RESULT_STORE_DUAL_WRITE", "src/config/app.rs:633", Class::Envy, true, "result store dual write"),
    envy("NOETL_EXECUTION_AFFINITY", "src/config/app.rs:686", Class::Envy, false, "execution affinity forwarding"),
    envy("NOETL_SHARD_INDEX_FROM_HOSTNAME", "src/config/app.rs:707", Class::Envy, false, "shard index from hostname"),
    envy("NOETL_ORPHAN_SWEEP_ENABLED", "src/config/app.rs:739", Class::Envy, false, "orphan sweep"),
    envy("NOETL_NONCONVERGENCE_SWEEP_ENABLED", "src/config/app.rs:812", Class::Envy, false, "nonconvergence sweep"),
    envy("NOETL_EHDB_CROSSSTORE_PARITY_ENABLED", "src/config/app.rs:910", Class::Envy, false, "cross-store parity sampler"),
    envy("NOETL_EHDB_PROJECTION_PARITY_ENABLED", "src/config/app.rs:929", Class::Envy, false, "projection parity sampler"),
];

/// `NOETL_*` variables the server or core reads that are not booleans
/// (or are multi-valued modes).
pub const NON_BOOLEAN: &[&str] = &[
    "NOETL_AGENT_CALLBACK_ORIGINS",
    "NOETL_AUTH0_AUDIENCE",
    "NOETL_AUTH0_DOMAIN",
    "NOETL_AUTH_JWKS_TTL_SECS",
    "NOETL_AUTH_JWT_LEEWAY_SECS",
    "NOETL_AUTH_MINT_KEY",
    "NOETL_AWS_SM_ENDPOINT",
    "NOETL_AWS_STS_DURATION_SECS",
    "NOETL_AWS_STS_ENDPOINT_OVERRIDE",
    "NOETL_AZURE_AAD_HOST",
    "NOETL_AZURE_IMDS_TOKEN_URL",
    "NOETL_AZURE_KEYVAULT_API_VERSION",
    "NOETL_AZURE_KEYVAULT_DNS_SUFFIX",
    "NOETL_AZURE_OAUTH_SCOPE",
    "NOETL_CATALOG_ADVERT_SECS",
    "NOETL_CATALOG_LOG",
    "NOETL_CATALOG_PARSE_ON_REGISTER",
    "NOETL_CATALOG_PEERS",
    "NOETL_CATALOG_PEER_KEY_FILE",
    "NOETL_CATALOG_READ_CACHE_SECS",
    "NOETL_CATALOG_READ_SOURCE",
    "NOETL_CATALOG_REMOTE_MODE",
    "NOETL_CATALOG_REMOTE_SERVE_ALLOW",
    "NOETL_CATALOG_SELF_URL",
    "NOETL_CATALOG_SNAPSHOT",
    "NOETL_CATALOG_SNAPSHOT_MAX_BYTES",
    "NOETL_CATALOG_URI_ALLOW",
    "NOETL_CHAIN_INVARIANT_SAMPLE_SECS",
    "NOETL_CHAIN_INVARIANT_WINDOW_HOURS",
    "NOETL_CHAIN_POPULATE_DIR",
    "NOETL_CHAIN_RETENTION_HOURS",
    "NOETL_CHAIN_RETENTION_INTERVAL_SECS",
    "NOETL_CHAIN_RETENTION_MAX_PER_PASS",
    "NOETL_CHAIN_SOURCE",
    "NOETL_CLUSTER_DSN",
    "NOETL_COMMAND_BUS",
    "NOETL_COMMAND_CONTEXT_MAX_BYTES",
    "NOETL_DATABASE_ROUTES_AUTH",
    "NOETL_EHDB_ARCHIVE_BUCKET",
    "NOETL_EHDB_ARCHIVE_ENDPOINT",
    "NOETL_EHDB_ARCHIVE_INTERVAL_SECS",
    "NOETL_EHDB_ARCHIVE_KNOWN_PATH",
    "NOETL_EHDB_ARCHIVE_KNOWN_PERSIST",
    "NOETL_EHDB_ARCHIVE_MAX_PER_PASS",
    "NOETL_EHDB_ARCHIVE_RETOUCH",
    "NOETL_EHDB_EMBEDDED_DIR",
    "NOETL_EHDB_EVENTLOG_MIRROR_DRAIN_CONCURRENCY",
    "NOETL_EHDB_EVENTLOG_MIRROR_DRAIN_MAX_BATCHES",
    "NOETL_EHDB_EVENTLOG_MIRROR_ENQUEUE_TIMEOUT_MS",
    "NOETL_EHDB_EVENTLOG_MIRROR_FLUSH_TIMEOUT_MS",
    "NOETL_EHDB_EVENTLOG_MIRROR_MAX_RETRIES",
    "NOETL_EHDB_EVENTLOG_MIRROR_QUEUE_CAPACITY",
    "NOETL_EHDB_EVENTLOG_MIRROR_RETRY_BACKOFF_MS",
    "NOETL_EHDB_EVENTLOG_MIRROR_RETRY_LANES",
    "NOETL_EHDB_EVENTLOG_MIRROR_SOURCE",
    "NOETL_EHDB_MIRROR_REPAIR_INTERVAL_SECS",
    "NOETL_EHDB_MIRROR_REPAIR_LOOKBACK_MINS",
    "NOETL_EHDB_MIRROR_REPAIR_MAX_PER_PASS",
    "NOETL_EHDB_PROJECTION_MIRROR_DRAIN_MAX",
    "NOETL_EHDB_PROJECTION_MIRROR_ENQUEUE_TIMEOUT_MS",
    "NOETL_EHDB_PROJECTION_MIRROR_FLUSH_TIMEOUT_MS",
    "NOETL_EHDB_PROJECTION_MIRROR_QUEUE_CAPACITY",
    "NOETL_EHDB_PROJECTION_MIRROR_SOURCE",
    "NOETL_EHDB_PROJECTION_PARITY_LAG_TOLERANCE_SECS",
    "NOETL_EHDB_PROJECTION_READ_SOURCE",
    "NOETL_EHDB_RECOVERY_SOURCE",
    "NOETL_EHDB_REPLICA_GCS_BUCKET",
    "NOETL_EHDB_REPLICA_GCS_ENDPOINT",
    "NOETL_EHDB_REPLICA_GCS_PREFIX",
    "NOETL_EHDB_RETENTION_HOURS",
    "NOETL_EHDB_SEAL_MAX_AGE_SECS",
    "NOETL_EHDB_SEAL_TICK_SECS",
    "NOETL_EHDB_TAIL_REPLICATION_TICK_SECS",
    "NOETL_EHDB_WORKER_QUERY_URL",
    "NOETL_EHGRAPH_CONFIG",
    "NOETL_EHGRAPH_HOST_ORDINAL",
    "NOETL_EHGRAPH_HOST_REPLICAS",
    "NOETL_EHGRAPH_TOPOLOGY_NAMESPACE",
    "NOETL_EHGRAPH_TOPOLOGY_TOKEN_FILE",
    "NOETL_ENCRYPTION_KEY",
    "NOETL_EVENT_BUS",
    "NOETL_EVENT_BUS_WRITER_ADDRS",
    "NOETL_EVENT_SHARD_COUNT",
    "NOETL_GCP_IAM_CREDENTIALS_ENDPOINT",
    "NOETL_GCP_IAM_LIFETIME_SECS",
    "NOETL_GCP_IMPERSONATE_SA",
    "NOETL_GCP_KMS_KEY",
    "NOETL_GCP_METADATA_TOKEN_URL",
    "NOETL_GCP_SM_ENDPOINT",
    "NOETL_INSTANCE_AUDIENCE",
    "NOETL_INSTANCE_MAX",
    "NOETL_INSTANCE_PUSH_CONCURRENCY",
    "NOETL_INSTANCE_PUSH_ORIGINS",
    "NOETL_INSTANCE_SKEW_SECS",
    "NOETL_INSTANCE_STORE",
    "NOETL_INSTANCE_TRUST",
    "NOETL_INSTANCE_TRUSTED_IDS",
    "NOETL_INTERNAL_API_TOKEN",
    "NOETL_INTERNAL_AUTH_MODE",
    "NOETL_K8S_API_URL",
    "NOETL_K8S_CA_FILE",
    "NOETL_K8S_NAMESPACE",
    "NOETL_K8S_TOKEN",
    "NOETL_K8S_TOKEN_FILE",
    "NOETL_KMS_PROVIDER",
    "NOETL_OBJECT_STORE_BACKEND",
    "NOETL_OBJECT_STORE_GCS_AUTH",
    "NOETL_OBJECT_STORE_GCS_BUCKET",
    "NOETL_OBJECT_STORE_GCS_ENDPOINT",
    "NOETL_OBJECT_STORE_GCS_TOKEN",
    "NOETL_PG_STATEMENT_CACHE_CAPACITY",
    "NOETL_POSTGRES_EXECUTE_MAX_ROWS",
    "NOETL_POSTGRES_EXECUTE_TIMEOUT_MS",
    "NOETL_PUBLIC_SERVER_URL",
    "NOETL_RECONCILE_MAX_NOOPS",
    "NOETL_RESULT_CELL",
    "NOETL_RESULT_CELL_ENV",
    "NOETL_RESULT_CELL_REGION",
    "NOETL_RESULT_SHARD_COUNT",
    "NOETL_RUNTIME_EXECUTION_TTL_SECS",
    "NOETL_RUNTIME_HEARTBEAT_SECS",
    "NOETL_RUNTIME_TTL_SECS",
    "NOETL_SCHEMA",
    "NOETL_SECRET_BROKER_REGISTRY",
    "NOETL_SECRET_BROKER_TIMEOUT_SECS",
    "NOETL_SECRET_PROVIDER_TTL_SECONDS",
    "NOETL_SERVER_MACHINE_ID",
    "NOETL_SERVER_REGION",
    "NOETL_SHARDS",
    "NOETL_SHARD_COUNT",
    "NOETL_SHARD_INDEX",
    "NOETL_STATE_SHARD_OPEN_GRACE_MULTIPLIER",
    "NOETL_SYSTEM_PLUGIN_DIR",
    "NOETL_TLS_CERT",
    "NOETL_TLS_CLIENT_CA",
    "NOETL_TLS_KEY",
    "NOETL_VAULT_CA_FILE",
    "NOETL_VAULT_KV_MOUNT",
    "NOETL_VAULT_TOKEN_FILE",
];

/// `NOETL_*` literals that name variables this server does not read (worker
/// variables carried by `orchestrate-core` tables and docs).
pub const NON_FLAG: &[&str] = &[
    "NOETL_AGENT_MAX_TOOL_CALLS",
    "NOETL_AGENT_TOOL_TIMEOUT_SECS",
    "NOETL_EHDB_CATALOG_MIRROR_SOURCE",
    "NOETL_EVENT_EMIT_OUTAGE_BUDGET_SECS",
    "NOETL_EVENT_RESULT_CONTEXT_MAX_BYTES",
    "NOETL_MCP_REQUEST_TIMEOUT_SECONDS",
    "NOETL_TASK_SEQUENCE_MAX_ITERATIONS",
    "NOETL_WASM_FUEL",
    "NOETL_WASM_MAX_MEMORY_MB",
    "NOETL_WASM_TIMEOUT_MS",
    "NOETL_WORKER_AGENT_PLAYBOOK_TOOLS",
    "NOETL_WORKER_AGENT_TOOL",
    "NOETL_WORKER_DRAIN_TIMEOUT_SECS",
];

/// Names built at runtime: `format!("{var}_FILE")` over
/// `secrets::file_env::HYDRATED`, filtered to `NOETL_`. Secret paths, not flags.
pub const DERIVED: &[&str] = &["NOETL_ENCRYPTION_KEY_FILE", "NOETL_INTERNAL_API_TOKEN_FILE"];

#[cfg(test)]
mod guards {
    //! Registry guards (design §5). Lexical by design: they keep the inventory
    //! complete; they do not enforce how a new flag is parsed (that is F6).

    use super::*;
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};

    /// Roots whose non-test code the inventory covers, relative to the crate.
    const ROOTS: [&str; 2] = ["src", "orchestrate-core/src"];
    /// Files allowed to contain the bare envy prefix literal.
    const ENVY_PREFIX_SITES: [&str; 2] = ["src/config/app.rs", "src/config/database.rs"];
    /// The only file allowed to build a `<VAR>_FILE` name.
    const DERIVED_SITE: &str = "src/secrets/file_env.rs";

    fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap_or_else(|e| panic!("{dir:?}: {e}")) {
            let path = entry.unwrap().path();
            if path.is_dir() {
                rs_files(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }

    /// `(crate-relative path, non-test text)` for every covered file. Non-test
    /// means the file minus its inline test modules (a `#[cfg(test)]` line
    /// followed by `mod … {`, skipped by naive brace depth). Other `#[cfg(test)]`
    /// items (out-of-line `mod x;`, test-only fns) are kept, and live code after
    /// a test module is still covered.
    fn non_test_sources() -> Vec<(String, String)> {
        let base = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut files = Vec::new();
        for root in ROOTS {
            rs_files(&base.join(root), &mut files);
        }
        files.sort();
        files
            .into_iter()
            .map(|p| {
                let rel = p
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                let text = std::fs::read_to_string(&p).unwrap();
                let lines: Vec<&str> = text.lines().collect();
                let mut cut = String::new();
                let mut i = 0;
                while i < lines.len() {
                    let line = lines[i];
                    let next = lines.get(i + 1).map_or("", |l| l.trim());
                    let inline_mod = (next.starts_with("mod ") || next.starts_with("pub mod "))
                        && next.ends_with('{');
                    if line.trim_start().starts_with("#[cfg(test)]") && inline_mod {
                        // Skip the module body by naive brace depth.
                        let mut depth = 0i64;
                        i += 1;
                        while i < lines.len() {
                            depth += lines[i].matches('{').count() as i64;
                            depth -= lines[i].matches('}').count() as i64;
                            i += 1;
                            if depth <= 0 {
                                break;
                            }
                        }
                        continue;
                    }
                    cut.push_str(line);
                    cut.push('\n');
                    i += 1;
                }
                (rel, cut)
            })
            .filter(|(rel, _)| rel != "src/env_flag.rs")
            .collect()
    }

    /// Every `"NOETL_…` literal token (the name up to the first non-name char).
    fn literal_names(text: &str) -> Vec<String> {
        text.match_indices("\"NOETL_")
            .map(|(at, _)| {
                text[at + 1..]
                    .chars()
                    .take_while(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == '_')
                    .collect()
            })
            .collect()
    }

    fn flag_vars() -> BTreeSet<&'static str> {
        FLAGS.iter().map(|f| f.var).collect()
    }

    /// §5.1: every literal name in non-test `src/` and `orchestrate-core/src` is
    /// listed exactly once across the buckets.
    #[test]
    fn every_noetl_literal_is_inventoried() {
        let flags = flag_vars();
        let non_boolean: BTreeSet<_> = NON_BOOLEAN.iter().copied().collect();
        let non_flag: BTreeSet<_> = NON_FLAG.iter().copied().collect();
        let derived: BTreeSet<_> = DERIVED.iter().copied().collect();
        assert_eq!(
            non_boolean.len(),
            NON_BOOLEAN.len(),
            "NON_BOOLEAN has duplicates"
        );
        assert_eq!(non_flag.len(), NON_FLAG.len(), "NON_FLAG has duplicates");
        for (a, an, b, bn) in [
            (&flags, "FLAGS", &non_boolean, "NON_BOOLEAN"),
            (&flags, "FLAGS", &non_flag, "NON_FLAG"),
            (&non_boolean, "NON_BOOLEAN", &non_flag, "NON_FLAG"),
            (&flags, "FLAGS", &derived, "DERIVED"),
            (&non_boolean, "NON_BOOLEAN", &derived, "DERIVED"),
            (&non_flag, "NON_FLAG", &derived, "DERIVED"),
        ] {
            let both: Vec<_> = a.intersection(b).collect();
            assert!(both.is_empty(), "in both {an} and {bn}: {both:?}");
        }

        let mut seen = BTreeSet::new();
        let mut missing = Vec::new();
        for (rel, text) in non_test_sources() {
            for name in literal_names(&text) {
                if name == "NOETL_" {
                    continue; // the envy prefix; guard below
                }
                let known = flags.contains(name.as_str())
                    || non_boolean.contains(name.as_str())
                    || non_flag.contains(name.as_str())
                    || derived.contains(name.as_str());
                if !known {
                    missing.push(format!("{name} ({rel})"));
                }
                seen.insert(name);
            }
        }
        missing.sort();
        missing.dedup();
        assert!(
            missing.is_empty(),
            "NOETL_* names not in env_flag::FLAGS / NON_BOOLEAN / NON_FLAG / DERIVED: \
             {missing:#?}"
        );

        // No stale entries in the literal-only buckets.
        let stale: Vec<_> = non_boolean
            .union(&non_flag)
            .filter(|n| !seen.contains(**n))
            .collect();
        assert!(
            stale.is_empty(),
            "listed but no longer in the source: {stale:?}"
        );
    }

    /// §5.2: the only constructed names are the envy prefix and
    /// `format!("{var}_FILE")` over `file_env::HYDRATED`.
    #[test]
    fn constructed_names_are_allowlisted() {
        let expected: Vec<String> = crate::secrets::file_env::HYDRATED
            .iter()
            .filter(|v| v.starts_with("NOETL_"))
            .map(|v| format!("{v}_FILE"))
            .collect();
        assert_eq!(DERIVED.to_vec(), expected);

        let mut offenders = Vec::new();
        for (rel, text) in non_test_sources() {
            if text.contains("\"NOETL_\"") && !ENVY_PREFIX_SITES.contains(&rel.as_str()) {
                offenders.push(format!("{rel}: bare \"NOETL_\" literal"));
            }
            if text.contains("NOETL_{") {
                offenders.push(format!("{rel}: NOETL_ name built by format!"));
            }
            if text.contains("}_FILE") && rel != DERIVED_SITE {
                offenders.push(format!("{rel}: _FILE name built by format!"));
            }
            for (at, _) in text.match_indices("concat!(") {
                let tail: String = text[at..].chars().take(200).collect();
                let call = tail.split(')').next().unwrap_or("");
                if call.contains("NOETL_") || call.contains("_FILE") {
                    offenders.push(format!("{rel}: concat! builds a NOETL_/_FILE name"));
                }
            }
        }
        assert!(offenders.is_empty(), "{offenders:#?}");
    }

    /// The `"NOETL_"` prefix literal is still where envy uses it — otherwise the
    /// allowlist above is stale.
    #[test]
    fn envy_prefix_sites_are_current() {
        let sources = non_test_sources();
        for site in ENVY_PREFIX_SITES {
            let text = &sources.iter().find(|(r, _)| r == site).unwrap().1;
            assert!(text.contains("envy::prefixed(\"NOETL_\")"), "{site}");
        }
        let file_env = &sources.iter().find(|(r, _)| r == DERIVED_SITE).unwrap().1;
        assert!(file_env.contains("format!(\"{var}_FILE\")"));
    }

    /// §5.3: the `pub _: bool` fields of `AppConfig` are exactly the envy entries.
    #[test]
    fn envy_bool_fields_match_registry() {
        let src = include_str!("config/app.rs");
        let body = src
            .split_once("pub struct AppConfig {")
            .expect("AppConfig moved")
            .1
            .split_once("\n}")
            .expect("AppConfig body")
            .0;
        let fields: BTreeSet<String> = body
            .lines()
            .map(str::trim)
            .filter_map(|l| l.strip_prefix("pub "))
            .filter_map(|l| l.strip_suffix(": bool,"))
            .map(|name| format!("NOETL_{}", name.to_ascii_uppercase()))
            .collect();
        let envy: BTreeSet<String> = FLAGS
            .iter()
            .filter(|f| f.parse == ParseKind::Envy)
            .map(|f| f.var.to_string())
            .collect();
        assert_eq!(fields, envy);
        for f in FLAGS.iter().filter(|f| f.parse == ParseKind::Envy) {
            assert!(
                matches!(f.class, Class::Envy | Class::Gate),
                "{} is envy-parsed but classed {:?}",
                f.var,
                f.class
            );
        }
        for f in FLAGS.iter().filter(|f| f.class == Class::Envy) {
            assert_eq!(f.parse, ParseKind::Envy, "{}", f.var);
        }
    }

    /// §5.4: every Operational/House/default-off spec has an `OffFlag`, and every
    /// `OffFlag` has a spec in `FLAGS`.
    #[test]
    fn typed_coverage() {
        let typed: Vec<&FlagSpec> = OFF_FLAGS.iter().map(|f| f.spec()).collect();
        for f in FLAGS {
            let house_off =
                f.class == Class::Operational && f.parse == ParseKind::House && !f.default_on;
            assert_eq!(
                house_off,
                typed.contains(&f),
                "{} @ {}: OffFlag coverage mismatch",
                f.var,
                f.site
            );
            if f.parse == ParseKind::House {
                assert!(
                    house_off,
                    "{} is House-parsed but not a default-off OffFlag",
                    f.var
                );
            }
        }
        for t in &typed {
            assert!(FLAGS.contains(*t), "OffFlag {} has no FLAGS entry", t.var);
        }
        let vars: BTreeSet<_> = OFF_FLAGS.iter().map(|f| f.var()).collect();
        assert_eq!(vars.len(), OFF_FLAGS.len(), "duplicate OffFlag");
        assert_eq!(
            OFF_FLAGS.len(),
            11,
            "design §2: ten OffFlag sites, plus NOETL_TEMPLATE_STRICT_TYPES (noetl/server#623)"
        );
    }

    /// Design §2: exactly the migrated set uses the house parse, plus flags
    /// born on the house vocabulary after the migration (listed with a note).
    #[test]
    fn migrated_set_is_exactly_the_design() {
        let mut house: Vec<&str> = FLAGS
            .iter()
            .filter(|f| matches!(f.parse, ParseKind::House | ParseKind::HouseStrict))
            .map(|f| f.var)
            .collect();
        house.sort();
        assert_eq!(
            house,
            [
                "NOETL_CHAIN_ADVANCE",
                "NOETL_EHDB_ARCHIVE_ENABLED",
                "NOETL_EHDB_CROSSSTORE_PARITY_CONTENT",
                "NOETL_EHDB_EVENTLOG_MIRROR_ASYNC",
                "NOETL_EHDB_FLOOR_EXACT",
                "NOETL_EHDB_PROJECTION_MIRROR_ASYNC",
                "NOETL_EHDB_PROJECTION_PARITY_ENABLED",
                "NOETL_EHDB_PRUNE_ENABLED",
                "NOETL_EXECUTION_STATUS_FROM_STEPS",
                "NOETL_RESULT_TIER_GC",
                "NOETL_RESULT_TIER_GC_SINK_GATE",
                "NOETL_STATE_SHARD_GC",
                // Not a migration: a new flag born house-parsed (noetl/server#623).
                "NOETL_TEMPLATE_STRICT_TYPES",
            ]
        );
        for f in FLAGS
            .iter()
            .filter(|f| matches!(f.parse, ParseKind::House | ParseKind::HouseStrict))
        {
            assert_eq!(f.class, Class::Operational, "{}", f.var);
            assert!(!f.default_on, "{}", f.var);
        }
    }

    /// F3: exactly the three core code-admission gates read the core's house
    /// vocabulary, and they stay default-off gates.
    #[test]
    fn core_gates_are_exactly_f3() {
        use noetl_orchestrate_core::playbook::{TOOL_KIND_AGENT_ENV, TOOL_KIND_MCP_ENV};
        let mut core: Vec<&str> = FLAGS
            .iter()
            .filter(|f| f.parse == ParseKind::CoreHouse)
            .map(|f| f.var)
            .collect();
        core.sort();
        assert_eq!(
            core,
            [
                "NOETL_CHAIN_CERT",
                "NOETL_TOOL_KIND_AGENT",
                "NOETL_TOOL_KIND_MCP",
            ]
        );
        for f in FLAGS.iter().filter(|f| f.origin == Origin::Core) {
            assert_eq!(f.parse, ParseKind::CoreHouse, "{}", f.var);
            assert_eq!(f.class, Class::Gate, "{}", f.var);
            assert!(!f.default_on, "{}", f.var);
        }
        // The variable names the core reads are the ones registered.
        assert!(
            core.contains(&TOOL_KIND_MCP_ENV) && core.contains(&TOOL_KIND_AGENT_ENV)
        );
    }

    /// The vocabulary itself.
    #[test]
    fn parse_vocabulary() {
        for t in ["1", "true", "yes", "on", " TRUE ", "On"] {
            assert_eq!(parse(t), Some(true), "{t:?}");
        }
        for f in ["0", "false", "no", "off", "\tOFF\n"] {
            assert_eq!(parse(f), Some(false), "{f:?}");
        }
        for u in [
            "",
            "  ",
            "enabled",
            "disabled",
            "y",
            "n",
            "2",
            "ｔｒｕｅ",
            "yeſ",
        ] {
            assert_eq!(parse(u), None, "{u:?}");
        }
    }
}

#[cfg(test)]
mod equivalence {
    //! Equivalence evidence for the migrated sites (design §4). The shapes the
    //! sites used before this module existed are copied **verbatim** below as
    //! frozen oracles; [`OffFlag::eval`] must agree with A, B and B′, and the new
    //! `parse_flag` with C (including its error text), on every input generated
    //! here. Finite and seeded: strong regression evidence, not a proof.
    //!
    //! These live inside `env_flag.rs` because `OffFlag::eval` is private.

    use super::OffFlag;
    use crate::services::event_archive::parse_flag;
    use std::env::VarError;

    // ---- Frozen oracles (verbatim from main 58e94747) -------------------------

    /// Shape A: `chain_advance.rs`, `db/queries/event.rs`, `result_tier_gc.rs` ×3,
    /// `event_archive.rs::floor_exact_enabled`.
    fn oracle_a(var: Result<String, VarError>) -> bool {
        matches!(
            var.unwrap_or_default().trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    }

    /// Shape B: `ehdb_projection_parity.rs::parity_enabled` and both `env_bool`s.
    fn oracle_b(var: Result<String, VarError>) -> bool {
        matches!(
            var.ok().map(|s| s.trim().to_ascii_lowercase()).as_deref(),
            Some("1") | Some("true") | Some("yes") | Some("on")
        )
    }

    /// Shape B′: `ehdb_parity.rs::content_parity_enabled`.
    fn oracle_b_prime(var: Result<String, VarError>) -> bool {
        var.map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
    }

    /// Shape C: `event_archive.rs::parse_flag`.
    fn oracle_c(var: &str, raw: &str) -> Result<bool, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Ok(true),
            "0" | "false" | "no" | "off" => Ok(false),
            _ => Err(format!(
                "{var}={raw:?} is not a boolean (use true/false, 1/0, yes/no, on/off). Refused \
                 rather than read as false, because a typo in a data-deleting flag must not \
                 look like 'off'."
            )),
        }
    }

    const VAR: &str = "NOETL_EHDB_PRUNE_ENABLED";

    /// `None` when every oracle agrees with the implementation on `raw`.
    fn disagreement(raw: &str) -> Option<&'static str> {
        let got = OffFlag::eval(Some(raw));
        if got != oracle_a(Ok(raw.to_string())) {
            return Some("A");
        }
        if got != oracle_b(Ok(raw.to_string())) {
            return Some("B");
        }
        if got != oracle_b_prime(Ok(raw.to_string())) {
            return Some("B'");
        }
        if parse_flag(VAR, raw) != oracle_c(VAR, raw) {
            return Some("C");
        }
        None
    }

    // ---- Corpus -----------------------------------------------------------------

    /// All 25 Unicode `White_Space` code points.
    const WHITE_SPACE: [char; 25] = [
        '\u{0009}', '\u{000A}', '\u{000B}', '\u{000C}', '\u{000D}', '\u{0020}', '\u{0085}',
        '\u{00A0}', '\u{1680}', '\u{2000}', '\u{2001}', '\u{2002}', '\u{2003}', '\u{2004}',
        '\u{2005}', '\u{2006}', '\u{2007}', '\u{2008}', '\u{2009}', '\u{200A}', '\u{2028}',
        '\u{2029}', '\u{202F}', '\u{205F}', '\u{3000}',
    ];
    /// Invisible, but not `White_Space`: `trim` must keep them.
    const INVISIBLE: [char; 3] = ['\u{200B}', '\u{FEFF}', '\u{180E}'];
    /// Characters whose case mapping crosses into or out of ASCII.
    const CASE_TRAPS: [char; 4] = ['\u{0130}', '\u{0131}', '\u{212A}', '\u{017F}'];
    const WORDS: [&str; 9] = [
        "1", "true", "yes", "on", "0", "false", "no", "off", "enabled",
    ];
    const FULLWIDTH: [&str; 3] = ["ｔｒｕｅ", "ＴＲＵＥ", "ｏｎ"];

    fn pads() -> Vec<String> {
        let mut p = vec![String::new()];
        p.extend(
            WHITE_SPACE
                .iter()
                .chain(INVISIBLE.iter())
                .map(|c| c.to_string()),
        );
        p
    }

    /// Every ASCII case permutation of `word`.
    fn case_permutations(word: &str) -> Vec<String> {
        let chars: Vec<char> = word.chars().collect();
        let letters: Vec<usize> = (0..chars.len())
            .filter(|&i| chars[i].is_ascii_alphabetic())
            .collect();
        (0u32..1 << letters.len())
            .map(|mask| {
                let mut c = chars.clone();
                for (bit, &i) in letters.iter().enumerate() {
                    if mask & (1 << bit) != 0 {
                        c[i] = c[i].to_ascii_uppercase();
                    }
                }
                c.into_iter().collect()
            })
            .collect()
    }

    /// Design §4.1: every word × case permutation × (leading, trailing) pad.
    fn exhaustive() -> Vec<String> {
        let pads = pads();
        let mut out = Vec::new();
        for w in WORDS {
            for cased in case_permutations(w) {
                for lead in &pads {
                    for trail in &pads {
                        out.push(format!("{lead}{cased}{trail}"));
                    }
                }
            }
        }
        out
    }

    /// SplitMix64: tiny, seedable, no dependency.
    struct SplitMix64(u64);
    impl SplitMix64 {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
        fn scalar(&mut self) -> char {
            loop {
                if let Some(c) = char::from_u32((self.next() % 0x11_0000) as u32) {
                    return c;
                }
            }
        }
    }

    const SEED: u64 = 0x0473_E5F1_A900_5EED;
    const PROPERTY_CASES: usize = 500_000;

    fn pick_char(rng: &mut SplitMix64) -> char {
        const LETTERS: &str = "01truesyonfalTRUESYONFAL";
        match rng.below(6) {
            0 | 1 => LETTERS.chars().nth(rng.below(LETTERS.len())).unwrap(),
            2 => WHITE_SPACE[rng.below(WHITE_SPACE.len())],
            3 => INVISIBLE[rng.below(INVISIBLE.len())],
            4 => CASE_TRAPS[rng.below(CASE_TRAPS.len())],
            _ => rng.scalar(),
        }
    }

    fn pad(rng: &mut SplitMix64) -> String {
        (0..rng.below(3))
            .map(|_| {
                if rng.below(4) == 0 {
                    INVISIBLE[rng.below(INVISIBLE.len())]
                } else {
                    WHITE_SPACE[rng.below(WHITE_SPACE.len())]
                }
            })
            .collect()
    }

    /// Design §4.2: half `pad + word + pad` (word randomly cased, sometimes with a
    /// case trap or a random character spliced in), half free strings.
    fn property_case(rng: &mut SplitMix64) -> String {
        if rng.next() & 1 == 0 {
            let mut word: Vec<char> = if rng.below(8) == 0 {
                FULLWIDTH[rng.below(FULLWIDTH.len())].chars().collect()
            } else {
                WORDS[rng.below(WORDS.len())]
                    .chars()
                    .map(|c| {
                        if rng.next() & 1 == 0 {
                            c.to_ascii_uppercase()
                        } else {
                            c
                        }
                    })
                    .collect()
            };
            if rng.below(3) == 0 {
                let at = rng.below(word.len());
                word[at] = pick_char(rng);
            }
            format!(
                "{}{}{}",
                pad(rng),
                word.into_iter().collect::<String>(),
                pad(rng)
            )
        } else {
            (0..rng.below(13)).map(|_| pick_char(rng)).collect()
        }
    }

    fn property() -> Vec<String> {
        let mut rng = SplitMix64(SEED);
        (0..PROPERTY_CASES)
            .map(|_| property_case(&mut rng))
            .collect()
    }

    // ---- Agreement --------------------------------------------------------------

    #[test]
    fn unset_agrees_with_every_shape() {
        assert!(!OffFlag::eval(None));
        assert_eq!(OffFlag::eval(None), oracle_a(Err(VarError::NotPresent)));
        assert_eq!(OffFlag::eval(None), oracle_b(Err(VarError::NotPresent)));
        assert_eq!(
            OffFlag::eval(None),
            oracle_b_prime(Err(VarError::NotPresent))
        );
        // Non-UTF-8 reaches every old shape as `Err(NotUnicode)` and `enabled()`
        // as `None` (it reads through `std::env::var(..).ok()`).
        let not_unicode = || Err(VarError::NotUnicode(std::ffi::OsString::from("x")));
        assert_eq!(OffFlag::eval(None), oracle_a(not_unicode()));
        assert_eq!(OffFlag::eval(None), oracle_b(not_unicode()));
        assert_eq!(OffFlag::eval(None), oracle_b_prime(not_unicode()));
    }

    #[test]
    fn exhaustive_vocabulary_case_and_padding() {
        let corpus = exhaustive();
        assert!(corpus.len() > 150_000, "corpus shrank: {}", corpus.len());
        for raw in &corpus {
            if let Some(shape) = disagreement(raw) {
                panic!("shape {shape} disagrees on {raw:?}");
            }
        }
    }

    #[test]
    fn seeded_property_agreement() {
        for (i, raw) in property().iter().enumerate() {
            if let Some(shape) = disagreement(raw) {
                panic!("shape {shape} disagrees on case {i} {raw:?} (seed {SEED:#x})");
            }
        }
    }

    // ---- Negative controls ------------------------------------------------------

    fn caught_by_corpus(mutant: fn(&str) -> bool) -> Option<String> {
        exhaustive()
            .into_iter()
            .chain(property())
            .find(|raw| mutant(raw) != oracle_a(Ok(raw.clone())))
    }

    fn accept(s: &str, words: &[&str]) -> bool {
        words.contains(&s)
    }

    /// Design §4.4: each plausible wrong implementation must be caught by the
    /// exhaustive or the property corpus. A corpus that cannot fail a mutant is
    /// not evidence.
    #[test]
    fn mutants_are_caught() {
        type Mutant = (&'static str, fn(&str) -> bool);
        let mutants: [Mutant; 4] = [
            ("trim_ascii", |s| {
                accept(
                    &s.trim_matches(|c: char| c.is_ascii_whitespace())
                        .to_ascii_lowercase(),
                    &["1", "true", "yes", "on"],
                )
            }),
            ("accepts enabled", |s| {
                accept(
                    &s.trim().to_ascii_lowercase(),
                    &["1", "true", "yes", "on", "enabled"],
                )
            }),
            ("drops on", |s| {
                accept(&s.trim().to_ascii_lowercase(), &["1", "true", "yes"])
            }),
            ("unicode to_uppercase", |s| {
                accept(&s.trim().to_uppercase(), &["1", "TRUE", "YES", "ON"])
            }),
        ];
        for (name, m) in mutants {
            assert!(
                caught_by_corpus(m).is_some(),
                "mutant {name:?} survived the corpus (seed {SEED:#x})"
            );
        }
    }

    /// The `to_lowercase` mutant is an *equivalent* mutant: no non-ASCII scalar
    /// lowercases to an ASCII vocabulary letter (`K` U+212A → `k` is the only
    /// single-scalar case and `k` is not in the vocabulary; `İ` U+0130 lowercases
    /// to two scalars). Asserted, so that if Unicode or the vocabulary ever change
    /// that, this test says so. The ASCII fold is kept for clarity, not result.
    #[test]
    fn to_lowercase_mutant_is_equivalent_on_the_corpus() {
        let m: fn(&str) -> bool = |s| {
            matches!(
                s.trim().to_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        };
        assert_eq!(caught_by_corpus(m), None);
    }
}
