//! NoETL DSL v2 Types - Canonical Format
//!
//! Complete type definitions for NoETL playbooks:
//! - tool as ordered pipeline (list of labeled tasks) or single tool shorthand
//! - step.when for transition enable guard
//! - next[].when for conditional routing
//! - loop.spec.mode for iteration mode
//! - tool.eval (deprecated: validated but never evaluated; use spec.policy.rules)
//! - No case/when/then blocks (removed in canonical format)

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Residency policy for a [`KeychainDef`] — part of the playbook model, so it
/// lives in the core with the rest of the types (noetl/ai-meta#108).  The
/// server's `secrets::residency` module re-exports this enum and holds the
/// region-check *logic* (which needs server-only deps); the enum itself is pure
/// data.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Residency {
    /// No check; resolution proceeds regardless of server region.
    /// Back-compat default for entries without an explicit policy.
    #[default]
    None,
    /// Check but proceed on mismatch — observability without enforcement.
    /// Used during the migration window before flipping to `strict`.
    Advisory,
    /// Fail-closed on mismatch; resolution short-circuits before any provider
    /// call (the server maps this to an `AppError::ResidencyViolation`).
    Strict,
}

impl Residency {
    /// Stable metric label for this policy.
    pub fn as_label(self) -> &'static str {
        match self {
            Residency::None => "none",
            Residency::Advisory => "advisory",
            Residency::Strict => "strict",
        }
    }
}

/// Supported tool kinds.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    Http,
    Postgres,
    Duckdb,
    Ducklake,
    Python,
    Workbook,
    Playbook,
    Playbooks,
    Secrets,
    Iterator,
    Container,
    Script,
    Snowflake,
    Transfer,
    SnowflakeTransfer,
    Gcs,
    Gateway,
    Nats,
    Shell,
    Artifact,
    Noop,
    TaskSequence,
    Rhai,
    /// Bounded-drain message subscription poll (NATS / Pub/Sub / Kafka).
    /// noetl/ai-meta#90 Phase 1 — dispatched generically by the worker
    /// through the noetl-tools registry; the server only needs to accept
    /// the kind so playbook validation passes.
    Subscription,
    /// Compiled WASM plug-in (noetl/ai-meta#105). The step's tool carries
    /// `plugin: { path, version, entry? }` and an optional `input` (the server
    /// canonicalises it to `args`, which becomes the plug-in's input bytes as
    /// JSON). `path` is a string, `version` an integer, `entry` the guest export
    /// to call (default `run`). The server only accepts the kind; the worker's
    /// `wasm-plugin` dispatcher loads the module from the catalog, runs it and
    /// flushes its capability intents.
    Wasm,
    /// MCP (Model Context Protocol) JSON-RPC call — `tools/call`, `tools/list` or a
    /// passthrough method against an MCP server. The worker already executes it through
    /// noetl-tools' `McpTool` (registered in `create_default_registry` since tools 2.16);
    /// endpoint/method/tool/arguments ride the flattened `extra` map unchanged.
    ///
    /// ⚠ **Flag-gated, OFF by default** — see [`ToolKindGates`] and
    /// [`ToolKind::gate_env`]. With `NOETL_TOOL_KIND_MCP` unset, `mcp` is rejected at
    /// registration and at execute exactly as before (noetl/ai-meta#256).
    Mcp,
    /// AI agent loop (noetl-tools `kind: agent`, `framework: claude | claude-code`).
    ///
    /// ⚠ **Flag-gated, OFF by default** (`NOETL_TOOL_KIND_AGENT`). Accepting the kind is
    /// not enough to run it: the worker registers noetl-tools' `AgentTool` only when it
    /// starts with `NOETL_WORKER_AGENT_TOOL=true` (noetl/worker#398, noetl-tools 4.5.0,
    /// noetl/ai-meta#330). Without it the worker fails the command as an unknown tool,
    /// the #256 defect. The worker registers the shared-pool variant, which refuses
    /// `framework: claude-code`. See [`ToolKind::worker_gate_env`].
    Agent,
}

/// Environment flag that enables `tool.kind: mcp` on this server. House vocabulary,
/// fail closed ([`crate::env_flag::enabled`]); see [`ToolKindGates::from_lookup`].
pub const TOOL_KIND_MCP_ENV: &str = "NOETL_TOOL_KIND_MCP";
/// Environment flag that enables `tool.kind: agent` on this server. House vocabulary,
/// fail closed ([`crate::env_flag::enabled`]); see [`ToolKindGates::from_lookup`].
pub const TOOL_KIND_AGENT_ENV: &str = "NOETL_TOOL_KIND_AGENT";
/// Worker-side flag that registers the agent tool (noetl/worker `AGENT_TOOL_ENV`).
pub const WORKER_AGENT_TOOL_ENV: &str = "NOETL_WORKER_AGENT_TOOL";

/// Which flag-gated tool kinds this server accepts in an authored playbook.
///
/// Gated kinds are part of the full vocabulary (`ToolKind` derives `Deserialize` for
/// every variant, so a command or event that names one still decodes), but the
/// **authoring** surfaces — [`ToolKind::parse`] (the registration validator's oracle) and
/// [`ToolSpec::kind`] (what `parse_playbook` deserialises at execute) — refuse a gated
/// kind whose flag is off. Off is therefore byte-for-byte today's behaviour: registration
/// names the kind as unknown, and execute fails the `ToolDefinition` parse.
///
/// Read once per process ([`ToolKindGates::current`]); flipping a flag needs a restart,
/// which is how every other arming flag on this server behaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ToolKindGates {
    pub mcp: bool,
    pub agent: bool,
}

impl ToolKindGates {
    /// Every gate closed — the default.
    pub const OFF: ToolKindGates = ToolKindGates {
        mcp: false,
        agent: false,
    };
    /// Every gate open — for tests and for enumerating the full vocabulary.
    pub const ALL_ON: ToolKindGates = ToolKindGates {
        mcp: true,
        agent: true,
    };

    /// Build from a lookup function, so tests never touch the process environment.
    ///
    /// Each gate reads the house vocabulary, fail closed ([`crate::env_flag::enabled`],
    /// noetl/server#473 F3). Old (strict `== "true"`) → new:
    ///
    /// | value                                          | old | new |
    /// |------------------------------------------------|-----|-----|
    /// | unset / non-UTF-8                              | off | off |
    /// | `true`                                         | ON  | ON  |
    /// | `1`, `yes`, `on`, `TRUE`, ` true `, any case/`trim` pad | off | ON  |
    /// | `0`, `false`, `no`, `off` (any case/pad)       | off | off |
    /// | `enabled`, empty, anything else                | off | off |
    ///
    /// Nothing that used to open a gate closes it; only explicit truthy spellings
    /// are added (`env_flag` tests pin the exact set).
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let on = |key: &str| crate::env_flag::enabled(get(key).as_deref());
        ToolKindGates {
            mcp: on(TOOL_KIND_MCP_ENV),
            agent: on(TOOL_KIND_AGENT_ENV),
        }
    }

    /// Read the gates from the process environment.
    pub fn from_env() -> Self {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// The process-wide gates, read from the environment on first use.
    ///
    /// ⚠ **Inside the off-server orchestrate drive (`wasm32`) every gate is open.**
    /// The plug-in has no process environment: `std::env::var` always fails there, so
    /// reading the flags would close every gate and the drive would refuse to decode
    /// the very `kind: mcp` step the server just admitted (`data did not match any
    /// variant of untagged enum ToolDefinition`, found by the RFC Phase 2 kind e2e).
    /// The gate is enforced where a playbook is *admitted*: registration
    /// (`ToolKind::parse`) and the server's own execute-time `parse_playbook`, both
    /// native. The drive only ever receives a playbook that passed the latter, so
    /// opening the gates there admits nothing new.
    pub fn current() -> ToolKindGates {
        static GATES: std::sync::OnceLock<ToolKindGates> = std::sync::OnceLock::new();
        *GATES.get_or_init(|| {
            ToolKindGates::for_target(cfg!(target_arch = "wasm32"), ToolKindGates::from_env)
        })
    }

    /// The gates for a build target: all open in the drive sandbox, else `read()`.
    /// Split out of [`ToolKindGates::current`] so the sandbox arm is testable natively.
    pub fn for_target(drive_sandbox: bool, read: impl FnOnce() -> ToolKindGates) -> ToolKindGates {
        if drive_sandbox {
            ToolKindGates::ALL_ON
        } else {
            read()
        }
    }

    /// Is `kind` accepted under these gates? Ungated kinds always are.
    pub fn allows(&self, kind: &ToolKind) -> bool {
        match kind {
            ToolKind::Mcp => self.mcp,
            ToolKind::Agent => self.agent,
            _ => true,
        }
    }
}

/// `deserialize_with` for an authored `tool.kind`: the full vocabulary, minus gated kinds
/// whose flag is off (see [`ToolKindGates`]).
fn deserialize_gated_kind<'de, D>(deserializer: D) -> Result<ToolKind, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let kind = ToolKind::deserialize(deserializer)?;
    check_gate(kind, effective_gates()).map_err(serde::de::Error::custom)
}

thread_local! {
    /// Per-thread override of the process gates, set only for the duration of a
    /// [`GateScope`]. This is how [`crate::parse::parse_playbook_with`] applies
    /// caller-chosen gates (the CLI opens `mcp`/`agent` for local runs) without
    /// touching the process environment or the server's process-wide gates.
    static GATE_OVERRIDE: std::cell::Cell<Option<ToolKindGates>> = const { std::cell::Cell::new(None) };
}

/// RAII guard: while alive, `tool.kind` deserialisation on this thread uses the
/// given gates instead of [`ToolKindGates::current`]. Restores the previous
/// override on drop (so scopes nest, and a panic inside the scope cannot leak an
/// open gate into the next parse on the same thread).
pub(crate) struct GateScope {
    previous: Option<ToolKindGates>,
}

impl GateScope {
    pub(crate) fn enter(gates: ToolKindGates) -> Self {
        let previous = GATE_OVERRIDE.with(|c| c.replace(Some(gates)));
        GateScope { previous }
    }
}

impl Drop for GateScope {
    fn drop(&mut self) {
        GATE_OVERRIDE.with(|c| c.set(self.previous));
    }
}

pub(crate) fn effective_gates() -> ToolKindGates {
    if let Some(g) = GATE_OVERRIDE.with(|c| c.get()) {
        return g;
    }
    ToolKindGates::current()
}

/// The gate decision, separated from the environment so it is testable.
fn check_gate(kind: ToolKind, gates: ToolKindGates) -> Result<ToolKind, String> {
    if gates.allows(&kind) {
        return Ok(kind);
    }
    Err(format!(
        "tool kind '{kind}' is disabled on this server (set {}=true to enable it)",
        kind.gate_env().unwrap_or("?")
    ))
}

impl ToolKind {
    /// Every variant, for validating a submitted kind and for naming the valid
    /// set in the rejection (noetl/ai-meta#256).
    ///
    /// Kept honest by `every_variant_is_in_all`, which round-trips each entry
    /// through serde and asserts the count — a variant added without extending
    /// this array fails that test rather than silently becoming a kind the
    /// registration validator rejects.
    pub const ALL: [ToolKind; 27] = [
        ToolKind::Http,
        ToolKind::Postgres,
        ToolKind::Duckdb,
        ToolKind::Ducklake,
        ToolKind::Python,
        ToolKind::Workbook,
        ToolKind::Playbook,
        ToolKind::Playbooks,
        ToolKind::Secrets,
        ToolKind::Iterator,
        ToolKind::Container,
        ToolKind::Script,
        ToolKind::Snowflake,
        ToolKind::Transfer,
        ToolKind::SnowflakeTransfer,
        ToolKind::Gcs,
        ToolKind::Gateway,
        ToolKind::Nats,
        ToolKind::Shell,
        ToolKind::Artifact,
        ToolKind::Noop,
        ToolKind::TaskSequence,
        ToolKind::Rhai,
        ToolKind::Subscription,
        ToolKind::Wasm,
        ToolKind::Mcp,
        ToolKind::Agent,
    ];

    /// Parse a wire value, using serde as the oracle rather than a second copy
    /// of the name list — two lists are two chances to disagree.
    ///
    /// Respects the process-wide [`ToolKindGates`]: a gated kind whose flag is off does
    /// not parse, exactly as before it existed.
    pub fn parse(value: &str) -> Option<Self> {
        Self::parse_with(value, ToolKindGates::current())
    }

    /// [`ToolKind::parse`] under explicit gates.
    pub fn parse_with(value: &str, gates: ToolKindGates) -> Option<Self> {
        Self::parse_ungated(value).filter(|k| gates.allows(k))
    }

    /// The full vocabulary, ignoring gates — "is this a kind at all?", used to tell an
    /// author that a kind exists but is switched off rather than that it is unknown.
    pub fn parse_ungated(value: &str) -> Option<Self> {
        serde_json::from_value::<ToolKind>(serde_json::Value::String(value.to_string())).ok()
    }

    /// The env flag that gates this kind, if it is gated.
    pub fn gate_env(&self) -> Option<&'static str> {
        match self {
            ToolKind::Mcp => Some(TOOL_KIND_MCP_ENV),
            ToolKind::Agent => Some(TOOL_KIND_AGENT_ENV),
            _ => None,
        }
    }

    /// The env flag a **worker** must also set before it can execute this kind, if
    /// any. The server gate ([`Self::gate_env`]) decides what the parser accepts; this
    /// one decides whether anything can run it. Keep in step with noetl/worker
    /// `AGENT_TOOL_ENV`.
    pub fn worker_gate_env(&self) -> Option<&'static str> {
        match self {
            ToolKind::Agent => Some(WORKER_AGENT_TOOL_ENV),
            _ => None,
        }
    }

    /// What it takes for a worker to execute this kind, beyond the flags, for the
    /// kinds where that is not simply "any noetl/worker". `None` means a stock
    /// worker runs it through the noetl-tools registry.
    pub fn availability_note(&self) -> Option<&'static str> {
        match self {
            ToolKind::Mcp => Some(
                "Runs on any noetl/worker: noetl-tools McpTool, wrapped by the worker's \
                 WorkerMcpTool for auth headers. Only the server gate is needed.",
            ),
            ToolKind::Agent => Some(
                "Needs the server gate AND a worker started with \
                 NOETL_WORKER_AGENT_TOOL=true (noetl/worker#398, noetl-tools 4.5.0); \
                 otherwise the worker fails the command as an unknown tool. The shared \
                 pool refuses `framework: claude-code`. A playbook-bound `tools:` entry \
                 (`playbook: <path>`) is refused before the first model call unless the \
                 worker also sets NOETL_WORKER_AGENT_PLAYBOOK_TOOLS=true (noetl/worker \
                 v6.14.0); see the manifest's worker_runtime.agent.",
            ),
            ToolKind::Playbook => Some(
                "Runs on any noetl/worker (noetl-tools PlaybookTool). Fields: `path` or \
                 `catalog_id`, `version` (integer), `payload`/`args`, `return_step`, \
                 `return_result`. With NOETL_CATALOG_PINNING on, `path` may be a \
                 catalog reference (`a/b@3`, `a/b@latest`, `a/b@sha256:...`, \
                 `sha256:...`, a source URI) and the child resolves inside the root's \
                 pin; see the manifest's catalog_features.",
            ),
            ToolKind::Wasm => Some(
                "Runs on a noetl/worker built with its `wasm-plugin` cargo feature (on \
                 by default and in the shipped image), which routes it to the plug-in \
                 host instead of the tool registry. Step: `plugin: { path: <string>, \
                 version: <integer>, entry: <export, default run> }` plus optional \
                 `input` (sent to the plug-in as `args`). The module is loaded from the \
                 catalog. Since noetl/worker v6.13.0 every call runs under fuel, \
                 wall-clock and memory limits that are ON by default; see the \
                 manifest's worker_runtime.wasm_limits.",
            ),
            _ => None,
        }
    }

    /// Why this kind is retired, as a replacement hint, or `None` if it is live.
    ///
    /// A retired kind still decodes (it stays in the enum, so catalog entries and
    /// commands that name it keep parsing), but no worker registers a tool for it:
    /// noetl-tools has no `gcs`, `gateway`, `iterator`, `secrets`, `snowflake_transfer`
    /// or `playbooks` tool, so a step using one fails at execute with "Tool not
    /// found". The server therefore refuses them where a playbook is admitted
    /// (registration, `/api/dsl/validate`, `/api/dsl/tools`) with no override, and
    /// leaves them out of the advertised vocabulary (valid set, schema, enabled
    /// kinds). product-fix plan #7.
    pub fn retirement(&self) -> Option<&'static str> {
        match self {
            ToolKind::Iterator => Some("use `loop:` on the step"),
            ToolKind::Playbooks => Some("use `kind: playbook`"),
            ToolKind::Secrets => Some("use a `keychain:` entry"),
            ToolKind::SnowflakeTransfer => Some("use `kind: transfer`"),
            // `kind: http` is admitted and executed by workers.
            ToolKind::Gateway => Some("use `kind: http`"),
            // No honest one-line replacement exists for gcs. `kind: provider` is a
            // noetl-tools tool but not a kind this server admits, and `output.store`
            // is dropped by the server, so neither is recommended until the owner
            // decides which to admit.
            ToolKind::Gcs => Some("no worker implements it; no direct replacement"),
            _ => None,
        }
    }

    /// Is this kind retired? See [`ToolKind::retirement`].
    pub fn is_retired(&self) -> bool {
        self.retirement().is_some()
    }

    /// Is this kind advertised as usable under `gates`: gate open and not retired?
    /// The single answer behind the valid set, the schema enum and the manifest's
    /// `enabled` flag.
    pub fn advertised(&self, gates: ToolKindGates) -> bool {
        gates.allows(self) && !self.is_retired()
    }

    /// The admission refusal for this kind on `step`, or `None` if it is admitted.
    ///
    /// The one message both registration and `/api/dsl/validate` print for a kind
    /// that exists but is not accepted here: a gated kind whose flag is off, or a
    /// retired kind (always refused; no worker registers a tool for it).
    pub fn admission_error(&self, step: &str, gates: ToolKindGates) -> Option<String> {
        if !gates.allows(self) {
            return Some(format!(
                "step '{step}' uses tool kind '{self}', which is recognised but disabled on \
                 this server; {}=true enables it",
                self.gate_env().unwrap_or("?")
            ));
        }
        self.retirement().map(|hint| {
            format!(
                "step '{step}' uses tool kind '{self}', which no worker executes (retired); \
                 {hint}."
            )
        })
    }

    /// The valid set, sorted, for an error message. Gated-off and retired kinds are
    /// not advertised.
    pub fn valid_set() -> String {
        Self::valid_set_with(ToolKindGates::current())
    }

    /// [`ToolKind::valid_set`] under explicit gates.
    pub fn valid_set_with(gates: ToolKindGates) -> String {
        let mut v: Vec<String> = Self::ALL
            .iter()
            .filter(|k| k.advertised(gates))
            .map(|k| k.to_string())
            .collect();
        v.sort();
        v.join(", ")
    }
}

impl std::fmt::Display for ToolKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            ToolKind::Http => "http",
            ToolKind::Postgres => "postgres",
            ToolKind::Duckdb => "duckdb",
            ToolKind::Ducklake => "ducklake",
            ToolKind::Python => "python",
            ToolKind::Workbook => "workbook",
            ToolKind::Playbook => "playbook",
            ToolKind::Playbooks => "playbooks",
            ToolKind::Secrets => "secrets",
            ToolKind::Iterator => "iterator",
            ToolKind::Container => "container",
            ToolKind::Script => "script",
            ToolKind::Snowflake => "snowflake",
            ToolKind::Transfer => "transfer",
            ToolKind::SnowflakeTransfer => "snowflake_transfer",
            ToolKind::Gcs => "gcs",
            ToolKind::Gateway => "gateway",
            ToolKind::Nats => "nats",
            ToolKind::Shell => "shell",
            ToolKind::Artifact => "artifact",
            ToolKind::Noop => "noop",
            ToolKind::TaskSequence => "task_sequence",
            ToolKind::Rhai => "rhai",
            ToolKind::Subscription => "subscription",
            ToolKind::Wasm => "wasm",
            ToolKind::Mcp => "mcp",
            ToolKind::Agent => "agent",
        };
        write!(f, "{}", s)
    }
}

// ============================================================================
// Eval Condition - Tool-level flow control
// ============================================================================

/// Eval condition (deprecated and inert: part of `tool.eval`, which no runtime
/// evaluates; use a task's `spec.policy.rules` instead).
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalCondition {
    /// Jinja2 expression to evaluate.
    /// Access outcome object: outcome.status, outcome.error, outcome.result
    #[serde(default)]
    pub expr: Option<String>,

    /// Action to take: continue, retry, break, jump, fail
    #[serde(rename = "do")]
    pub action: String,

    /// Retry attempts (for do: retry).
    #[serde(default)]
    pub attempts: Option<i32>,

    /// Retry backoff strategy: linear or exponential.
    #[serde(default)]
    pub backoff: Option<String>,

    /// Retry delay in seconds.
    #[serde(default)]
    pub delay: Option<f64>,

    /// Variables to set (step-scoped).
    #[serde(default)]
    pub set_vars: Option<HashMap<String, serde_json::Value>>,

    /// Target step (for do: jump).
    #[serde(default)]
    pub target: Option<String>,
}

/// Else clause for eval conditions.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalElse {
    /// Action to take.
    #[serde(rename = "do")]
    pub action: String,

    /// Variables to set.
    #[serde(default)]
    pub set_vars: Option<HashMap<String, serde_json::Value>>,
}

// ============================================================================
// Tool Specification
// ============================================================================

/// Tool specification with tool.kind pattern.
/// All execution-specific fields live under tool.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSpec {
    /// Tool type. Authored, so flag-gated kinds are refused while their flag is off
    /// ([`ToolKindGates`]).
    #[serde(deserialize_with = "deserialize_gated_kind")]
    #[cfg_attr(feature = "json-schema", schemars(with = "ToolKind"))]
    pub kind: ToolKind,

    /// Deprecated and inert: validated, but no runtime evaluates it, so its
    /// conditions, retries, jumps and `set_vars` have no effect. Use a task's
    /// `spec.policy.rules` inside a tool pipeline instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eval: Option<Vec<EvalEntry>>,

    /// Authentication configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<serde_json::Value>,

    /// Libraries/dependencies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub libs: Option<serde_json::Value>,

    /// Default arguments / inputs passed to the tool runtime.
    ///
    /// The canonical NoETL v10 playbook YAML writes this as
    /// `input:` at the step's `tool:` block.  The Rust internal
    /// name stays `args` because that's what the noetl-tools
    /// registry's `ToolConfig` consumes (PythonTool, ShellTool,
    /// etc. expose this to user code as `args` / `globals()` /
    /// shell env).  The serde alias means both forms decode into
    /// the same field; `input:` is the form playbooks should
    /// write, `args:` stays accepted for back-compat with
    /// existing fixtures.
    ///
    /// Without the alias, `input:` is silently dropped by serde,
    /// the worker's Python wrapper's `globals().update(args)`
    /// gets an empty dict, and any user code referencing the
    /// workload by name (e.g. `print(f"hello {message}")`) raises
    /// `NameError`.  See noetl/ai-meta#56 for the e2e finding.
    #[serde(default, alias = "input", skip_serializing_if = "Option::is_none")]
    pub args: Option<serde_json::Value>,

    /// Python code (for python tool).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,

    /// URL (for http tool).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,

    /// HTTP method (for http tool).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,

    /// Query/SQL (for database tools).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,

    /// Command for the tool runtime.
    ///
    /// Two shapes share this key and the type must accept both, so
    /// it is `serde_json::Value` (same treatment as `args` above):
    ///
    /// - **Scalar string** — shell / db tools (`command: "echo hi"`,
    ///   `command: "SELECT 1"`).  The db tools accept it via a
    ///   `#[serde(alias = "command")]` on their `query` field.
    /// - **Array of strings** — the `container` tool kind, K8s-Job
    ///   style (`command: ["/bin/sh", "-c"]`), which the worker's
    ///   `ContainerConfig.command: Option<Vec<String>>` consumes.
    ///
    /// Before noetl/ai-meta#81 this was `Option<String>`, which made
    /// the `container` tool impossible to execute: an array failed
    /// the `ToolSpec` deserialise server-side ("data did not match
    /// any variant of untagged enum ToolDefinition"), and a scalar
    /// cleared the server only to be rejected by the worker
    /// ("expected a sequence").  Carrying the raw `Value` lets the
    /// array pass through to the worker unchanged while scalars stay
    /// JSON strings for the shell / db consumers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<serde_json::Value>,

    /// Connection string or credential reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection: Option<String>,

    /// Tool params. A raw `Value`, for the same reason `command` above is one.
    ///
    /// ⚠ This was `Option<HashMap<String, Value>>`, i.e. map-only, and a SEQUENCE of
    /// positional SQL parameters therefore failed the untagged `ToolDefinition` enum
    /// outright — `data did not match any variant of untagged enum ToolDefinition`,
    /// a 400 at `POST /api/execute` with no execution and no clue which field was at
    /// fault. Measured 2026-10-07: that rejected **all 53 registered `adiona/v1/*`
    /// playbooks**, which bind `$1` positionally.
    ///
    /// The dispatcher has always wanted an array here. `noetl-tools`'
    /// `tools/postgres.rs` declares `pub params: Vec<serde_json::Value>` and binds it
    /// positionally; its own tests use `"params": [42]`, and `duckdb.rs` uses
    /// `[1, "hello"]`. Only `http.rs` uses a map. So the map-only type contradicted
    /// the dispatcher for every SQL tool kind while matching it for exactly one.
    ///
    /// Carrying the raw `Value` lets both forms pass through unchanged. The server has
    /// no other reader of this field — it deserialises and re-serialises it for the
    /// worker — so widening it changes nothing else.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<serde_json::Value>,

    /// HTTP headers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<HashMap<String, String>>,

    /// Output selection strategy (for result externalization).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_select: Option<serde_json::Value>,

    /// Additional tool-specific configuration.
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

/// Eval entry - can be a condition or an else clause.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum EvalEntry {
    /// Conditional eval with expr.
    Condition(EvalCondition),
    /// Else clause (no condition).
    Else { r#else: EvalElse },
}

// ============================================================================
// Pipeline Task - Labeled tool in a pipeline
// ============================================================================

/// Pipeline task - a labeled tool in a task sequence.
/// Format: { label: { kind: ..., args: ..., eval: ... } }
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PipelineTask {
    /// Task label (used as context key in forward-only data flow).
    pub label: String,

    /// Tool specification.
    pub tool: ToolSpec,
}

/// Tool definition - can be single tool or pipeline.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ToolDefinition {
    /// Single tool (shorthand).
    Single(Box<ToolSpec>),

    /// Pipeline - list of labeled tasks.
    ///
    /// Two YAML shapes are accepted on input, both map to the same
    /// internal representation (label-as-key) before serialization
    /// for the worker's `task_sequence` consumer:
    ///
    /// **Flat / name-as-field** (the dominant v10 form in e2e
    /// fixtures: ~5 fixtures with this shape under
    /// `repos/e2e/fixtures/playbooks/`):
    /// ```yaml
    /// tool:
    /// - name: init_action
    ///   kind: python
    ///   input: { ... }
    ///   code: ...
    /// ```
    ///
    /// **Nested / label-as-key** (the existing Rust internal
    /// shape, also used in some hand-written fixtures):
    /// ```yaml
    /// tool:
    /// - init_action:
    ///     kind: python
    ///     input: { ... }
    ///     code: ...
    /// ```
    ///
    /// See `noetl/ai-meta#57` for the e2e finding that surfaced
    /// the flat form being rejected by the strict Rust decoder.
    Pipeline(Vec<PipelineItem>),
}

/// One item in a pipeline.  Untagged so serde tries each variant
/// in declaration order and picks the first that decodes.
///
/// `Flat` is tried first because the v10 dominant form has a
/// top-level `kind:` field (a required field on `ToolSpec`); the
/// nested label-as-key form has no `kind:` at the top level
/// (the key IS the label), so it cleanly falls through to
/// `Nested`.  The serializer round-trips through the nested form
/// so the wire shape downstream (worker's `task_sequence` consumer)
/// stays unchanged.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum PipelineItem {
    /// Flat shape: `{ name: "label", kind: "python", code: "...", ... }`.
    /// The pipeline-item label lives in the `name` field; the rest of
    /// the fields are an inline `ToolSpec`.  Stored via `ToolSpec.extra`
    /// (the `#[serde(flatten)] HashMap` catch-all), so no schema change
    /// is needed on ToolSpec itself.
    Flat(Box<ToolSpec>),

    /// Nested shape: `{ "label": { kind: "python", code: "...", ... } }`.
    /// Single-key map — the key is the label, the value is the spec.
    Nested(HashMap<String, ToolSpec>),
}

impl serde::Serialize for PipelineItem {
    /// Normalize on the wire to the nested shape so the worker's
    /// `task_sequence` consumer (which has historically seen only
    /// the nested shape) doesn't have to dual-decode.  The `Flat`
    /// form's pipeline-item label is read from `ToolSpec.extra["name"]`
    /// if present; missing/non-string `name` falls back to the empty
    /// string, which is the same fallback the downstream config has
    /// always used.
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            PipelineItem::Flat(spec) => {
                let label = spec
                    .extra
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let mut map = HashMap::new();
                map.insert(label, spec.clone());
                map.serialize(serializer)
            }
            PipelineItem::Nested(map) => map.serialize(serializer),
        }
    }
}

// ============================================================================
// Loop Configuration
// ============================================================================

/// Loop execution mode.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LoopMode {
    #[default]
    Sequential,
    Parallel,
    /// Claim-based work-distribution loop (noetl/ai-meta#100).  Instead of a
    /// fixed `in:` collection, the orchestrator repeatedly runs the
    /// `loop.cursor.claim` SQL to lease a frame of work rows, fans out the
    /// step body per claimed row, then re-claims — until the claim returns
    /// zero rows (drained).  Honors the Rust execution model: the claim runs
    /// as a normal postgres tool command on a worker; no long-lived worker.
    Cursor,
}

/// A numeric `loop.spec` / `loop.spec.frame` field: a literal number, or a
/// Jinja template string resolved at render time (noetl/server#617), e.g.
/// `max_rows: "{{ workload.batch }}"`.
///
/// Serialises back to what was written: a literal as the same number it
/// always serialised to, a template as its string. Deserialising a literal
/// goes through `T`'s own `Deserialize`, so literals accept and reject exactly
/// what the plain `T` field did (range, integer vs float). A string must
/// contain template syntax (`{{ ... }}` or `{% ... %}`); any other string, and
/// any other type, is a parse error. A template that renders to something
/// that is not a valid `T` is a runtime error ([`Self::resolve`]).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum NumberOrTemplate<T> {
    /// A literal number.
    Number(T),
    /// A Jinja template string, rendered when the field is read.
    Template(String),
}

impl<T> From<T> for NumberOrTemplate<T> {
    fn from(n: T) -> Self {
        NumberOrTemplate::Number(n)
    }
}

/// The numeric types a [`NumberOrTemplate`] can hold, with how a rendered
/// template string is read back as one.
pub trait TemplatedNumber: Copy + Sized {
    /// The type as named in runtime error messages.
    const KIND: &'static str;
    /// Parse a rendered template (already trimmed). `None` = not a valid value.
    fn from_rendered(s: &str) -> Option<Self>;

    // Literal parity (review r1). A literal is read with `deserialize_any`,
    // which is the only way to see a template string, but serde_yaml then
    // classifies the scalar itself rather than parsing it as `T`, as a plain
    // `T` field did. These hooks give back what the plain field read where
    // the two differ; `None` = the plain field refused it too.

    /// An integer beyond 64 bits (serde_yaml reports one as 128-bit).
    fn from_wide_int(v: i128) -> Option<Self>;
    /// An integer beyond 64 bits that does not fit `i128`.
    fn from_wide_uint(v: u128) -> Option<Self>;
    /// A negative zero (`-0`), which serde_yaml reports as the integer 0.
    fn negative_zero() -> Self;
    /// A plain scalar with leading zeros (`01`, `-007`), which serde_yaml
    /// reports as a string.
    fn from_leading_zero_digits(s: &str) -> Option<Self>;
    /// The JSON Schema `pattern` of the non-template strings
    /// [`Self::from_leading_zero_digits`] accepts (review r3). `None` = no
    /// non-template string is accepted. The pattern cannot express "parses to
    /// a finite number", so it admits a known superset: a leading-zero string
    /// that overflows to infinity matches it but is refused by the parser
    /// (review r10).
    const LEADING_ZERO_PATTERN: Option<&'static str>;
}

/// `[+-]0` followed by digits: a string under YAML 1.2, but a number to a
/// plain `f64` field (serde_yaml's `digits_but_not_number`). The same set as
/// [`LEADING_ZERO_DIGITS_PATTERN`]; no length cap (review r10), so a finite
/// literal of any length is read as the plain field read it.
fn leading_zero_digits(s: &str) -> bool {
    let s = s.strip_prefix(['-', '+']).unwrap_or(s);
    s.len() > 1 && s.starts_with('0') && s[1..].bytes().all(|b| b.is_ascii_digit())
}

/// [`leading_zero_digits`] as a JSON Schema pattern. Deliberately permissive
/// for `f64` fields: a leading-zero string is accepted when it parses to a
/// finite number, which a pattern cannot express (review r10).
const LEADING_ZERO_DIGITS_PATTERN: &str = "^[+-]?0[0-9]+$";

/// The schema description of [`LEADING_ZERO_DIGITS_PATTERN`].
#[cfg_attr(not(feature = "json-schema"), allow(dead_code))]
const LEADING_ZERO_DESCRIPTION: &str = "A decimal with leading zeros (`01`), read as a number. \
     A leading-zero string is accepted when it parses to a finite number; the schema pattern \
     cannot express finiteness.";

/// A string that a [`NumberOrTemplate`] reads as a template: `{{` followed
/// later by `}}`, or `{%` followed later by `%}`. Exactly the schema's
/// [`TEMPLATE_PATTERN`] (an unanchored search), so the parser and the schema
/// accept the same strings (review r3); the looser
/// `crate::template::contains_template_syntax` also takes `"}} {{"`.
fn is_template_string(s: &str) -> bool {
    let opens_then_closes =
        |open: &str, close: &str| s.find(open).is_some_and(|at| s[at + 2..].contains(close));
    opens_then_closes("{{", "}}") || opens_then_closes("{%", "%}")
}

/// [`is_template_string`] as a JSON Schema pattern.
#[cfg_attr(not(feature = "json-schema"), allow(dead_code))]
const TEMPLATE_PATTERN: &str = "\\{\\{[\\s\\S]*\\}\\}|\\{%[\\s\\S]*%\\}";

macro_rules! integer_literal_parity {
    () => {
        fn from_wide_int(v: i128) -> Option<Self> {
            Self::try_from(v).ok()
        }
        fn from_wide_uint(v: u128) -> Option<Self> {
            Self::try_from(v).ok()
        }
        fn negative_zero() -> Self {
            0
        }
        /// A plain integer field refused leading zeros.
        fn from_leading_zero_digits(_: &str) -> Option<Self> {
            None
        }
        const LEADING_ZERO_PATTERN: Option<&'static str> = None;
    };
}

/// The exact integer a rendered decimal denotes, or `None` if it is not a
/// whole number in `i64` range. Accepts what `f64` parsing accepts in decimal
/// form (`"4"`, `"+4"`, `"4.0"`, which a Jinja division renders, `"4."`,
/// `"4e2"`, `"40e-1"`), but works on the digits, never through an `f64`, so a
/// value above 2^53 is not rounded: `"9007199254740993"` is itself and
/// `"9007199254740992.5"` is not a whole number.
fn exact_integer(s: &str) -> Option<i64> {
    let (negative, unsigned) = match s.as_bytes().first()? {
        b'-' => (true, &s[1..]),
        b'+' => (false, &s[1..]),
        _ => (false, s),
    };
    let (mantissa, exponent) = match unsigned.find(['e', 'E']) {
        Some(at) => (&unsigned[..at], unsigned[at + 1..].parse::<i64>().ok()?),
        None => (unsigned, 0),
    };
    let (int_part, frac_part) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let all_digits = |p: &str| p.bytes().all(|b| b.is_ascii_digit());
    if (int_part.is_empty() && frac_part.is_empty())
        || !all_digits(int_part)
        || !all_digits(frac_part)
    {
        return None;
    }
    // value = digits * 10^scale, digits without leading zeros. More than 20
    // whole digits is out of i64 range, so it is refused before any arithmetic.
    let digits = format!("{int_part}{frac_part}");
    let digits = digits.trim_start_matches('0');
    let scale = exponent.checked_sub(i64::try_from(frac_part.len()).ok()?)?;
    // Checked: an extreme exponent (`1e9223372036854775807`) must be refused,
    // not overflow.
    let whole_digits = i64::try_from(digits.len()).ok()?.checked_add(scale)?;
    let magnitude: i128 = if digits.is_empty() {
        0 // zero, whatever the scale
    } else if scale >= 0 {
        if whole_digits > 20 {
            return None;
        }
        let base: i128 = digits.parse().ok()?;
        base.checked_mul(10i128.checked_pow(u32::try_from(scale).ok()?)?)?
    } else {
        let keep = usize::try_from(whole_digits.max(0)).ok()?;
        let (kept, dropped) = digits.split_at(keep);
        if dropped.bytes().any(|b| b != b'0') {
            return None; // a fractional part
        }
        match kept.len() {
            0 => 0,
            1..=20 => kept.parse().ok()?,
            _ => return None,
        }
    };
    i64::try_from(if negative { -magnitude } else { magnitude }).ok()
}

impl TemplatedNumber for i32 {
    const KIND: &'static str = "32-bit integer";
    fn from_rendered(s: &str) -> Option<Self> {
        exact_integer(s).and_then(|v| i32::try_from(v).ok())
    }
    integer_literal_parity!();
}

impl TemplatedNumber for i64 {
    const KIND: &'static str = "64-bit integer";
    fn from_rendered(s: &str) -> Option<Self> {
        exact_integer(s)
    }
    integer_literal_parity!();
}

impl TemplatedNumber for f64 {
    const KIND: &'static str = "finite number";
    fn from_rendered(s: &str) -> Option<Self> {
        s.parse::<f64>().ok().filter(|f| f.is_finite())
    }
    // `as` rounds to nearest, as parsing the decimal text did.
    fn from_wide_int(v: i128) -> Option<Self> {
        Some(v as f64)
    }
    fn from_wide_uint(v: u128) -> Option<Self> {
        Some(v as f64)
    }
    fn negative_zero() -> Self {
        -0.0
    }
    /// Finite only, as serde_yaml's `parse_f64` (the plain field) required.
    fn from_leading_zero_digits(s: &str) -> Option<Self> {
        leading_zero_digits(s)
            .then(|| s.strip_prefix('+').unwrap_or(s).parse().ok())
            .flatten()
            .filter(|f: &f64| f.is_finite())
    }
    const LEADING_ZERO_PATTERN: Option<&'static str> = Some(LEADING_ZERO_DIGITS_PATTERN);
}

impl<T: TemplatedNumber> NumberOrTemplate<T> {
    /// The literal value, if this is not a template.
    pub fn literal(&self) -> Option<T> {
        match self {
            NumberOrTemplate::Number(n) => Some(*n),
            NumberOrTemplate::Template(_) => None,
        }
    }

    /// The value: a literal as is, a template rendered with `render` and
    /// parsed as `T`. `field` names the field in the error, e.g.
    /// `loop.spec.frame.max_rows`.
    ///
    /// The error names the field, the template as authored (truncated to
    /// [`TEMPLATE_IN_ERROR_MAX_CHARS`]) and the expected type, but never the
    /// rendered value: it comes from run-time context (workload, secrets) and
    /// the error is logged and persisted (review r7).
    pub fn resolve<F>(&self, field: &str, render: F) -> crate::error::CoreResult<T>
    where
        F: FnOnce(&str) -> crate::error::CoreResult<String>,
    {
        match self {
            NumberOrTemplate::Number(n) => Ok(*n),
            NumberOrTemplate::Template(t) => {
                let rendered = render(t)?;
                T::from_rendered(rendered.trim()).ok_or_else(|| {
                    crate::error::CoreError::Validation(format!(
                        "'{field}' template '{}' did not render to a valid {}",
                        truncate_template_for_error(t),
                        T::KIND
                    ))
                })
            }
        }
    }
}

/// The most characters of an authored template a resolve error quotes.
const TEMPLATE_IN_ERROR_MAX_CHARS: usize = 80;

/// `t` cut to [`TEMPLATE_IN_ERROR_MAX_CHARS`] characters, with `...` marking
/// a cut.
fn truncate_template_for_error(t: &str) -> std::borrow::Cow<'_, str> {
    match t.char_indices().nth(TEMPLATE_IN_ERROR_MAX_CHARS) {
        Some((at, _)) => format!("{}...", &t[..at]).into(),
        None => t.into(),
    }
}

/// Read with `deserialize_any`, since a template string can only be seen that
/// way; a number is then handed to `T`'s own `Deserialize`. Under serde_yaml,
/// `deserialize_any` classifies a plain scalar itself, which differs from what
/// a plain `T` field parsed in a few lexical forms; the [`TemplatedNumber`]
/// hooks map those back, so every scalar a plain `T` field read is read as the
/// same value (`01` -> 1.0, `-0` -> -0.0 and 2^64 -> 1.8e19 for `f64`).
///
/// What cannot be told apart through serde's data model, so is a widening
/// over the plain field: an `f64` field also takes a hex/octal/binary integer
/// (`0x10`), which arrives as the same integer as `16`, and a quoted
/// leading-zero decimal (`"01"`), which arrives as the same string as the
/// plain `01` (serde_yaml reports no scalar style through `deserialize_any`).
/// Refusing `"01"` would refuse the plain `01` the old field read.
///
/// Parser and published schema accept the same strings (review r3): a
/// template ([`is_template_string`] = the schema's template pattern) on every
/// field, plus, on an `f64` field only, a leading-zero decimal (the schema's
/// [`TemplatedNumber::LEADING_ZERO_PATTERN`]; plain `01` is that same string
/// in YAML's JSON data model). Every other string, `"5"` and `"abc"`
/// included, is refused by both. One known superset (review r10): the schema
/// pattern cannot express finiteness, so it also admits a leading-zero string
/// that overflows to infinity, which the parser refuses as the plain field did.
impl<'de, T: Deserialize<'de> + TemplatedNumber> Deserialize<'de> for NumberOrTemplate<T> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        d.deserialize_any(number_or_template::NotVisitor(std::marker::PhantomData))
    }
}

mod number_or_template {
    use super::{NumberOrTemplate, TemplatedNumber};
    use serde::de::{self, Deserialize, EnumAccess, IntoDeserializer, VariantAccess, Visitor};
    use std::fmt;
    use std::marker::PhantomData;

    pub(super) struct NotVisitor<T>(pub(super) PhantomData<T>);

    impl<'de, T: Deserialize<'de> + TemplatedNumber> NotVisitor<T> {
        fn number<E: de::Error, V: IntoDeserializer<'de, E>>(
            v: V,
        ) -> Result<NumberOrTemplate<T>, E> {
            T::deserialize(v.into_deserializer()).map(NumberOrTemplate::Number)
        }

        fn hooked<E: de::Error>(
            self,
            v: Option<T>,
            unexpected: de::Unexpected,
        ) -> Result<NumberOrTemplate<T>, E> {
            v.map(NumberOrTemplate::Number)
                .ok_or_else(|| E::invalid_value(unexpected, &self))
        }
    }

    impl<'de, T: Deserialize<'de> + TemplatedNumber> Visitor<'de> for NotVisitor<T> {
        type Value = NumberOrTemplate<T>;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("a number or a template string such as \"{{ workload.value }}\"")
        }
        fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
            // serde_yaml reports `0` as unsigned, so a signed 0 is a `-0`.
            if v == 0 {
                return Ok(NumberOrTemplate::Number(T::negative_zero()));
            }
            Self::number(v)
        }
        fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
            Self::number(v)
        }
        fn visit_i128<E: de::Error>(self, v: i128) -> Result<Self::Value, E> {
            let wide = de::Unexpected::Other("128-bit integer");
            self.hooked(T::from_wide_int(v), wide)
        }
        fn visit_u128<E: de::Error>(self, v: u128) -> Result<Self::Value, E> {
            let wide = de::Unexpected::Other("128-bit integer");
            self.hooked(T::from_wide_uint(v), wide)
        }
        fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
            Self::number(v)
        }
        fn visit_str<E: de::Error>(self, s: &str) -> Result<Self::Value, E> {
            if super::is_template_string(s) {
                Ok(NumberOrTemplate::Template(s.to_owned()))
            } else {
                self.hooked(T::from_leading_zero_digits(s), de::Unexpected::Str(s))
            }
        }
        /// A custom-tagged value (`!custom 5`): the tag is dropped, as for
        /// the strict string fields.
        fn visit_enum<A: EnumAccess<'de>>(self, data: A) -> Result<Self::Value, A::Error> {
            let (_tag, v) = data.variant::<de::IgnoredAny>()?;
            v.newtype_variant::<NumberOrTemplate<T>>()
        }
    }
}

#[cfg(feature = "json-schema")]
impl<T: schemars::JsonSchema + TemplatedNumber> schemars::JsonSchema for NumberOrTemplate<T> {
    fn inline_schema() -> bool {
        true
    }
    fn schema_name() -> std::borrow::Cow<'static, str> {
        format!("NumberOrTemplate_{}", T::schema_name()).into()
    }
    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let mut any_of = vec![
            serde_json::to_value(generator.subschema_for::<T>()).expect("schema is JSON"),
            serde_json::json!({
                "type": "string",
                "description": "A Jinja template rendered at run time to a number.",
                "pattern": TEMPLATE_PATTERN
            }),
        ];
        if let Some(pattern) = T::LEADING_ZERO_PATTERN {
            any_of.push(serde_json::json!({
                "type": "string",
                "description": LEADING_ZERO_DESCRIPTION,
                "pattern": pattern
            }));
        }
        schemars::json_schema!({ "anyOf": any_of })
    }
}

/// Frame sizing / leasing policy for a `mode: cursor` loop.
///
/// Only `max_rows` is load-bearing in the orchestrator-driven port (it caps
/// each claim and is injected as `__frame_max_rows` into the claim render
/// context).  The lease/heartbeat/byte fields are accepted for playbook
/// compatibility with the Python engine; stale-reclaim is handled by the
/// playbook's own claim SQL (its `reclaim_stale` CTE), so they are advisory.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct FrameSpec {
    /// Max rows claimed per frame (the claim SQL's `LIMIT {{ __frame_max_rows }}`).
    #[serde(default)]
    pub max_rows: Option<NumberOrTemplate<i64>>,
    /// Parsed but not yet enforced by the orchestrator; a templated value is accepted but not validated.
    #[serde(default)]
    pub max_seconds: Option<NumberOrTemplate<f64>>,
    /// Parsed but not yet enforced by the orchestrator; a templated value is accepted but not validated.
    #[serde(default)]
    pub max_bytes: Option<NumberOrTemplate<i64>>,
    /// Parsed but not yet enforced by the orchestrator; a templated value is accepted but not validated.
    #[serde(default)]
    pub lease_seconds: Option<NumberOrTemplate<f64>>,
    /// Parsed but not yet enforced by the orchestrator; a templated value is accepted but not validated.
    #[serde(default)]
    pub heartbeat_seconds: Option<NumberOrTemplate<f64>>,
    /// Rows of one frame to dispatch concurrently (1 = sequential within frame).
    #[serde(default)]
    pub row_concurrency: Option<NumberOrTemplate<i32>>,
    /// `row` (default) binds `iter.<name>` to one row; `frame` is reserved.
    #[serde(default)]
    pub process: Option<String>,
}

/// The claim block of a `mode: cursor` loop — a SQL tool that atomically
/// leases a frame of work rows and returns them (its `RETURNING` columns
/// become the per-row `iter.<iterator>` object).
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CursorClaim {
    /// Tool kind running the claim (default `postgres`).
    #[serde(default = "default_cursor_kind")]
    pub kind: String,
    /// Credential alias for the claim tool.
    #[serde(default)]
    pub auth: Option<String>,
    /// The claim SQL (atomic lease, e.g. `... FOR UPDATE SKIP LOCKED ... RETURNING ...`).
    pub claim: String,
}

fn default_cursor_kind() -> String {
    "postgres".to_string()
}

/// Loop runtime specification (canonical format).
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoopSpec {
    /// Execution mode: sequential, parallel, or cursor.
    #[serde(default)]
    pub mode: LoopMode,

    /// Maximum concurrent iterations in parallel mode / frames in cursor mode.
    /// Parsed but not yet enforced by the orchestrator; a templated value is accepted but not validated.
    #[serde(default)]
    pub max_in_flight: Option<NumberOrTemplate<i32>>,

    /// Frame sizing/leasing policy (cursor mode only).
    #[serde(default)]
    pub frame: Option<FrameSpec>,
}

/// Step-level loop configuration (canonical format).
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Loop {
    /// Jinja expression for collection to iterate over.  Required for
    /// `sequential` / `parallel`; absent for `cursor` (which claims work).
    #[serde(rename = "in", default)]
    pub in_expr: Option<String>,

    /// Claim block for `mode: cursor` loops.
    #[serde(default)]
    pub cursor: Option<CursorClaim>,

    /// Variable name for each item.
    pub iterator: String,

    /// Loop spec with mode (canonical format).
    #[serde(default)]
    pub spec: Option<LoopSpec>,
}

impl Loop {
    /// Resolved loop mode (defaults to sequential when no spec).
    pub fn mode(&self) -> LoopMode {
        self.spec
            .as_ref()
            .map(|s| s.mode.clone())
            .unwrap_or(LoopMode::Sequential)
    }
}

// ============================================================================
// Next Transitions (Canonical v10 Format)
// ============================================================================

/// Strict string fields for `next` targets, arcs and the router spec (review
/// r16).
///
/// A derived `String` field asks the deserializer for a string, and
/// serde_yaml then reads any scalar as its text: `when: false` became
/// `"false"`, `step: true` became `"true"`, `mode: 1` became `"1"`. `main`'s
/// untagged buffer kept the scalar's type and refused these, and JSON and the
/// schema refuse them too. These helpers ask for the value's own type
/// (`deserialize_any`) and accept only a string: a quoted or `!!str` scalar
/// is a string, a plain `false`/`1`/`1.5` is not. For the optional fields
/// (`when`, `mode`) a null is absent, as on `main` and in the schema. A
/// custom-tagged string (`when: !custom x`) keeps the r10 behaviour, tag
/// dropped; a custom-tagged non-string is refused.
mod strict_str {
    use serde::de::{self, DeserializeSeed, Deserializer, EnumAccess, VariantAccess, Visitor};
    use std::fmt;

    struct Str;

    impl<'de> Visitor<'de> for Str {
        type Value = String;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("a string")
        }
        fn visit_str<E: de::Error>(self, s: &str) -> Result<String, E> {
            Ok(s.to_owned())
        }
        fn visit_string<E: de::Error>(self, s: String) -> Result<String, E> {
            Ok(s)
        }
        fn visit_enum<A: EnumAccess<'de>>(self, data: A) -> Result<String, A::Error> {
            let (_tag, v) = data.variant::<de::IgnoredAny>()?;
            v.newtype_variant_seed(StrSeed)
        }
    }

    struct StrSeed;

    impl<'de> DeserializeSeed<'de> for StrSeed {
        type Value = String;
        fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<String, D::Error> {
            d.deserialize_any(Str)
        }
    }

    struct OptStr;

    impl<'de> Visitor<'de> for OptStr {
        type Value = Option<String>;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("a string or null")
        }
        fn visit_str<E: de::Error>(self, s: &str) -> Result<Self::Value, E> {
            Ok(Some(s.to_owned()))
        }
        fn visit_string<E: de::Error>(self, s: String) -> Result<Self::Value, E> {
            Ok(Some(s))
        }
        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
            d.deserialize_any(OptStr)
        }
        fn visit_enum<A: EnumAccess<'de>>(self, data: A) -> Result<Self::Value, A::Error> {
            let (_tag, v) = data.variant::<de::IgnoredAny>()?;
            v.newtype_variant_seed(StrSeed).map(Some)
        }
    }

    pub(super) fn string<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
        d.deserialize_any(Str)
    }

    pub(super) fn opt_string<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
        d.deserialize_any(OptStr)
    }
}

/// Arc specification for v10 next router format.
/// Canonical format: next.arcs[].when for conditional routing (Petri-net arcs).
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NextArc {
    /// Target step name.
    #[serde(deserialize_with = "strict_str::string")]
    #[cfg_attr(feature = "json-schema", schemars(with = "String"))]
    pub step: String,

    /// Transition guard expression (Jinja2).
    /// Evaluated by server after step completion.
    #[serde(default, deserialize_with = "strict_str::opt_string")]
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<String>"))]
    pub when: Option<String>,

    /// Arc-level variable mutations to apply to execution context before
    /// dispatching the downstream step.  Mirrors Python's `set:` on arcs.
    /// Scope-prefixed keys (`ctx.x`, `iter.x`, `step.x`) are stripped to
    /// the bare key; bare keys and unknown-scope dotted keys are written
    /// as-is.  Values are Jinja2 templates rendered against the producing
    /// step's completion context before being applied.
    ///
    /// YAML key: `set:`.  The legacy `args:` key is rejected by the Python
    /// reference parser and is NOT supported here.
    #[serde(default, rename = "set")]
    pub set_vars: Option<HashMap<String, serde_json::Value>>,
}

/// Next router spec for v10 format.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NextRouterSpec {
    /// Routing mode: exclusive (first match) or inclusive (all matches).
    #[serde(default, deserialize_with = "strict_str::opt_string")]
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<String>"))]
    pub mode: Option<String>,
}

/// Canonical v10 next router format with spec and arcs. A map with `step` but
/// no `arcs` is refused (with or without `spec`): write a single target as
/// `next: [{step: end}]` or `next: {arcs: [{step: end}]}`.
//
// `dependentRequired` mirrors that rule of the custom `NextSpec` decoder
// (`next_spec_de`, reviews r9/r10), so the published schema refuses what the
// parser refuses; `tests/schema_parity.rs` pins the two together.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[cfg_attr(
    feature = "json-schema",
    schemars(extend("dependentRequired" = {"step": ["arcs"]}))
)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NextRouter {
    /// Router specification (mode: exclusive/inclusive).
    #[serde(default)]
    pub spec: Option<NextRouterSpec>,

    /// List of arcs (outgoing transitions). Optional: a missing `arcs` is an
    /// empty router, unless the map has `step` (then it is rejected).
    #[serde(default)]
    pub arcs: Vec<NextArc>,
}

/// Legacy target for transition (deprecated, use NextArc).
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CanonicalNextTarget {
    /// Target step name.
    #[serde(deserialize_with = "strict_str::string")]
    #[cfg_attr(feature = "json-schema", schemars(with = "String"))]
    pub step: String,

    /// Transition guard expression (Jinja2).
    #[serde(default, deserialize_with = "strict_str::opt_string")]
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<String>"))]
    pub when: Option<String>,

    /// Arguments to pass to target step.
    #[serde(default)]
    pub args: Option<HashMap<String, serde_json::Value>>,
}

/// Next step specification - supports multiple formats for compatibility: a
/// step name, a list of step names, a list of `{ step, when?, args? }` targets,
/// or a router map `{ spec?, arcs? }`. A router with no `arcs` is an empty
/// router (it dispatches nothing), except a map with `step` and no `arcs`,
/// which is rejected. A list is never read as a router.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum NextSpec {
    /// List of step targets with optional `when` (legacy canonical): a
    /// sequence of `{ step, when?, args? }` maps.
    Targets(Vec<CanonicalNextTarget>),

    /// List of bare step names.
    List(Vec<String>),

    /// Single step name.
    Single(String),

    /// Canonical v10 router format: `{ spec: { mode: ... }, arcs: [...] }` (a map).
    Router(NextRouter),
}

// Deserialization dispatches on shape, not on variant order. serde decodes a
// *sequence* into a struct positionally, so a plain `#[serde(untagged)]` derive
// lets any list that fails `Targets` and `List` (e.g. `next: [{}, []]`) fall
// through into `Router`, with `spec` from element 0 and `arcs` from element 1:
// a router with no arcs that validation accepts and that silently ends the
// run (review r3). So the family is picked from the value's shape first: a
// string is `Single`, a sequence is `Targets` or `List`, a map is `Router`.
// Anything else, or a shape whose variants all fail, gets the error text the
// untagged derive produced. `Serialize` and the JSON Schema stay untagged (the
// attribute above), so the wire and schema forms are unchanged.
//
// The value is decoded in one streaming pass, with no intermediate buffer
// (review r8). An earlier version staged it in a `serde_json::Value`, which
// (a) failed on legal YAML that JSON cannot hold, such as a complex mapping
// key (`? [a, b]: 1`) inside an unknown key or an ignored `args`/`set`, which
// must only warn; and (b) collapsed duplicate members, so a direct JSON/YAML
// decode silently kept the last of two `arcs` (or `spec`). Here unknown and
// ignored members are skipped with `IgnoredAny` whatever they hold, and the
// typed structs (`CanonicalNextTarget`, `NextArc`, `NextRouterSpec`) decode
// straight from the input map, so their derived duplicate-field checks apply.
// Retained `args`/`set` maps still read their keys as strings, so key
// spelling (`True`, `~`, `0x1`) is kept.
mod next_spec_de {
    use super::{CanonicalNextTarget, NextArc, NextRouter, NextRouterSpec, NextSpec};
    use serde::de::{
        self, value::MapAccessDeserializer, DeserializeSeed, Deserializer, IgnoredAny, MapAccess,
        SeqAccess, Visitor,
    };
    use serde::Deserialize;
    use std::fmt;

    /// Same text the untagged derive emitted, so error messages for malformed
    /// `next` values keep their established wording.
    pub(super) const NO_MATCH: &str = "data did not match any variant of untagged enum NextSpec";

    /// A `next` map shaped like a single target (`next: {step: end}`): it has
    /// `step` but no `arcs` (with or without `spec`, including `spec: null`).
    /// Decoded as a router it would have no arcs and end the run without
    /// dispatching anything (reviews r9, r10), so it is refused with migration
    /// guidance, like the malformed lists of r3.
    pub(super) const TARGET_SHAPED_MAP: &str = "`next` is a map with `step` but no `arcs`: \
        a map is a router, and a router without `arcs` dispatches nothing and ends the run. \
        Write a single target as a list, `next: [{step: end}]`, \
        or as a router, `next: {arcs: [{step: end}]}`";

    fn no_match<E: de::Error>() -> E {
        E::custom(NO_MATCH)
    }

    pub(super) struct NextSpecVisitor;

    impl<'de> Visitor<'de> for NextSpecVisitor {
        type Value = NextSpec;

        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("a step name, a list of step names or targets, or a router map")
        }

        fn visit_str<E: de::Error>(self, s: &str) -> Result<NextSpec, E> {
            Ok(NextSpec::Single(s.to_owned()))
        }

        fn visit_string<E: de::Error>(self, s: String) -> Result<NextSpec, E> {
            Ok(NextSpec::Single(s))
        }

        // A sequence is `Targets` (all maps; also the empty list) or `List`
        // (all strings). Anything else, including a mix, is an error: an entry
        // written as a sequence must never fill a target's fields by position.
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<NextSpec, A::Error> {
            let mut names = Vec::new();
            let mut targets = Vec::new();
            while let Some(item) = seq.next_element::<SeqItem>()? {
                match item {
                    SeqItem::Name(n) => names.push(n),
                    SeqItem::Target(t) => targets.push(t),
                }
            }
            match (names.is_empty(), targets.is_empty()) {
                (true, _) => Ok(NextSpec::Targets(targets)),
                (false, true) => Ok(NextSpec::List(names)),
                (false, false) => Err(no_match()),
            }
        }

        // A map is a router. `spec` and `arcs` may each appear once (as the
        // derived struct decoder enforced); every other key, whatever its type
        // or value, is skipped (it only warns, see `parse`), except that a map
        // with `step` and no `arcs` is target-shaped and refused, whether or
        // not `spec` is present (see `TARGET_SHAPED_MAP`, reviews r9/r10).
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<NextSpec, A::Error> {
            let mut spec: Option<Option<NextRouterSpec>> = None;
            let mut arcs: Option<Vec<NextArc>> = None;
            let mut has_step = false;
            while let Some(key) = map.next_key::<RouterKey>()? {
                match key {
                    RouterKey::Step => {
                        has_step = true;
                        map.next_value::<IgnoredAny>()?;
                    }
                    RouterKey::Spec => {
                        if spec.is_some() {
                            return Err(no_match());
                        }
                        spec = Some(map.next_value::<SpecSlot>()?.0);
                    }
                    RouterKey::Arcs => {
                        if arcs.is_some() {
                            return Err(no_match());
                        }
                        arcs = Some(map.next_value::<ArcsSlot>()?.0);
                    }
                    RouterKey::Other => {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
            }
            if has_step && arcs.is_none() {
                return Err(de::Error::custom(TARGET_SHAPED_MAP));
            }
            Ok(NextSpec::Router(NextRouter {
                spec: spec.flatten(),
                arcs: arcs.unwrap_or_default(),
            }))
        }
    }

    /// One entry of the list form.
    enum SeqItem {
        Name(String),
        Target(CanonicalNextTarget),
    }

    impl<'de> Deserialize<'de> for SeqItem {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = SeqItem;
                fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                    f.write_str("a step name or a { step, when?, args? } map")
                }
                fn visit_str<E: de::Error>(self, s: &str) -> Result<SeqItem, E> {
                    Ok(SeqItem::Name(s.to_owned()))
                }
                fn visit_string<E: de::Error>(self, s: String) -> Result<SeqItem, E> {
                    Ok(SeqItem::Name(s))
                }
                fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<SeqItem, A::Error> {
                    CanonicalNextTarget::deserialize(MapAccessDeserializer::new(KeyChecked(map)))
                        .map(SeqItem::Target)
                }
            }
            d.deserialize_any(V)
        }
    }

    /// A router-level key: `spec`, `arcs`, `step` (only noted, to refuse a
    /// target-shaped map), or anything else (any type, including a complex or
    /// tagged key), which is consumed and skipped.
    enum RouterKey {
        Spec,
        Arcs,
        Step,
        Other,
    }

    impl<'de> Deserialize<'de> for RouterKey {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = RouterKey;
                fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                    f.write_str("a router key")
                }
                fn visit_str<E: de::Error>(self, s: &str) -> Result<RouterKey, E> {
                    Ok(match s {
                        "spec" => RouterKey::Spec,
                        "arcs" => RouterKey::Arcs,
                        "step" => RouterKey::Step,
                        _ => RouterKey::Other,
                    })
                }
                fn visit_bool<E: de::Error>(self, _: bool) -> Result<RouterKey, E> {
                    Ok(RouterKey::Other)
                }
                fn visit_i64<E: de::Error>(self, _: i64) -> Result<RouterKey, E> {
                    Ok(RouterKey::Other)
                }
                fn visit_i128<E: de::Error>(self, _: i128) -> Result<RouterKey, E> {
                    Ok(RouterKey::Other)
                }
                fn visit_u64<E: de::Error>(self, _: u64) -> Result<RouterKey, E> {
                    Ok(RouterKey::Other)
                }
                fn visit_u128<E: de::Error>(self, _: u128) -> Result<RouterKey, E> {
                    Ok(RouterKey::Other)
                }
                fn visit_f64<E: de::Error>(self, _: f64) -> Result<RouterKey, E> {
                    Ok(RouterKey::Other)
                }
                fn visit_bytes<E: de::Error>(self, _: &[u8]) -> Result<RouterKey, E> {
                    Ok(RouterKey::Other)
                }
                fn visit_unit<E: de::Error>(self) -> Result<RouterKey, E> {
                    Ok(RouterKey::Other)
                }
                fn visit_none<E: de::Error>(self) -> Result<RouterKey, E> {
                    Ok(RouterKey::Other)
                }
                fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<RouterKey, D2::Error> {
                    IgnoredAny::deserialize(d).map(|_| RouterKey::Other)
                }
                fn visit_newtype_struct<D2: Deserializer<'de>>(
                    self,
                    d: D2,
                ) -> Result<RouterKey, D2::Error> {
                    IgnoredAny::deserialize(d).map(|_| RouterKey::Other)
                }
                fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<RouterKey, A::Error> {
                    IgnoredAny.visit_seq(seq).map(|_| RouterKey::Other)
                }
                fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<RouterKey, A::Error> {
                    IgnoredAny.visit_map(map).map(|_| RouterKey::Other)
                }
                fn visit_enum<A: de::EnumAccess<'de>>(
                    self,
                    data: A,
                ) -> Result<RouterKey, A::Error> {
                    IgnoredAny.visit_enum(data).map(|_| RouterKey::Other)
                }
            }
            d.deserialize_any(V)
        }
    }

    /// `next.spec`: a map, or null (absent). A sequence (`spec: [exclusive]`)
    /// or a scalar is an error.
    struct SpecSlot(Option<NextRouterSpec>);

    impl<'de> Deserialize<'de> for SpecSlot {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = SpecSlot;
                fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                    f.write_str("a router spec map")
                }
                fn visit_unit<E: de::Error>(self) -> Result<SpecSlot, E> {
                    Ok(SpecSlot(None))
                }
                fn visit_none<E: de::Error>(self) -> Result<SpecSlot, E> {
                    Ok(SpecSlot(None))
                }
                fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<SpecSlot, D2::Error> {
                    d.deserialize_any(V)
                }
                fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<SpecSlot, A::Error> {
                    NextRouterSpec::deserialize(MapAccessDeserializer::new(KeyChecked(map)))
                        .map(|s| SpecSlot(Some(s)))
                }
            }
            d.deserialize_any(V)
        }
    }

    /// `next.arcs`: a sequence of maps. An arc written as a sequence
    /// (`arcs: [[end]]`) is an error, never a positional `NextArc`.
    struct ArcsSlot(Vec<NextArc>);

    impl<'de> Deserialize<'de> for ArcsSlot {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = ArcsSlot;
                fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                    f.write_str("a list of arc maps")
                }
                fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<ArcsSlot, A::Error> {
                    let mut arcs = Vec::new();
                    while let Some(arc) = seq.next_element_seed(ArcSeed)? {
                        arcs.push(arc);
                    }
                    Ok(ArcsSlot(arcs))
                }
            }
            d.deserialize_any(V)
        }
    }

    struct ArcSeed;

    impl<'de> DeserializeSeed<'de> for ArcSeed {
        type Value = NextArc;
        fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<NextArc, D::Error> {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = NextArc;
                fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                    f.write_str("an arc map { step, when?, set? }")
                }
                fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<NextArc, A::Error> {
                    NextArc::deserialize(MapAccessDeserializer::new(KeyChecked(map)))
                }
            }
            d.deserialize_any(V)
        }
    }

    /// The map of a list target, a router arc or a router spec, with each
    /// direct key checked before the derived struct decoder sees it.
    ///
    /// Owner decision (review r10): a complex (`? [a, b]: 1`) or custom-tagged
    /// (`!custom k: 1`) key placed directly on one of these maps is a hard
    /// error, as on origin/main, where the untagged buffer refused both. The
    /// derived field visitor alone is not enough: serde_yaml hands it a tagged
    /// scalar key as its plain string, so `!custom when: x` would silently set
    /// `when`. Here the key is read with `deserialize_any`, which reports a
    /// custom tag as an enum and a complex key as a sequence or map, and both
    /// are refused. Plain and core-tagged (`!!str`) string keys pass through
    /// unchanged. A non-string scalar key (`1`, `true`, `~`) can never name a
    /// field, so it is passed on as an empty name (an unknown field, skipped
    /// and warned about by `parse`), never as a field index.
    ///
    /// This is one of two exceptions to warn-only unknown keys. The other
    /// needs no wrapper: outside `next`, the derived struct decoders refuse a
    /// complex key themselves ("invalid type: ..., expected field
    /// identifier"), owner decision noetl/server#622, kept as a hard error
    /// (see `parse::outer_key_is_hard_error`).
    struct KeyChecked<A>(A);

    impl<'de, A: MapAccess<'de>> MapAccess<'de> for KeyChecked<A> {
        type Error = A::Error;

        fn next_key_seed<K: DeserializeSeed<'de>>(
            &mut self,
            seed: K,
        ) -> Result<Option<K::Value>, A::Error> {
            self.0.next_key_seed(KeySeed(seed))
        }

        fn next_value_seed<V: DeserializeSeed<'de>>(
            &mut self,
            seed: V,
        ) -> Result<V::Value, A::Error> {
            self.0.next_value_seed(seed)
        }

        fn size_hint(&self) -> Option<usize> {
            self.0.size_hint()
        }
    }

    struct KeySeed<K>(K);

    impl<'de, K: DeserializeSeed<'de>> DeserializeSeed<'de> for KeySeed<K> {
        type Value = K::Value;
        fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<K::Value, D::Error> {
            d.deserialize_any(KeyVisitor(self.0))
        }
    }

    struct KeyVisitor<K>(K);

    impl<'de, K: DeserializeSeed<'de>> KeyVisitor<K> {
        fn name<E: de::Error>(self, s: &str) -> Result<K::Value, E> {
            use serde::de::IntoDeserializer;
            self.0.deserialize(s.into_deserializer())
        }
    }

    // Unlisted `visit_*` methods (sequence, map, enum = a custom tag, bytes)
    // keep serde's default: an invalid-type error.
    impl<'de, K: DeserializeSeed<'de>> Visitor<'de> for KeyVisitor<K> {
        type Value = K::Value;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("a plain field name (complex and tagged keys are not allowed here)")
        }
        fn visit_str<E: de::Error>(self, s: &str) -> Result<K::Value, E> {
            self.name(s)
        }
        fn visit_bool<E: de::Error>(self, _: bool) -> Result<K::Value, E> {
            self.name("")
        }
        fn visit_i64<E: de::Error>(self, _: i64) -> Result<K::Value, E> {
            self.name("")
        }
        fn visit_i128<E: de::Error>(self, _: i128) -> Result<K::Value, E> {
            self.name("")
        }
        fn visit_u64<E: de::Error>(self, _: u64) -> Result<K::Value, E> {
            self.name("")
        }
        fn visit_u128<E: de::Error>(self, _: u128) -> Result<K::Value, E> {
            self.name("")
        }
        fn visit_f64<E: de::Error>(self, _: f64) -> Result<K::Value, E> {
            self.name("")
        }
        fn visit_unit<E: de::Error>(self) -> Result<K::Value, E> {
            self.name("")
        }
        fn visit_none<E: de::Error>(self) -> Result<K::Value, E> {
            self.name("")
        }
    }
}

impl<'de> Deserialize<'de> for NextSpec {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        // Every failure (wrong shape, duplicate `spec`/`arcs`, a bad target
        // or arc) reports the established untagged-enum text, except the
        // target-shaped map, which keeps its migration guidance (review r9).
        deserializer
            .deserialize_any(next_spec_de::NextSpecVisitor)
            .map_err(|e| {
                if e.to_string().contains(next_spec_de::TARGET_SHAPED_MAP) {
                    serde::de::Error::custom(next_spec_de::TARGET_SHAPED_MAP)
                } else {
                    serde::de::Error::custom(next_spec_de::NO_MATCH)
                }
            })
    }
}

// ============================================================================
// Step Specification
// ============================================================================

/// Step-level behavior configuration.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StepSpec {
    /// Next evaluation mode: exclusive (first match) or inclusive (all matches).
    #[serde(default)]
    pub next_mode: Option<String>,

    /// Step timeout (e.g., "30s", "5m").
    #[serde(default)]
    pub timeout: Option<String>,

    /// Error handling: fail, continue, or retry.
    #[serde(default)]
    pub on_error: Option<String>,
}

// ============================================================================
// Step Definition (Canonical Format)
// ============================================================================

/// Workflow step with canonical format control flow.
///
/// Canonical step structure:
/// - step: name (unique identifier)
/// - desc: description
/// - spec: step behavior (next_mode, timeout, on_error)
/// - when: transition enable guard (evaluated by server on input token)
/// - loop: optional loop wrapper with spec.mode
/// - tool: ordered pipeline (list of labeled tasks) OR single tool shorthand
/// - next: outgoing arcs with optional when conditions for routing
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Step {
    /// Step name (unique identifier).
    pub step: String,

    /// Step description.
    #[serde(default)]
    pub desc: Option<String>,

    /// Step behavior configuration.
    #[serde(default)]
    pub spec: Option<StepSpec>,

    /// Transition enable guard (canonical format).
    /// Jinja2 expression evaluated by server before step runs.
    #[serde(default)]
    pub when: Option<String>,

    /// Input arguments for this step.
    #[serde(default)]
    pub args: Option<HashMap<String, serde_json::Value>>,

    /// Variables to extract from step result.
    #[serde(default)]
    pub vars: Option<HashMap<String, serde_json::Value>>,

    /// Step-level `set:` mutations — template expressions rendered
    /// against the producing step's completion context, then applied
    /// via scope-prefix stripping (`ctx.x` → `x`) exactly like
    /// arc-level `set:`.  Mirrors Python's step-level `set:` in
    /// `noetl/core/dsl/engine/executor/transitions.py`.
    #[serde(default, rename = "set")]
    pub set_vars: Option<HashMap<String, serde_json::Value>>,

    /// Loop configuration with spec.mode.
    #[serde(default)]
    pub r#loop: Option<Loop>,

    /// Tool configuration - single tool or pipeline.
    pub tool: ToolDefinition,

    /// Next step(s) with optional when conditions for routing.
    #[serde(default)]
    pub next: Option<NextSpec>,
}

// ============================================================================
// Workbook and Keychain
// ============================================================================

/// Reusable task definition in workbook.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkbookTask {
    /// Task name.
    pub name: String,

    /// Tool configuration.
    pub tool: ToolSpec,

    /// Optional sink configuration.
    #[serde(default)]
    pub sink: Option<serde_json::Value>,
}

/// Keychain entry for credential/token definitions.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeychainDef {
    /// Keychain entry name.
    pub name: String,

    /// Credential reference.
    #[serde(default)]
    pub credential: Option<String>,

    /// Token type.
    #[serde(default)]
    pub token_type: Option<String>,

    /// Scope type.
    #[serde(default)]
    pub scope: Option<String>,

    /// Secret-source backend that resolves this entry: `gcp` (Google Secret
    /// Manager), `aws`, `azure`, `vault`, `k8s`. When set, the server-side
    /// keychain resolver fetches the value(s) from this provider on a cache
    /// miss (Secrets Wallet Phase 3b). `None` means the entry is supplied by
    /// other means (pre-registered credential, minted token).
    #[serde(default)]
    pub provider: Option<String>,

    /// Credential alias used to authenticate to `provider` (e.g. a service
    /// account). On a provider that authenticates by ambient identity (GCP
    /// Workload Identity), this is unused.
    #[serde(default)]
    pub auth: Option<String>,

    /// Output-key → secret-reference map. Each value is a secret-path template
    /// (rendered against the workload at resolution time); the resolved entry
    /// is the object `{ <key>: <secret-value>, ... }` — the "auth object as a
    /// map" shape. Absent for single-value entries.
    #[serde(default)]
    pub map: Option<HashMap<String, String>>,

    /// Secrets Wallet Phase 6a — home region of this secret (e.g.
    /// `us-east-1`, `europe-west4`).  When set, the resolver passes it to the
    /// chosen [`crate::secrets::SecretProvider`]: AWS uses it as the regional
    /// endpoint host; Azure / Vault use it for vault / cluster routing; GCP
    /// uses it as part of the resource id.  `None` falls back to the server's
    /// `NOETL_SERVER_REGION` env.  Per `agents/rules/safety.md`, the region is
    /// a routing hint, not a secret — public-safe.
    #[serde(default)]
    pub region: Option<String>,

    /// Secrets Wallet Phase 6c — residency policy.  Controls whether a
    /// server in a different region than this entry's `region` is allowed
    /// to resolve it.  See [`crate::secrets::residency::Residency`].
    #[serde(default)]
    pub residency: Residency,

    /// Secrets Wallet Phase 6c — extra regions (besides the entry's own
    /// `region`) from which resolution is allowed when `residency` is
    /// `strict` or `advisory`.  Empty by default.
    #[serde(default)]
    pub allowed_regions: Vec<String>,

    /// Secrets Wallet Phase 6e — opt-out for the cross-region broker
    /// fallback.  When `true`, a strict-mode residency denial bubbles up
    /// as `ResidencyViolation` even if a broker is configured for the
    /// entry's region — used for credentials whose policy says "this
    /// data physically cannot leave its home region, full stop."
    /// Default `false` (broker fallback honoured when registered).
    #[serde(default)]
    pub no_broker_fallback: bool,

    /// Auto-renew flag.
    #[serde(default)]
    pub auto_renew: bool,

    /// Additional configuration (e.g. `kind`, provider-specific knobs).
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

// ============================================================================
// Playbook Metadata
// ============================================================================

/// Playbook metadata.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Metadata {
    /// Playbook name (required).
    pub name: String,

    /// Resource path.
    #[serde(default)]
    pub path: Option<String>,

    /// Description.
    #[serde(default)]
    pub description: Option<String>,

    /// Labels for filtering.
    #[serde(default)]
    pub labels: Option<HashMap<String, String>>,

    /// Additional metadata.
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

// ============================================================================
// Playbook Definition
// ============================================================================

/// Complete workflow definition (v2 canonical format).
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Playbook {
    /// API version (noetl.io/v2).
    #[serde(rename = "apiVersion")]
    pub api_version: String,

    /// Resource kind (Playbook).
    pub kind: String,

    /// Metadata (name, path, labels).
    pub metadata: Metadata,

    /// Global workflow variables.
    #[serde(default)]
    pub workload: Option<serde_json::Value>,

    /// Top-level variables (canonical format).
    #[serde(default)]
    pub vars: Option<HashMap<String, serde_json::Value>>,

    /// Keychain definitions for credentials and tokens.
    #[serde(default)]
    pub keychain: Option<Vec<KeychainDef>>,

    /// Reusable tasks.
    #[serde(default)]
    pub workbook: Option<Vec<WorkbookTask>>,

    /// Workflow steps.
    pub workflow: Vec<Step>,
}

impl Playbook {
    /// Check if workflow has a start step.
    pub fn has_start_step(&self) -> bool {
        self.workflow.iter().any(|s| s.step == "start")
    }

    /// Get a step by name.
    pub fn get_step(&self, name: &str) -> Option<&Step> {
        self.workflow.iter().find(|s| s.step == name)
    }

    /// Get all step names.
    pub fn step_names(&self) -> Vec<&str> {
        self.workflow.iter().map(|s| s.step.as_str()).collect()
    }

    /// Get the resource path.
    pub fn path(&self) -> Option<&str> {
        self.metadata.path.as_deref()
    }

    /// Find a keychain definition by its alias name.
    ///
    /// The server-side keychain resolver (Secrets Wallet Phase 3b) uses this
    /// to look up how an `auth: "{{ alias }}"` reference is sourced — e.g. a
    /// `provider: gcp` entry whose `map` points at Secret Manager paths — when
    /// resolving the alias on a keychain cache miss.
    pub fn find_keychain(&self, alias: &str) -> Option<&KeychainDef> {
        self.keychain.as_ref()?.iter().find(|kc| kc.name == alias)
    }

    /// Get the playbook name.
    pub fn name(&self) -> &str {
        &self.metadata.name
    }
}

// ============================================================================
// Command Specification (Canonical Format)
// ============================================================================

/// Command-level behavior configuration.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CommandSpec {
    /// Next evaluation mode: exclusive (first match) or inclusive (all matches).
    #[serde(default)]
    pub next_mode: Option<String>,
}

/// Next target info for command routing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NextTargetInfo {
    /// Target step name.
    pub step: String,

    /// Transition guard expression.
    #[serde(default)]
    pub when: Option<String>,

    /// Arguments to pass.
    #[serde(default)]
    pub args: Option<HashMap<String, serde_json::Value>>,
}

// ============================================================================
// Tool Call and Command Models
// ============================================================================

/// Tool invocation details.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    /// Tool kind.
    pub kind: ToolKind,

    /// Tool-specific configuration.
    #[serde(default)]
    pub config: HashMap<String, serde_json::Value>,
}

impl ToolCall {
    /// Create from a ToolSpec.
    pub fn from_spec(spec: &ToolSpec) -> Self {
        let mut config = spec.extra.clone();

        if let Some(ref auth) = spec.auth {
            config.insert("auth".to_string(), auth.clone());
        }
        if let Some(ref libs) = spec.libs {
            config.insert("libs".to_string(), libs.clone());
        }
        if let Some(ref args) = spec.args {
            config.insert("args".to_string(), args.clone());
        }
        if let Some(ref code) = spec.code {
            config.insert("code".to_string(), serde_json::Value::String(code.clone()));
        }
        if let Some(ref url) = spec.url {
            config.insert("url".to_string(), serde_json::Value::String(url.clone()));
        }
        if let Some(ref method) = spec.method {
            config.insert(
                "method".to_string(),
                serde_json::Value::String(method.clone()),
            );
        }
        if let Some(ref query) = spec.query {
            config.insert(
                "query".to_string(),
                serde_json::Value::String(query.clone()),
            );
        }
        if let Some(ref command) = spec.command {
            // Pass through unchanged: a scalar stays a JSON string
            // (shell / db tools), an array stays an array (container
            // tool's `Vec<String>`).  See noetl/ai-meta#81.
            config.insert("command".to_string(), command.clone());
        }
        if let Some(ref connection) = spec.connection {
            config.insert(
                "connection".to_string(),
                serde_json::Value::String(connection.clone()),
            );
        }
        if let Some(ref params) = spec.params {
            config.insert(
                "params".to_string(),
                serde_json::to_value(params).unwrap_or_default(),
            );
        }
        if let Some(ref headers) = spec.headers {
            config.insert(
                "headers".to_string(),
                serde_json::to_value(headers).unwrap_or_default(),
            );
        }
        if let Some(ref eval) = spec.eval {
            config.insert(
                "eval".to_string(),
                serde_json::to_value(eval).unwrap_or_default(),
            );
        }
        if let Some(ref output_select) = spec.output_select {
            config.insert("output_select".to_string(), output_select.clone());
        }

        Self {
            kind: spec.kind.clone(),
            config,
        }
    }
}

/// Command to be executed by worker (canonical format).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Command {
    /// Execution identifier.
    pub execution_id: String,

    /// Step name.
    pub step: String,

    /// Tool invocation details.
    pub tool: ToolCall,

    /// Step input arguments.
    #[serde(default)]
    pub args: Option<HashMap<String, serde_json::Value>>,

    /// Full render context for Jinja2 templates.
    #[serde(default)]
    pub render_context: HashMap<String, serde_json::Value>,

    /// Pipeline tasks (for task_sequence execution).
    #[serde(default)]
    pub pipeline: Option<Vec<HashMap<String, serde_json::Value>>>,

    /// Next targets with optional when conditions for routing.
    #[serde(default)]
    pub next_targets: Option<Vec<NextTargetInfo>>,

    /// Command behavior specification.
    #[serde(default)]
    pub spec: Option<CommandSpec>,

    /// Attempt number for retries.
    #[serde(default = "default_attempt")]
    pub attempt: i32,

    /// Command priority (higher = more urgent).
    #[serde(default)]
    pub priority: i32,

    /// Retry backoff delay in seconds.
    #[serde(default)]
    pub backoff: Option<f64>,

    /// Maximum retry attempts.
    #[serde(default)]
    pub max_attempts: Option<i32>,

    /// Initial retry delay in seconds.
    #[serde(default)]
    pub retry_delay: Option<f64>,

    /// Retry backoff strategy.
    #[serde(default)]
    pub retry_backoff: Option<String>,

    /// Additional metadata.
    #[serde(default)]
    pub metadata: HashMap<String, serde_json::Value>,
}

fn default_attempt() -> i32 {
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    /// noetl/server#617: a rendered template is read back as the field's type,
    /// or fails naming the field, the template and the expected type (never
    /// the rendered value, review r7).
    #[test]
    fn number_or_template_resolve() {
        fn ok(v: &str) -> impl FnOnce(&str) -> crate::error::CoreResult<String> + '_ {
            move |_| Ok(v.to_string())
        }
        let t = |s: &str| NumberOrTemplate::<i64>::Template(s.to_string());
        assert_eq!(
            NumberOrTemplate::Number(9i64)
                .resolve("f", ok("x"))
                .unwrap(),
            9
        );
        assert_eq!(t("{{ n }}").resolve("f", ok(" 12\n")).unwrap(), 12);
        assert_eq!(t("{{ n / 2 }}").resolve("f", ok("4.0")).unwrap(), 4);
        for bad in ["", "abc", "2.5", "inf", "9223372036854775808"] {
            let e = t("{{ n }}").resolve("x.max_rows", ok(bad)).unwrap_err();
            assert_eq!(
                e.to_string(),
                "Validation error: 'x.max_rows' template '{{ n }}' did not render to a \
                 valid 64-bit integer"
            );
        }
        // Review r1: whole numbers are read from the digits, never through an
        // f64, so nothing above 2^53 is rounded into (or out of) range.
        let int = |v: &str| t("{{ n }}").resolve("f", ok(v)).ok();
        for (rendered, want) in [
            ("9007199254740993", Some(9007199254740993)),
            ("9007199254740993.0", Some(9007199254740993)),
            ("9007199254740992.5", None),
            ("9223372036854775807.000", Some(i64::MAX)),
            ("9223372036854775807.5", None),
            ("-9223372036854775808.0", Some(i64::MIN)),
            ("9223372036854775808.0", None),
            ("+7", Some(7)),
            ("5.", Some(5)),
            ("-0.0", Some(0)),
            ("1e3", Some(1000)),
            ("40E-1", Some(4)),
            ("4.5e1", Some(45)),
            ("1.25e1", None),
            ("1e19", None),
            ("1e400", None),
            ("1e-400", None),
            ("0.0e400", Some(0)),
            (".5", None),
            ("-", None),
            ("1e", None),
            ("1.2.3", None),
            ("NaN", None),
            ("0x10", None),
        ] {
            assert_eq!(int(rendered), want, "{rendered}");
        }
        // Review r4: extreme exponents are refused with the invalid-number
        // error, not an arithmetic overflow panic.
        for bad in [
            "1e9223372036854775807",
            "1e-9223372036854775808",
            "12e9223372036854775807",
            "1.5e-9223372036854775808",
            "-1e9223372036854775807",
            "1e9223372036854775808",
        ] {
            let e = t("{{ n }}").resolve("x.max_rows", ok(bad)).unwrap_err();
            assert_eq!(
                e.to_string(),
                "Validation error: 'x.max_rows' template '{{ n }}' did not render to a \
                 valid 64-bit integer",
                "{bad}"
            );
        }
        assert_eq!(int("0e9223372036854775807"), Some(0));
        assert_eq!(int("0e-9223372036854775808"), Some(0));
        let i = |v: &str| NumberOrTemplate::<i32>::Template("{{ n }}".into()).resolve("f", ok(v));
        assert!(i("1e9223372036854775807").is_err() && i("1e-9223372036854775808").is_err());
        assert_eq!(i("-2147483648.0").unwrap(), i32::MIN);
        assert_eq!(i("2147483647.000").unwrap(), i32::MAX);
        assert!(i("2147483648").is_err() && i("2147483648.0").is_err());
        assert!(i("2147483646.5").is_err());
        let f = |v: &str| NumberOrTemplate::<f64>::Template("{{ n }}".into()).resolve("f", ok(v));
        assert_eq!(f("2.5").unwrap(), 2.5);
        assert!(f("NaN").is_err() && f("inf").is_err() && f("x").is_err());
        // A render failure is passed through unchanged.
        let e = t("{{ n }}")
            .resolve("f", |_| {
                Err(crate::error::CoreError::Template("boom".into()))
            })
            .unwrap_err();
        assert_eq!(e.to_string(), "Template error: boom");
    }

    /// Review r7: a resolve error never carries the rendered value (it may be
    /// a secret from the workload), and quotes the authored template bounded.
    #[test]
    fn number_or_template_error_omits_rendered_value() {
        let renderer = crate::template::TemplateRenderer::new();
        let mut ctx = std::collections::HashMap::new();
        ctx.insert(
            "workload".to_string(),
            serde_json::json!({ "token": "s3cr3t-value" }),
        );
        let e = NumberOrTemplate::<i64>::Template("{{ workload.token }}".into())
            .resolve("loop.spec.frame.max_rows", |t| renderer.render(t, &ctx))
            .unwrap_err()
            .to_string();
        assert!(!e.contains("s3cr3t"), "{e}");
        assert_eq!(
            e,
            "Validation error: 'loop.spec.frame.max_rows' template '{{ workload.token }}' \
             did not render to a valid 64-bit integer"
        );

        let long = format!("{{{{ {} }}}}", "é".repeat(200));
        let e = NumberOrTemplate::<f64>::Template(long.clone())
            .resolve("f", |_| Ok("x".into()))
            .unwrap_err()
            .to_string();
        let quoted: String = long.chars().take(80).collect();
        assert_eq!(
            e,
            format!("Validation error: 'f' template '{quoted}...' did not render to a valid finite number")
        );
    }

    /// Review r1: a literal reads as exactly what the plain field it replaced
    /// (origin/main's `Option<i64>` / `Option<f64>` / `Option<i32>`) read,
    /// across YAML's lexical edge cases. The only differences are the
    /// documented widenings serde's data model cannot tell apart.
    #[test]
    fn number_or_template_literals_match_the_plain_fields() {
        #[derive(Deserialize)]
        #[serde(bound = "T: Deserialize<'de>")]
        struct Plain<T> {
            #[serde(default)]
            v: Option<T>,
        }
        #[derive(Deserialize)]
        #[serde(bound = "T: Deserialize<'de> + TemplatedNumber")]
        struct Templated<T> {
            #[serde(default)]
            v: Option<NumberOrTemplate<T>>,
        }
        fn both<T>(scalar: &str) -> (String, String)
        where
            T: for<'de> Deserialize<'de> + TemplatedNumber + std::fmt::Debug,
        {
            let doc = format!("v: {scalar}\n");
            let plain = serde_yaml::from_str::<Plain<T>>(&doc).ok().map(|p| p.v);
            let templated = serde_yaml::from_str::<Templated<T>>(&doc)
                .ok()
                .map(|p| p.v.map(|n| n.literal().expect("a literal")));
            // Debug keeps -0.0 and NaN apart from 0.0.
            (format!("{plain:?}"), format!("{templated:?}"))
        }
        // `|`-separated; some scalars contain spaces.
        let scalars = concat!(
            "0|-0|+0|00|-00|01|-01|+01|007|1|+1|-1|1.0|1.5|-0.0|+1.5|.5|5.|1e3|1E3|",
            "1e-3|-1e3|1e400|.inf|-.inf|.nan|inf|NaN|0x10|-0x10|+0x10|0o17|-0o7|",
            "0b101|0x|0x7fffffffffffffff|-0x8000000000000000|1_000|2147483647|",
            "2147483648|-2147483648|-2147483649|9007199254740993|",
            "9223372036854775807|9223372036854775808|-9223372036854775808|",
            "-9223372036854775809|18446744073709551615|18446744073709551616|",
            "340282366920938463463374607431768211456|true|false|~|null|\"5\"|'5'|",
            "\"1.5\"|abc|[1]|{a: 1}|!custom 01|!custom 5",
        )
        .split('|');
        // Integers in hex/octal/binary reach the visitor as the same integer
        // as their decimal form, and a quoted leading-zero decimal as the same
        // string as the plain one; the plain f64 field refused both.
        let f64_widened = [
            "0x10",
            "-0x10",
            "+0x10",
            "0o17",
            "-0o7",
            "0b101",
            "0x7fffffffffffffff",
            "-0x8000000000000000",
        ];
        for s in scalars {
            let (plain, templated) = both::<i64>(s);
            assert_eq!(plain, templated, "i64: {s}");
            let (plain, templated) = both::<i32>(s);
            assert_eq!(plain, templated, "i32: {s}");
            let (plain, templated) = both::<f64>(s);
            if f64_widened.contains(&s) {
                assert_eq!(plain, "None", "f64: {s} was refused");
                assert_ne!(templated, "None", "f64: {s} is now read");
            } else {
                assert_eq!(plain, templated, "f64: {s}");
            }
        }
        // Spot-check the values the reviewer named.
        assert_eq!(both::<f64>("01").1, "Some(Some(1.0))");
        assert_eq!(both::<f64>("-0").1, "Some(Some(-0.0))");
        assert_eq!(both::<i64>("0x10").1, "Some(Some(16))");
        // Review r3: a quoted leading-zero decimal reaches the visitor as the
        // same string as the plain `01`, so an `f64` field must take it to keep
        // reading the plain `01`; the published schema accepts that same
        // string on `f64` fields (tests/schema_parity.rs), and nothing else
        // that is not a template. Integer fields refuse it, as before.
        let quoted = both::<f64>("\"01\"");
        assert_eq!(
            (quoted.0.as_str(), quoted.1.as_str()),
            ("None", "Some(Some(1.0))")
        );
        for s in ["\"01\"", "'01'", "\"abc\"", "\"5\"", "\"1.5\""] {
            assert_eq!(both::<i64>(s), ("None".into(), "None".into()), "i64: {s}");
            assert_eq!(both::<i32>(s), ("None".into(), "None".into()), "i32: {s}");
        }
        for s in ["\"abc\"", "\"5\"", "\"1.5\"", "\"0x10\"", "\" 01\""] {
            assert_eq!(both::<f64>(s), ("None".into(), "None".into()), "f64: {s}");
        }
        // Finite only, as the plain field: `0` then 400 digits overflows.
        let huge = format!("0{}", "9".repeat(400));
        assert_eq!(both::<f64>(&huge), ("None".into(), "None".into()));
        // Review r10: no length cap. Beyond 308 digits after the `0`, the new
        // field reads exactly what the old plain `Option<f64>` read: a finite
        // literal of any length is accepted, an overflow refused by both.
        let zeros_309 = format!("0{}", "0".repeat(309));
        assert_eq!(
            both::<f64>(&zeros_309),
            ("Some(Some(0.0))".into(), "Some(Some(0.0))".into())
        );
        let neg_zeros_309 = format!("-0{}", "0".repeat(309));
        assert_eq!(
            both::<f64>(&neg_zeros_309),
            ("Some(Some(-0.0))".into(), "Some(Some(-0.0))".into())
        );
        // 400 digits, non-zero: finite (`...1` = 1.0) and overflowing (nines).
        let one_400 = format!("0{}1", "0".repeat(398));
        assert_eq!(
            both::<f64>(&one_400),
            ("Some(Some(1.0))".into(), "Some(Some(1.0))".into())
        );
        let nines_400 = format!("0{}", "9".repeat(399));
        assert_eq!(both::<f64>(&nines_400), ("None".into(), "None".into()));
        for s in [&zeros_309, &neg_zeros_309, &one_400, &nines_400] {
            let (plain, templated) = both::<f64>(s);
            assert_eq!(plain, templated, "f64: {} digits", s.len());
        }
    }

    /// Review r3: a string is a template exactly when the schema's template
    /// pattern (an unanchored `{{ ... }}` / `{% ... %}` search) matches it.
    #[test]
    fn number_or_template_strings_follow_the_schema_template_pattern() {
        let read = |s: &str| serde_yaml::from_str::<NumberOrTemplate<i64>>(s).ok();
        for s in [
            "'{{ x }}'",
            "'{{}}'",
            "'a {{ x }} b'",
            "'{% if a %}1{% endif %}'",
            "'{%%}'",
            "'{{ a }} }} {{'",
        ] {
            assert!(
                matches!(read(s), Some(NumberOrTemplate::Template(_))),
                "{s}"
            );
        }
        for s in [
            "'}} {{'",
            "'%} {%'",
            "'{{'",
            "'{{}'",
            "'{%}'",
            "'{ { x } }'",
            "'x'",
        ] {
            assert_eq!(read(s), None, "{s}");
        }
    }

    #[test]
    fn test_tool_kind_subscription_parses() {
        // noetl/ai-meta#90 Phase 1: the `subscription` tool kind must be
        // accepted by the server's typed ToolKind so a playbook using it
        // passes validation (the worker dispatches it generically).
        let kind: ToolKind = serde_json::from_str("\"subscription\"").unwrap();
        assert_eq!(kind, ToolKind::Subscription);
        assert_eq!(ToolKind::Subscription.to_string(), "subscription");

        // A full ToolSpec with the subscription drain fields round-trips
        // (source/operation/stream/consumer/batch/timeout_ms/ack land in
        // the flattened `extra` and pass through to the worker).
        let spec_yaml = r#"
kind: subscription
source: nats
operation: poll
auth: "nats_main"
stream: ORDERS
consumer: orders-drain
batch: 50
timeout_ms: 3000
ack: on_success
"#;
        let spec: ToolSpec = serde_yaml::from_str(spec_yaml).unwrap();
        assert_eq!(spec.kind, ToolKind::Subscription);
        assert_eq!(spec.auth, Some(serde_json::json!("nats_main")));
        assert_eq!(spec.extra.get("source").unwrap(), "nats");
        assert_eq!(spec.extra.get("consumer").unwrap(), "orders-drain");
    }

    #[test]
    fn test_parse_simple_playbook() {
        let yaml = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: test_playbook
  path: test/simple
workflow:
  - step: start
    tool:
      kind: python
      code: |
        result = {"status": "ok"}
    next:
      - step: end
  - step: end
    tool:
      kind: python
      code: |
        result = {"status": "done"}
"#;

        let playbook: Playbook = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(playbook.api_version, "noetl.io/v2");
        assert_eq!(playbook.kind, "Playbook");
        assert_eq!(playbook.name(), "test_playbook");
        assert!(playbook.has_start_step());
        assert_eq!(playbook.workflow.len(), 2);
    }

    #[test]
    fn test_parse_playbook_with_loop_spec() {
        let yaml = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: loop_test
workload:
  items: [1, 2, 3]
workflow:
  - step: start
    loop:
      in: "{{ workload.items }}"
      iterator: item
      spec:
        mode: sequential
    tool:
      kind: python
      code: |
        result = {"item": input_data.get("item")}
    args:
      item: "{{ item }}"
"#;

        let playbook: Playbook = serde_yaml::from_str(yaml).unwrap();
        let step = playbook.get_step("start").unwrap();
        assert!(step.r#loop.is_some());
        let loop_config = step.r#loop.as_ref().unwrap();
        assert_eq!(loop_config.iterator, "item");
        assert!(loop_config.spec.is_some());
        assert_eq!(
            loop_config.spec.as_ref().unwrap().mode,
            LoopMode::Sequential
        );
    }

    #[test]
    fn test_parse_playbook_with_next_when() {
        let yaml = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: routing_test
workflow:
  - step: start
    tool:
      kind: python
      code: |
        result = {"value": 10}
    next:
      - step: high
        when: "{{ start.value > 5 }}"
      - step: low
        when: "{{ start.value <= 5 }}"
  - step: high
    tool:
      kind: python
      code: |
        result = {"path": "high"}
  - step: low
    tool:
      kind: python
      code: |
        result = {"path": "low"}
"#;

        let playbook: Playbook = serde_yaml::from_str(yaml).unwrap();
        let step = playbook.get_step("start").unwrap();
        assert!(step.next.is_some());

        if let Some(NextSpec::Targets(targets)) = &step.next {
            assert_eq!(targets.len(), 2);
            assert_eq!(targets[0].step, "high");
            assert_eq!(targets[0].when, Some("{{ start.value > 5 }}".to_string()));
            assert_eq!(targets[1].step, "low");
        } else {
            panic!("Expected NextSpec::Targets");
        }
    }

    #[test]
    fn test_parse_playbook_with_v10_router_format() {
        let yaml = r#"
apiVersion: noetl.io/v10
kind: Playbook
metadata:
  name: v10_routing_test
workflow:
  - step: start
    tool:
      kind: python
      code: |
        result = {"value": 10}
    next:
      spec:
        mode: exclusive
      arcs:
        - step: high
          when: "{{ start.value > 5 }}"
        - step: low
          when: "{{ start.value <= 5 }}"
  - step: high
    tool:
      kind: python
      code: |
        result = {"path": "high"}
  - step: low
    tool:
      kind: python
      code: |
        result = {"path": "low"}
"#;

        let playbook: Playbook = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(playbook.api_version, "noetl.io/v10");
        let step = playbook.get_step("start").unwrap();
        assert!(step.next.is_some());

        if let Some(NextSpec::Router(router)) = &step.next {
            assert!(router.spec.is_some());
            assert_eq!(
                router.spec.as_ref().unwrap().mode,
                Some("exclusive".to_string())
            );
            assert_eq!(router.arcs.len(), 2);
            assert_eq!(router.arcs[0].step, "high");
            assert_eq!(
                router.arcs[0].when,
                Some("{{ start.value > 5 }}".to_string())
            );
            assert_eq!(router.arcs[1].step, "low");
        } else {
            panic!("Expected NextSpec::Router, got {:?}", step.next);
        }
    }

    #[test]
    fn test_parse_playbook_with_step_when() {
        let yaml = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: guard_test
workflow:
  - step: conditional
    when: "{{ workload.enabled }}"
    tool:
      kind: python
      code: |
        result = {"status": "ran"}
"#;

        let playbook: Playbook = serde_yaml::from_str(yaml).unwrap();
        let step = playbook.get_step("conditional").unwrap();
        assert_eq!(step.when, Some("{{ workload.enabled }}".to_string()));
    }

    #[test]
    fn test_parse_playbook_with_pipeline() {
        let yaml = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: pipeline_test
workflow:
  - step: fetch_transform
    tool:
      - fetch:
          kind: http
          url: "https://api.example.com/data"
          method: GET
          set:
            fetched_data: "{{ output }}"
      - transform:
          kind: python
          input:
            data: "{{ fetched_data }}"
          code: |
            result = {"processed": True}
    next:
      - step: end
  - step: end
    tool:
      kind: noop
"#;

        let playbook: Playbook = serde_yaml::from_str(yaml).unwrap();
        let step = playbook.get_step("fetch_transform").unwrap();

        if let ToolDefinition::Pipeline(tasks) = &step.tool {
            assert_eq!(tasks.len(), 2);
            // Nested form (label-as-key) — the existing back-compat shape.
            match &tasks[0] {
                PipelineItem::Nested(map) => assert!(map.contains_key("fetch")),
                PipelineItem::Flat(_) => panic!("Expected Nested form for label-as-key YAML"),
            }
            match &tasks[1] {
                PipelineItem::Nested(map) => assert!(map.contains_key("transform")),
                PipelineItem::Flat(_) => panic!("Expected Nested form for label-as-key YAML"),
            }
        } else {
            panic!("Expected ToolDefinition::Pipeline");
        }
    }

    #[test]
    fn test_parse_pipeline_with_name_as_field_shape() {
        // noetl/ai-meta#57 — the v10 canonical fixtures write
        // pipeline items in flat form with `name:` as a field
        // (not as the outer label-as-key map).  Both shapes must
        // decode into a Pipeline of the right cardinality with
        // labels addressable downstream.
        let yaml = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: pipeline_flat
workflow:
  - step: fetch_transform
    tool:
      - name: fetch
        kind: http
        url: "https://api.example.com"
      - name: transform
        kind: python
        code: "result = {'ok': True}"
"#;
        let playbook: Playbook = serde_yaml::from_str(yaml).unwrap();
        let step = playbook.get_step("fetch_transform").unwrap();
        if let ToolDefinition::Pipeline(tasks) = &step.tool {
            assert_eq!(tasks.len(), 2);
            // Flat form — pipeline-item label lives in spec.extra["name"].
            for (i, expected_label) in [(0usize, "fetch"), (1usize, "transform")] {
                match &tasks[i] {
                    PipelineItem::Flat(spec) => {
                        let name = spec
                            .extra
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        assert_eq!(name, expected_label);
                    }
                    PipelineItem::Nested(_) => {
                        panic!("Expected Flat form for name-as-field YAML")
                    }
                }
            }
        } else {
            panic!("Expected ToolDefinition::Pipeline");
        }
    }

    #[test]
    fn test_parse_tool_with_eval() {
        let yaml = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: eval_test
workflow:
  - step: fetch
    tool:
      kind: http
      url: "https://api.example.com/data"
      eval:
        - expr: "{{ outcome.error.retryable }}"
          do: retry
          attempts: 3
          backoff: exponential
          delay: 1.0
        - expr: "{{ outcome.status == 'error' }}"
          do: fail
        - else:
            do: continue
    next:
      - step: end
  - step: end
    tool:
      kind: noop
"#;

        let playbook: Playbook = serde_yaml::from_str(yaml).unwrap();
        let step = playbook.get_step("fetch").unwrap();

        if let ToolDefinition::Single(spec) = &step.tool {
            assert!(spec.eval.is_some());
            let eval = spec.eval.as_ref().unwrap();
            assert_eq!(eval.len(), 3);
        } else {
            panic!("Expected ToolDefinition::Single");
        }
    }

    #[test]
    fn test_tool_call_from_spec() {
        let spec = ToolSpec {
            kind: ToolKind::Python,
            eval: None,
            auth: None,
            libs: None,
            args: None,
            code: Some("return {}".to_string()),
            url: None,
            method: None,
            query: None,
            command: None,
            connection: None,
            params: None,
            headers: None,
            output_select: None,
            extra: HashMap::new(),
        };

        let call = ToolCall::from_spec(&spec);
        assert_eq!(call.kind, ToolKind::Python);
        assert!(call.config.contains_key("code"));
    }

    #[test]
    fn test_tool_spec_accepts_input_alias_for_args() {
        // Canonical NoETL v10 playbook YAML writes `input:` on the
        // tool block.  Without the serde alias, this is silently
        // dropped and the worker's Python wrapper's
        // `globals().update(args)` gets an empty dict.  See
        // noetl/ai-meta#56 — surfaced via hello_world e2e on the
        // Rust-only stack: `NameError: name 'message' is not
        // defined` because `input: { message: "{{ message }}" }`
        // never reached the wrapper.
        let yaml = r#"
kind: python
input:
  message: "Hello World"
  count: 42
code: |
  print(f"hello {message}")
"#;
        let spec: ToolSpec = serde_yaml::from_str(yaml).unwrap();
        let args = spec
            .args
            .clone()
            .expect("input alias should decode into args");
        assert_eq!(
            args.get("message").and_then(|v| v.as_str()),
            Some("Hello World")
        );
        assert_eq!(args.get("count").and_then(|v| v.as_i64()), Some(42));

        let call = ToolCall::from_spec(&spec);
        let call_args = call
            .config
            .get("args")
            .expect("ToolCall::from_spec should propagate args");
        assert_eq!(
            call_args.get("message").and_then(|v| v.as_str()),
            Some("Hello World")
        );
    }

    #[test]
    fn test_tool_spec_accepts_args_field_directly() {
        // Back-compat: existing fixtures that use `args:` keep
        // working alongside the new `input:` alias.
        let yaml = r#"
kind: python
args:
  x: 10
code: "print(x * 2)"
"#;
        let spec: ToolSpec = serde_yaml::from_str(yaml).unwrap();
        let args = spec.args.expect("args field decodes");
        assert_eq!(args.get("x").and_then(|v| v.as_i64()), Some(10));
    }

    #[test]
    fn test_container_array_command_decodes_and_passes_through() {
        // noetl/ai-meta#81 — the `container` tool kind writes
        // `command` as a K8s-Job-style array.  Before the fix
        // `ToolSpec.command` was `Option<String>`, so the array
        // failed the `ToolDefinition` untagged-enum match server-side
        // ("data did not match any variant").  It must now decode AND
        // pass through `ToolCall::from_spec` unchanged so the worker's
        // `ContainerConfig.command: Option<Vec<String>>` consumes it.
        let yaml = r#"
kind: container
image: alpine:3.19
command: ["/bin/sh", "-c"]
args: ["echo hi"]
"#;
        let spec: ToolSpec = serde_yaml::from_str(yaml).unwrap();
        let command = spec.command.clone().expect("array command decodes");
        let arr = command.as_array().expect("command is an array");
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0].as_str(), Some("/bin/sh"));
        assert_eq!(arr[1].as_str(), Some("-c"));

        // ToolCall::from_spec must carry the array verbatim — not
        // wrap it in a JSON string.
        let call = ToolCall::from_spec(&spec);
        let call_command = call
            .config
            .get("command")
            .expect("command propagated to ToolCall config");
        assert!(
            call_command.is_array(),
            "command must stay an array, got {call_command:?}"
        );
        assert_eq!(call_command, &serde_json::json!(["/bin/sh", "-c"]));
    }

    #[test]
    fn test_scalar_command_stays_a_string() {
        // Back-compat: shell / db tools write `command` as a scalar.
        // It must still decode and stay a JSON string through
        // `ToolCall::from_spec` so the worker's shell/db consumers
        // (which expect `String`) keep working.  See noetl/ai-meta#81.
        let yaml = r#"
kind: shell
command: "echo hi"
"#;
        let spec: ToolSpec = serde_yaml::from_str(yaml).unwrap();
        let command = spec.command.clone().expect("scalar command decodes");
        assert_eq!(command.as_str(), Some("echo hi"));

        let call = ToolCall::from_spec(&spec);
        let call_command = call.config.get("command").expect("command propagated");
        assert_eq!(call_command, &serde_json::json!("echo hi"));
    }

    #[test]
    fn test_step_names() {
        let yaml = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: test
workflow:
  - step: start
    tool:
      kind: python
      code: ""
  - step: process
    tool:
      kind: python
      code: ""
  - step: end
    tool:
      kind: python
      code: ""
"#;

        let playbook: Playbook = serde_yaml::from_str(yaml).unwrap();
        let names = playbook.step_names();
        assert_eq!(names, vec!["start", "process", "end"]);
    }

    const KEYCHAIN_YAML: &str = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: kc_test
keychain:
  - name: openai_token
    kind: secrets
    provider: gcp
    scope: global
    auth: "{{ gcp_auth }}"
    map:
      api_key: "{{ openai_secret_path }}"
  - name: plain_token
    credential: some_cred
workflow:
  - step: start
    tool:
      kind: python
      code: ""
"#;

    #[test]
    fn keychain_def_parses_typed_provider_auth_map() {
        let pb: Playbook = serde_yaml::from_str(KEYCHAIN_YAML).unwrap();
        let kc = pb.find_keychain("openai_token").expect("openai_token");
        assert_eq!(kc.provider.as_deref(), Some("gcp"));
        assert_eq!(kc.auth.as_deref(), Some("{{ gcp_auth }}"));
        assert_eq!(kc.scope.as_deref(), Some("global"));
        let map = kc.map.as_ref().expect("map");
        assert_eq!(
            map.get("api_key").map(String::as_str),
            Some("{{ openai_secret_path }}")
        );
        // `kind: secrets` lands in the flatten catch-all, not a typed field.
        assert_eq!(
            kc.extra.get("kind").and_then(|v| v.as_str()),
            Some("secrets")
        );
    }

    #[test]
    fn find_keychain_handles_missing_and_provider_less_entries() {
        let pb: Playbook = serde_yaml::from_str(KEYCHAIN_YAML).unwrap();
        // A provider-less entry parses with provider = None.
        let plain = pb.find_keychain("plain_token").expect("plain_token");
        assert_eq!(plain.provider, None);
        assert_eq!(plain.map, None);
        assert_eq!(plain.credential.as_deref(), Some("some_cred"));
        // Unknown alias → None.
        assert!(pb.find_keychain("nope").is_none());
    }

    #[test]
    fn find_keychain_none_when_no_keychain_block() {
        let yaml = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: no_kc
workflow:
  - step: start
    tool:
      kind: python
      code: ""
"#;
        let pb: Playbook = serde_yaml::from_str(yaml).unwrap();
        assert!(pb.find_keychain("anything").is_none());
    }

    #[test]
    fn test_next_arc_deserializes_set_field() {
        // Round-trip: YAML `set: { ctx.foo: '{{ bar }}' }` into NextArc
        // and confirm set_vars is populated with the unrendered template.
        let yaml = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: arc_set_test
workflow:
  - step: start
    tool:
      kind: python
      code: "result = {}"
    next:
      spec:
        mode: exclusive
      arcs:
        - step: use_vars
          set:
            ctx.test_var: '{{ initial_value }}'
            ctx.computed: 200
  - step: use_vars
    tool:
      kind: python
      code: "result = {}"
"#;
        let pb: Playbook = serde_yaml::from_str(yaml).unwrap();
        let start = pb.get_step("start").expect("start step");
        let next = start.next.as_ref().expect("next spec");
        let arcs = match next {
            NextSpec::Router(r) => &r.arcs,
            _ => panic!("expected Router, got {:?}", next),
        };
        assert_eq!(arcs.len(), 1, "one arc expected");
        let arc = &arcs[0];
        assert_eq!(arc.step, "use_vars");
        let set_vars = arc.set_vars.as_ref().expect("set_vars must be populated");
        assert!(
            set_vars.contains_key("ctx.test_var"),
            "ctx.test_var key must be present (unrendered)"
        );
        assert_eq!(
            set_vars.get("ctx.test_var"),
            Some(&serde_json::json!("{{ initial_value }}")),
            "template string must be preserved unrendered"
        );
        assert_eq!(
            set_vars.get("ctx.computed"),
            Some(&serde_json::json!(200)),
            "literal value must be preserved"
        );
    }
}

#[cfg(test)]
mod tool_kind_tests {
    use super::*;

    /// `ALL` must actually contain every variant. There is no reflection, so the
    /// guard is: each entry round-trips through serde, the count matches, and the
    /// names are distinct. A new variant that is not added here makes the count
    /// assertion fail. Round-trips under ALL_ON: `ALL` is the full vocabulary,
    /// gated kinds included.
    #[test]
    fn every_variant_is_in_all() {
        assert_eq!(ToolKind::ALL.len(), 27);
        let mut names: Vec<String> = ToolKind::ALL.iter().map(|k| k.to_string()).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), 27, "ALL contains a duplicate");
        for k in ToolKind::ALL {
            let name = k.to_string();
            assert_eq!(
                ToolKind::parse_with(&name, ToolKindGates::ALL_ON),
                Some(k.clone()),
                "{name} does not round-trip through serde"
            );
            // Display and the derived Serialize must agree, or the worker would be
            // sent a kind string the registration validator never saw.
            assert_eq!(
                serde_json::to_value(&k).unwrap(),
                serde_json::Value::String(name.clone()),
                "{name}: Display and Serialize disagree"
            );
        }
    }

    /// The kinds noetl/ai-meta#256 found in the live catalog must be rejected while
    /// their gates are closed. `provider` and `result_fetch` are not kinds at all;
    /// `agent` and `mcp` are gated kinds whose flags are off by default.
    #[test]
    fn the_kinds_found_in_the_live_catalog_are_rejected() {
        for bad in ["agent", "mcp", "provider", "result_fetch"] {
            assert!(
                ToolKind::parse_with(bad, ToolKindGates::OFF).is_none(),
                "{bad} must not parse with every gate off"
            );
        }
        for not_a_kind in ["provider", "result_fetch", "totally_bogus_kind"] {
            assert!(
                ToolKind::parse_with(not_a_kind, ToolKindGates::ALL_ON).is_none(),
                "{not_a_kind} is not a kind even with every gate open"
            );
        }
        // Positive control: the check is capable of accepting something.
        assert_eq!(
            ToolKind::parse_with("noop", ToolKindGates::OFF),
            Some(ToolKind::Noop)
        );
        assert_eq!(
            ToolKind::parse_with("task_sequence", ToolKindGates::OFF),
            Some(ToolKind::TaskSequence)
        );
    }

    /// Case and whitespace are NOT silently accepted — `Agent` is as invalid as
    /// `agent`, and normalising here would be a second interpretation of the
    /// author's input rather than a validation of it.
    #[test]
    fn parsing_is_exact_not_forgiving() {
        assert!(ToolKind::parse("HTTP").is_none());
        assert!(ToolKind::parse(" http").is_none());
        assert_eq!(ToolKind::parse("http"), Some(ToolKind::Http));
        assert!(ToolKind::parse_with("MCP", ToolKindGates::ALL_ON).is_none());
        assert!(ToolKind::parse_with("Agent", ToolKindGates::ALL_ON).is_none());
    }

    #[test]
    fn the_valid_set_names_real_kinds_and_hides_closed_gates() {
        let off = ToolKind::valid_set_with(ToolKindGates::OFF);
        assert!(off.contains("noop") && off.contains("task_sequence") && off.contains("wasm"));
        assert!(
            !off.split(", ").any(|k| k == "agent" || k == "mcp"),
            "gated-off kinds must not be advertised: {off}"
        );
        let on = ToolKind::valid_set_with(ToolKindGates::ALL_ON);
        assert!(on.split(", ").any(|k| k == "mcp"), "{on}");
        assert!(on.split(", ").any(|k| k == "agent"), "{on}");
    }

    const RETIRED: [&str; 6] = [
        "gateway",
        "gcs",
        "iterator",
        "playbooks",
        "secrets",
        "snowflake_transfer",
    ];

    /// Exactly the six kinds no worker registers a tool for are retired
    /// (product-fix plan #7). A seventh retired by accident would vanish from the schema.
    #[test]
    fn retirement_covers_exactly_the_six_kinds_without_a_worker_tool() {
        let mut retired: Vec<String> = ToolKind::ALL
            .iter()
            .filter(|k| k.is_retired())
            .map(|k| k.to_string())
            .collect();
        retired.sort();
        assert_eq!(retired, RETIRED);
        // Every hint that names a `kind:` names one this server admits.
        for k in ToolKind::ALL.iter().filter(|k| k.is_retired()) {
            let hint = k.retirement().unwrap();
            for part in hint.split("`kind: ").skip(1) {
                let named = part.split('`').next().unwrap();
                let live = ToolKind::parse_with(named, ToolKindGates::OFF)
                    .is_some_and(|t| !t.is_retired());
                assert!(live, "{k} hint names '{named}', which is not a live kind");
            }
        }
        // Retired kinds still decode: existing catalog entries keep parsing.
        for k in RETIRED {
            assert!(ToolKind::parse_with(k, ToolKindGates::OFF).is_some(), "{k}");
        }
    }

    #[test]
    fn the_valid_set_leaves_out_retired_kinds() {
        for gates in [ToolKindGates::OFF, ToolKindGates::ALL_ON] {
            let set = ToolKind::valid_set_with(gates);
            for k in RETIRED {
                assert!(!set.split(", ").any(|s| s == k), "{k} in {set}");
            }
            assert!(set.split(", ").any(|s| s == "playbook"), "{set}");
        }
    }

    #[test]
    fn the_admission_error_always_refuses_a_retired_kind_with_its_replacement() {
        let e = ToolKind::Iterator
            .admission_error("x", ToolKindGates::OFF)
            .expect("refused");
        assert_eq!(
            e,
            "step 'x' uses tool kind 'iterator', which no worker executes (retired); \
             use `loop:` on the step."
        );
        for k in ToolKind::ALL.iter().filter(|k| k.is_retired()) {
            for gates in [ToolKindGates::OFF, ToolKindGates::ALL_ON] {
                let e = k.admission_error("s", gates).expect("retired kind refused");
                assert!(e.contains(k.retirement().unwrap()), "{e}");
                assert!(!e.contains("accepts it"), "{e}");
            }
        }
        let gcs = ToolKind::Gcs
            .admission_error("s", ToolKindGates::OFF)
            .unwrap();
        assert!(
            gcs.contains("no worker implements it; no direct replacement"),
            "{gcs}"
        );
        // A live kind is admitted; a gated-off kind names its gate, not retirement.
        assert_eq!(
            ToolKind::Http.admission_error("s", ToolKindGates::OFF),
            None
        );
        let gated = ToolKind::Mcp
            .admission_error("s", ToolKindGates::OFF)
            .unwrap();
        assert!(gated.contains("NOETL_TOOL_KIND_MCP=true") && !gated.contains("retired"));
    }

    /// The two gates are independent: opening `mcp` must not open `agent`. This is
    /// load-bearing — `agent` has no executor in the worker yet, `mcp` does.
    #[test]
    fn the_gates_are_independent() {
        let mcp_only = ToolKindGates {
            mcp: true,
            agent: false,
        };
        assert_eq!(ToolKind::parse_with("mcp", mcp_only), Some(ToolKind::Mcp));
        assert!(ToolKind::parse_with("agent", mcp_only).is_none());
        let agent_only = ToolKindGates {
            mcp: false,
            agent: true,
        };
        assert_eq!(
            ToolKind::parse_with("agent", agent_only),
            Some(ToolKind::Agent)
        );
        assert!(ToolKind::parse_with("mcp", agent_only).is_none());
    }

    /// The wasm drive sandbox opens every gate; natively the gates come from `read()`.
    #[test]
    fn the_offserver_drive_sandbox_has_every_gate_open_and_native_reads_the_env() {
        // The wasm drive cannot read the environment, and only ever decodes a playbook the
        // server's gated execute-parse already admitted. Closing its gates broke the
        // Phase 2 kind e2e ("did not match any variant of untagged enum ToolDefinition").
        assert_eq!(
            ToolKindGates::for_target(true, || ToolKindGates::OFF),
            ToolKindGates::ALL_ON
        );
        assert_eq!(
            ToolKindGates::for_target(false, || ToolKindGates::OFF),
            ToolKindGates::OFF
        );
        let mcp_only = ToolKindGates {
            mcp: true,
            agent: false,
        };
        assert_eq!(ToolKindGates::for_target(false, || mcp_only), mcp_only);
    }

    /// House vocabulary, fail closed (noetl/server#473 F3; was strict `== "true"`).
    /// The exhaustive old-vs-new comparison lives in `crate::env_flag` tests.
    #[test]
    fn gates_read_the_house_vocabulary_fail_closed() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == k)
                    .map(|(_, v)| v.to_string())
            }
        };
        assert_eq!(ToolKindGates::from_lookup(env(&[])), ToolKindGates::OFF);
        assert_eq!(
            ToolKindGates::from_lookup(env(&[("NOETL_TOOL_KIND_MCP", "true")])),
            ToolKindGates {
                mcp: true,
                agent: false
            }
        );
        assert_eq!(
            ToolKindGates::from_lookup(env(&[("NOETL_TOOL_KIND_AGENT", "true")])),
            ToolKindGates {
                mcp: false,
                agent: true
            }
        );
        let both = |v: &'static str| -> &'static [(&'static str, &'static str)] {
            Box::leak(Box::new([
                ("NOETL_TOOL_KIND_MCP", v),
                ("NOETL_TOOL_KIND_AGENT", v),
            ]))
        };
        // Truthy spellings the strict read refused now arm (F3).
        for truthy in ["1", "yes", "TRUE", "True", " true", "true ", "on"] {
            assert_eq!(
                ToolKindGates::from_lookup(env(both(truthy))),
                ToolKindGates::ALL_ON,
                "{truthy:?} must arm both gates"
            );
        }
        // Falsy, unknown and empty stay closed.
        for not_true in ["", " ", "0", "false", "no", "off", "enabled", "y", "ｔｒｕｅ"] {
            assert_eq!(
                ToolKindGates::from_lookup(env(both(not_true))),
                ToolKindGates::OFF,
                "{not_true:?} must not arm a gate"
            );
        }
    }

    /// The gate decision names the flag, so an author who hits it at execute is told
    /// how to turn it on rather than only that it failed.
    #[test]
    fn a_closed_gate_names_its_flag() {
        let e = check_gate(ToolKind::Mcp, ToolKindGates::OFF).unwrap_err();
        assert!(
            e.contains("mcp") && e.contains("NOETL_TOOL_KIND_MCP"),
            "{e}"
        );
        let e = check_gate(ToolKind::Agent, ToolKindGates::OFF).unwrap_err();
        assert!(
            e.contains("agent") && e.contains("NOETL_TOOL_KIND_AGENT"),
            "{e}"
        );
        assert_eq!(
            check_gate(ToolKind::Http, ToolKindGates::OFF),
            Ok(ToolKind::Http)
        );
        assert_eq!(
            check_gate(ToolKind::Mcp, ToolKindGates::ALL_ON),
            Ok(ToolKind::Mcp)
        );
    }

    /// The execute-time path: with the process gates closed (the default — CI never
    /// sets the flags), an authored `kind: mcp` / `kind: agent` step must still FAIL the
    /// playbook parse, exactly as before this change. This is the property that keeps
    /// the old `kind: mcp` / `kind: agent` catalog rows #256 found from silently
    /// becoming executable when this server ships.
    #[test]
    fn with_gates_closed_an_authored_gated_kind_fails_the_playbook_parse() {
        if ToolKindGates::current() != ToolKindGates::OFF {
            eprintln!("skipping: NOETL_TOOL_KIND_* is set in this test environment");
            return;
        }
        for kind in ["mcp", "agent"] {
            let yaml = format!(
                "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata: {{ name: p, path: p }}\n\
                 workflow:\n  - step: start\n    tool:\n      kind: {kind}\n"
            );
            assert!(
                serde_yaml::from_str::<Playbook>(&yaml).is_err(),
                "kind: {kind} must not deserialize while its gate is closed"
            );
            let spec = serde_json::json!({ "kind": kind });
            assert!(
                serde_json::from_value::<ToolSpec>(spec).is_err(),
                "ToolSpec kind: {kind} must not deserialize while its gate is closed"
            );
        }
        // Positive control on the same path.
        let ok = serde_json::from_value::<ToolSpec>(serde_json::json!({ "kind": "noop" }));
        assert!(ok.is_ok(), "{ok:?}");
    }

    /// Commands and events are NOT gated: `ToolCall.kind` decodes the full vocabulary,
    /// so a command issued while a gate was open can still be read back after it is
    /// closed. The gate is an authoring gate only.
    #[test]
    fn tool_call_decodes_gated_kinds_regardless_of_gates() {
        let call: ToolCall =
            serde_json::from_value(serde_json::json!({ "kind": "mcp", "config": {} })).unwrap();
        assert_eq!(call.kind, ToolKind::Mcp);
        let call: ToolCall =
            serde_json::from_value(serde_json::json!({ "kind": "agent" })).unwrap();
        assert_eq!(call.kind, ToolKind::Agent);
    }

    /// Run `f` with this thread's gates overridden.
    fn with_gates<T>(g: ToolKindGates, f: impl FnOnce() -> T) -> T {
        let _scope = GateScope::enter(g);
        f()
    }

    /// With the `mcp` gate open, the MCP step shape used by the live ops agent
    /// (`ops/automation/agents/kubernetes/runtime.yaml`, step `call_mcp`) parses, and
    /// every MCP field reaches `extra` unchanged — that is what the worker's `McpTool`
    /// reads. `agent` stays rejected: the gates are independent on this path too.
    #[test]
    fn an_open_mcp_gate_accepts_the_live_mcp_step_shape() {
        let yaml = "apiVersion: noetl.io/v2\nkind: Playbook\n\
                    metadata: { name: kubernetes_runtime_agent, path: automation/agents/kubernetes/runtime }\n\
                    workflow:\n\
                    \x20 - step: call_mcp\n\
                    \x20   tool:\n\
                    \x20     kind: mcp\n\
                    \x20     server: kubernetes\n\
                    \x20     endpoint: http://kubernetes-mcp-server.mcp.svc.cluster.local:8080/mcp\n\
                    \x20     method: tools/call\n\
                    \x20     tool: pods_list\n\
                    \x20     arguments: {}\n";
        let mcp_only = ToolKindGates {
            mcp: true,
            agent: false,
        };
        let pb = with_gates(mcp_only, || serde_yaml::from_str::<Playbook>(yaml));
        let pb = pb.expect("kind: mcp must parse with its gate open");
        let ToolDefinition::Single(spec) = &pb.workflow[0].tool else {
            panic!("expected the mapping form");
        };
        assert_eq!(spec.kind, ToolKind::Mcp);
        // What the worker receives is the re-serialised spec: `method` rides ToolSpec's
        // own field (shared with `http`), the rest ride the flattened `extra`. Either
        // way every MCP field must arrive with its value intact.
        let wire = serde_json::to_value(spec).unwrap();
        assert_eq!(
            wire["kind"], "mcp",
            "the string the worker registry dispatches on"
        );
        assert_eq!(wire["method"], "tools/call");
        assert_eq!(wire["tool"], "pods_list");
        assert_eq!(wire["server"], "kubernetes");
        assert_eq!(
            wire["endpoint"],
            "http://kubernetes-mcp-server.mcp.svc.cluster.local:8080/mcp"
        );
        assert_eq!(wire["arguments"], serde_json::json!({}));

        let agent = with_gates(mcp_only, || {
            serde_json::from_value::<ToolSpec>(serde_json::json!({ "kind": "agent" }))
        });
        assert!(agent.is_err(), "opening mcp must not open agent");

        let both = with_gates(ToolKindGates::ALL_ON, || {
            serde_json::from_value::<ToolSpec>(serde_json::json!({
                "kind": "agent", "framework": "claude", "model": "claude-sonnet-5-5", "prompt": "hi"
            }))
        });
        assert_eq!(
            both.expect("agent parses with its gate open").kind,
            ToolKind::Agent
        );
    }
}

#[cfg(test)]
mod params_sequence_tests {
    use super::*;

    /// ⚠ RED-before-GREEN. `params` was `Option<HashMap<String, Value>>`, so a
    /// SEQUENCE of positional SQL parameters failed the untagged `ToolDefinition`
    /// enum outright:
    ///
    /// ```text
    /// workflow[0]: data did not match any variant of untagged enum ToolDefinition
    /// ```
    ///
    /// Measured 2026-10-07: that rejected **every one of the 53 registered
    /// `adiona/v1/*` playbooks** at `POST /api/execute`, with a 400 and no execution.
    /// They bind `$1` positionally, which is the whole point of a parameterised query.
    ///
    /// The worker has always wanted an array here: `noetl-tools`'
    /// `postgres.rs` declares `pub params: Vec<serde_json::Value>` and binds it
    /// positionally, and its own tests use `"params": [42]`; `duckdb.rs` uses
    /// `[1, "hello"]`. Only `http.rs` uses a map. So the server's map-only type
    /// contradicted the dispatcher for every SQL tool kind.
    ///
    /// This is the same defect `command` already had and was fixed for, with the same
    /// remedy and the same reasoning recorded above it: carry the raw `Value` so a
    /// sequence reaches the worker unchanged.
    #[test]
    fn a_sequence_of_positional_sql_params_parses() {
        let y = r#"
kind: postgres
auth: adiona_actor
params:
  - "{{ request | tojson | b64encode }}"
command: "SELECT $1::text"
"#;
        // Type-agnostic on purpose: this body compiles against the OLD map type too,
        // so the RED is a runtime parse failure rather than a compile error. A compile
        // error proves the test cannot pass; only a runtime failure proves the DEFECT.
        let parsed: Result<ToolDefinition, _> = serde_yaml::from_str(y);
        let t = parsed.expect("a params SEQUENCE must parse");
        let ToolDefinition::Single(spec) = t else {
            panic!("expected the Single variant")
        };
        let as_json = serde_json::to_value(spec.params.as_ref().expect("params present")).unwrap();
        assert!(
            as_json.is_array(),
            "a sequence must stay a sequence, got {as_json:?}"
        );
        assert_eq!(as_json.as_array().unwrap().len(), 1);
    }

    /// The map form must keep working — it is what `http` uses.
    #[test]
    fn a_map_of_http_params_still_parses() {
        let y = r#"
kind: http
params:
  offset: 10
  limit: 25
"#;
        let t: ToolDefinition = serde_yaml::from_str(y).expect("a params MAP must parse");
        let ToolDefinition::Single(spec) = t else {
            panic!("expected the Single variant")
        };
        let as_json = serde_json::to_value(spec.params.as_ref().expect("params present")).unwrap();
        assert!(
            as_json.is_object(),
            "a map must stay a map, got {as_json:?}"
        );
        assert_eq!(as_json.get("limit").and_then(|v| v.as_i64()), Some(25));
    }

    /// And a round trip must not reshape either form, because the worker reads what
    /// the server re-serialises.
    #[test]
    fn neither_form_is_reshaped_by_a_round_trip() {
        for y in [
            "kind: postgres\nparams:\n  - 42\n",
            "kind: http\nparams:\n  a: 1\n",
        ] {
            let t: ToolDefinition = serde_yaml::from_str(y).unwrap();
            let json = serde_json::to_string(&t).unwrap();
            let back: ToolDefinition = serde_json::from_str(&json).unwrap();
            let (ToolDefinition::Single(a), ToolDefinition::Single(b)) = (t, back) else {
                panic!("expected Single")
            };
            assert_eq!(a.params, b.params, "round trip changed params for {y:?}");
        }
    }
}
