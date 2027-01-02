//! A compiled playbook (noetl/ai-meta#548 Phase 3 prototype, RFC §7).
//!
//! The module carries one playbook, checked pure by `build.rs` at compile time,
//! and runs the orchestrate-core drive **to completion** in one call:
//!
//! 1. Evaluate.
//! 2. Execute every command in-module:
//!    - `noop`: its config is rendered against the command context, exactly
//!      as the worker's `NoopTool` does;
//!    - `rhai` (literal scripts only, checked by `catalog::purity`): run with
//!      noetl-rhai-pure's pure functions, over the scope a worker's rhai tool
//!      builds ([`rhai_scope_vars`]), result converted the same way.
//! 3. Append the `command.issued` / `call.done` / `command.completed` events the
//!    worker would have emitted, and loop.
//!
//! No imports, no clock (fixed event timestamps), no randomness, so the same
//! input always yields the same bytes.
//!
//! # ABI (the worker plug-in ABI, `worker/src/plugin.rs`)
//!
//! - `alloc(len) -> ptr`
//! - `run(ptr, len) -> (out_ptr << 32) | out_len`. Input is JSON
//!   `{"workload": {...}}` (or the workload object itself). Output is JSON
//!   [`Outcome`]. A drive error (a rhai error or rail, a stalled graph, ...)
//!   **traps** (`unreachable`): the worker ABI has no error channel and treats
//!   any returned bytes as success, so only a trap makes it a step failure.
//! - `last_error() -> packed ptr/len`: the message of the error that made the
//!   last `run` trap, e.g. `step 'x': Rhai error: ...` (empty if none). A host
//!   that keeps the instance after the trap can read the reason here.
//! - `digest() -> packed ptr/len`: the embedded playbook's `sha256:` digest,
//!   so a host can check a module against the catalog before running it.

use std::collections::{BTreeMap, HashMap};

use chrono::DateTime;
use noetl_orchestrate_core::commands::{Command, CommandBuilder, IteratorMetadata};
use noetl_orchestrate_core::event::Event;
use noetl_orchestrate_core::orchestrator::WorkflowOrchestrator;
use noetl_orchestrate_core::playbook::{LoopMode, Playbook};
use noetl_orchestrate_core::state::WorkflowState;
use noetl_orchestrate_core::template::TemplateRenderer;
use noetl_orchestrate_core::EngineMeta;
use serde::Serialize;
use serde_json::{json, Map, Value};

/// The playbook, sorted-key JSON, embedded by `build.rs`.
pub const PLAYBOOK_JSON: &str = include_str!(concat!(env!("OUT_DIR"), "/playbook.json"));
/// Its `sha256:` digest: the same value the catalog computes (`catalog::playbook_digest`).
pub const PLAYBOOK_DIGEST: &str = include_str!(concat!(env!("OUT_DIR"), "/digest.txt"));
/// Evaluate rounds before the module gives up. A host should still set fuel:
/// one round can be arbitrarily expensive.
pub const MAX_ROUNDS: usize = 10_000;

#[derive(Debug, Serialize, PartialEq)]
pub struct Outcome {
    pub status: String,
    pub digest: String,
    pub path: Option<String>,
    /// Each step's result, by step name (the last write wins for a looped step).
    pub steps: BTreeMap<String, Value>,
    /// The result of the last step that ran.
    pub result: Value,
    pub rounds: usize,
    pub commands: usize,
}

fn event(
    id: i64,
    event_type: &str,
    node: Option<String>,
    status: &str,
    context: Option<Value>,
    result: Option<Value>,
) -> Event {
    Event {
        event_id: id,
        execution_id: 1,
        catalog_id: 0,
        event_type: event_type.to_string(),
        node_name: node,
        status: status.to_string(),
        context,
        result,
        meta: None,
        // No clock in the module: event time is the event's ordinal.
        timestamp: DateTime::from_timestamp(id, 0).expect("small ordinal"),
        parent_execution_id: None,
        attempt: None,
    }
}

/// [`event`] for one command, with `meta.command_id` set the way the server
/// sets it, so `state::extract_command_id` finds it on every event (it reads
/// only `meta` and `result`, never `context`).
fn command_event(id: i64, event_type: &str, node: &str, status: &str, cid: &str, result: Option<Value>) -> Event {
    let mut e = event(id, event_type, Some(node.to_string()), status, Some(json!({ "command_id": cid })), result);
    e.meta = Some(json!({ "command_id": cid }));
    e
}

/// A unique id for the command whose `command.issued` is event `issued_id`, in
/// the server's shape (`src/handlers/execute.rs`): `<exec>:<step>:<event_id>`,
/// plus `:i<index>` for a loop iteration. orchestrate-core hands out the
/// placeholder id `0` for every command and the server replaces it; the drive
/// must too, or every loop iteration shares one id, `iterations_completed()`
/// (counted by distinct id) stays at 1 and the loop stalls (noetl/server#633).
fn command_id(c: &Command, issued_id: i64) -> String {
    match &c.iterator {
        Some(it) => format!("{COMPILED_EXECUTION_ID}:{}:{issued_id}:i{}", c.step_name, it.index),
        None => format!("{COMPILED_EXECUTION_ID}:{}:{issued_id}", c.step_name),
    }
}

/// One executed command, for parity tests: what a worker would have been
/// handed (the step, its tool kind and config, the command's render context),
/// and what this command returned. Entries are in execution order, one per
/// command, so a looped or revisited step has one entry per run.
#[derive(Debug, Clone, Serialize)]
pub struct Trace {
    pub step: String,
    pub kind: String,
    pub config: Value,
    pub context: HashMap<String, Value>,
    /// This command's result (`Some` once it succeeded; a failing command
    /// keeps `None` and is the last entry).
    pub result: Option<Value>,
}

/// Drive `playbook_json` to completion with `input` as the workload override.
pub fn drive(playbook_json: &str, digest: &str, input: &Value) -> Result<Outcome, String> {
    drive_inner(playbook_json, digest, input, None)
}

/// [`drive`], also returning every command it executed.
pub fn drive_traced(playbook_json: &str, digest: &str, input: &Value) -> Result<(Outcome, Vec<Trace>), String> {
    let mut trace = Vec::new();
    let out = drive_inner(playbook_json, digest, input, Some(&mut trace))?;
    Ok((out, trace))
}

/// [`drive`], appending every command it executed (or tried to) to `trace`,
/// which is kept when the drive fails: a failing command is its last entry.
pub fn drive_trace_into(playbook_json: &str, digest: &str, input: &Value, trace: &mut Vec<Trace>) -> Result<Outcome, String> {
    drive_inner(playbook_json, digest, input, Some(trace))
}

fn drive_inner(
    playbook_json: &str,
    digest: &str,
    input: &Value,
    trace: Option<&mut Vec<Trace>>,
) -> Result<Outcome, String> {
    let pb_value: Value = serde_json::from_str(playbook_json).map_err(|e| e.to_string())?;
    let playbook: Playbook =
        serde_json::from_value(pb_value).map_err(|e| format!("playbook: {e}"))?;

    let mut workload = match &playbook.workload {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    };
    let overrides = input.get("workload").unwrap_or(input);
    if let Value::Object(m) = overrides {
        for (k, v) in m {
            workload.insert(k.clone(), v.clone());
        }
    }
    let path = playbook.metadata.path.clone();

    let mut run = Run {
        events: vec![event(
            1,
            "playbook_started",
            None,
            "STARTED",
            Some(
                json!({ "workload": Value::Object(workload.clone()), "path": path, "catalog_id": "0", "execution_id": "1" }),
            ),
            None,
        )],
        next_id: 2,
        renderer: TemplateRenderer::new(),
        steps: BTreeMap::new(),
        last: Value::Null,
        commands: 0,
        trace,
    };
    let orch = WorkflowOrchestrator::new();
    let mut trigger: Option<String> = None;

    // A `loop:` on `start`. orchestrate-core's `dispatch_initial_steps` ignores
    // it (one plain command, no iterator variables), but the live server never
    // goes through that for `start`: `generate_initial_commands`
    // (`src/handlers/execute.rs`) fans the start step out itself. Mirror that
    // here, in the drive only (the shared core is unchanged): a `step.enter`
    // carrying `iterations_expected`, then iteration 0 (sequential) or every
    // iteration (parallel). The core's sequential next-dispatch and iterator
    // completion take it from there, as they do on the server (noetl/server#633).
    if let Some(start) = playbook.get_step("start") {
        if let Some(loop_cfg) = start.r#loop.as_ref() {
            // The context every later iteration gets from the core (workload
            // keys at the top level and under `workload`, `steps`, and the
            // execution metadata), built by the same `build_context`.
            let state = WorkflowState::from_events(&run.events)
                .ok_or("step 'start': no events to build a context from")?;
            let context: HashMap<String, Value> = match state.build_context() {
                Value::Object(m) => m.into_iter().collect(),
                _ => HashMap::new(),
            };
            // Like the server, `start`'s `loop.in` must render to a JSON array.
            let items = match run
                .renderer
                .render_to_value(loop_cfg.in_expr.as_deref().unwrap_or(""), &context)
                .map_err(|e| format!("step 'start': {e}"))?
            {
                Value::Array(a) => a,
                other => {
                    let type_name = match other {
                        Value::Null => "null",
                        Value::Bool(_) => "bool",
                        Value::Number(_) => "number",
                        Value::String(_) => "string",
                        _ => "object",
                    };
                    return Err(format!(
                        "start step loop.in must resolve to a JSON array, got: {type_name}"
                    ));
                }
            };
            let total = items.len();
            run.events.push(event(
                run.next_id,
                "step.enter",
                Some(start.step.clone()),
                "ENTERED",
                None,
                Some(json!({ "status": "ENTERED", "context": { "iterations_expected": total, "iterator_var": loop_cfg.iterator } })),
            ));
            run.next_id += 1;
            if total == 0 {
                // An empty iterable is valid: short-circuit it the way the
                // core does for a mid-workflow loop, with a synthetic
                // `step.exit` (result `[]`) so `next` still fires.
                run.events.push(event(
                    run.next_id,
                    "step.exit",
                    Some(start.step.clone()),
                    "COMPLETED",
                    None,
                    Some(Value::Array(vec![])),
                ));
                run.next_id += 1;
            }
            // Parallel: every item now. Sequential (the default): item 0 only.
            let dispatch = if loop_cfg.mode() == LoopMode::Parallel { total } else { 1 };
            let builder = CommandBuilder::new();
            for (index, item) in items.into_iter().take(dispatch).enumerate() {
                let iter_meta = IteratorMetadata {
                    parent_execution_id: COMPILED_EXECUTION_ID,
                    iterator_step: start.step.clone(),
                    item_var: loop_cfg.iterator.clone(),
                    item,
                    index,
                    total,
                };
                let c = builder
                    .build_iteration_command(0, COMPILED_EXECUTION_ID, 0, 0, start, &context, iter_meta)
                    .map_err(|e| e.to_string())?;
                run.execute(c)?;
            }
            trigger = Some(if total == 0 { "step.exit" } else { "command.completed" }.into());
        }
    }

    for round in 1..=MAX_ROUNDS {
        let r = orch
            .evaluate(&run.events, &playbook, trigger.as_deref())
            .map_err(|e| e.to_string())?;
        let emitted = r.events_to_emit.len();
        for e in r.events_to_emit {
            let mut ev = event(
                run.next_id,
                &e.event_type,
                e.node_name,
                &e.status,
                e.context,
                e.result,
            );
            // The fold reads the engine's routing records from `meta`, as on
            // the server.
            ev.meta = Some(EngineMeta::stored(e.meta.as_ref()));
            run.events.push(ev);
            trigger = Some(e.event_type);
            run.next_id += 1;
        }
        if r.should_complete {
            let status = r
                .completion_status
                .map(|c| {
                    serde_json::to_value(c)
                        .ok()
                        .and_then(|v| v.get("status").cloned())
                        .unwrap_or(json!("COMPLETED"))
                })
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_else(|| "COMPLETED".into());
            return Ok(Outcome {
                status,
                digest: digest.to_string(),
                path,
                steps: run.steps,
                result: run.last,
                rounds: round,
                commands: run.commands,
            });
        }
        if r.commands.is_empty() {
            if emitted == 0 {
                return Err(format!(
                    "stalled after {round} rounds: no commands, no events, not complete"
                ));
            }
            continue;
        }
        for c in r.commands {
            run.execute(c)?;
        }
        trigger = Some("command.completed".into());
    }
    Err(format!("did not complete within {MAX_ROUNDS} rounds"))
}

/// The drive's mutable state: the event log it feeds the orchestrator, and
/// what the commands it ran returned.
struct Run<'t> {
    events: Vec<Event>,
    next_id: i64,
    renderer: TemplateRenderer,
    steps: BTreeMap<String, Value>,
    last: Value,
    commands: usize,
    trace: Option<&'t mut Vec<Trace>>,
}

impl Run<'_> {
    /// Execute one command in-module and append the events a worker would
    /// have emitted for it.
    fn execute(&mut self, c: Command) -> Result<(), String> {
        self.commands += 1;
        let ctx: HashMap<String, Value> = c.context.clone().unwrap_or_default();
        let config = c.tool.config.clone().unwrap_or(Value::Null);
        if let Some(t) = self.trace.as_deref_mut() {
            t.push(Trace {
                step: c.step_name.clone(),
                kind: c.tool.kind.clone(),
                config: config.clone(),
                context: ctx.clone(),
                result: None,
            });
        }
        let data = match c.tool.kind.as_str() {
            "noop" => {
                let rendered = self
                    .renderer
                    .render_value(&config, &ctx)
                    .map_err(|e| format!("step '{}': {e}", c.step_name))?;
                rendered.get("result").cloned().unwrap_or_else(|| {
                    json!({ "status": "ok", "message": rendered.get("message").cloned().unwrap_or(json!("noop")) })
                })
            }
            "rhai" => run_rhai(&c.step_name, &c.tool.kind, &config, &ctx)?,
            // build.rs refused impure playbooks; anything else here is a drive bug.
            other => {
                return Err(format!(
                    "step '{}': tool kind '{other}' cannot run in a compiled playbook",
                    c.step_name
                ))
            }
        };
        // Not `c.command_id`: orchestrate-core leaves the placeholder 0 there.
        let id = self.next_id;
        let cid = command_id(&c, id);
        let node = c.step_name.as_str();
        let mut issued = command_event(id, "command.issued", node, "PENDING", &cid, None);
        // Like the server, keep the command's own metadata: it names the visit
        // the command belongs to.
        if let (Some(Value::Object(meta)), Some(Value::Object(extra))) = (issued.meta.as_mut(), c.metadata.as_ref()) {
            meta.extend(extra.clone());
        }
        self.events.push(issued);
        self.events.push(command_event(
            id + 1,
            "call.done",
            node,
            "COMPLETED",
            &cid,
            Some(json!({ "status": "COMPLETED", "context": { "command_id": cid, "result": { "status": "success", "context": { "data": data } } } })),
        ));
        self.events.push(command_event(
            id + 2,
            "command.completed",
            node,
            "COMPLETED",
            &cid,
            Some(json!({ "status": "success", "context": { "status": "success", "command_id": cid } })),
        ));
        self.next_id += 3;
        if let Some(t) = self.trace.as_deref_mut().and_then(|t| t.last_mut()) {
            t.result = Some(data.clone());
        }
        self.steps.insert(c.step_name.clone(), data.clone());
        self.last = data;
        Ok(())
    }
}

/// The variables a worker's rhai tool puts in a step's scope, before
/// `execution_id`/`step`/`server_url` (noetl/worker `executor/command.rs`):
/// the command's render context, then the `ctx` copy and `workload` fallback
/// (only when the context has no `ctx`), then `action` and `node_name`.
pub fn rhai_scope_vars(ctx: &HashMap<String, Value>, kind: &str, step: &str) -> HashMap<String, Value> {
    let mut vars = ctx.clone();
    if !vars.contains_key("ctx") {
        let flat = serde_json::to_value(&vars).unwrap_or(Value::Null);
        vars.insert("ctx".to_string(), flat.clone());
        vars.entry("workload".to_string()).or_insert(flat);
    }
    vars.entry("action".to_string()).or_insert_with(|| json!(kind));
    vars.entry("node_name".to_string()).or_insert_with(|| json!(step));
    vars
}

/// A compiled module has no execution id or server: the scope gets these.
pub const COMPILED_EXECUTION_ID: i64 = 1;
pub const COMPILED_SERVER_URL: &str = "";

/// Resource rails for the rhai engine a compiled playbook runs.
///
/// **A deliberate, documented divergence from the worker.** The worker's rhai
/// tool (noetl-tools `RhaiTool`) builds `Engine::new()` with NO limits, so there
/// is nothing to match. A compiled module must not run away on a script the
/// purity gate admits (`loop {}` and deep recursion are pure), so the module
/// sets generous rails, far above anything a real pure step does. The
/// consequence: a script over `max_operations` (10M) runs to completion on a
/// worker but FAILS the step when compiled (the module traps with "Rhai error:
/// Too many operations"); likewise past `max_call_levels` ("Stack overflow").
/// `tests/rhai_parity.rs`
/// (`scripts_past_the_ops_rail_run_on_the_worker_but_not_compiled`) pins this.
/// Recommended follow-up: a separate noetl/tools change that applies these same
/// limits in the worker's `RhaiTool`, so both sides agree (that test then flips
/// to expect both sides to fail).
///
/// Operation counts are deterministic: the same script and input fail at the
/// same operation on every host and build, unlike a wall-clock timeout, so the
/// module stays a pure function of its input. The operations, call-level and
/// expression-depth checks are O(1) per check.
///
/// **No size rails.** `max_string_size` / `max_array_size` / `max_map_size` are
/// deliberately NOT set. In rhai 1.26.1 (`eval/data_check.rs`), once any size
/// limit is set rhai re-measures the whole container after every mutating call
/// (`push`, `+=`, ...), so building an array element by element costs O(n²)
/// element visits; and the map cap is bypassed by `m[k] = v` growth (only the
/// stored value is checked). They cost legitimate scripts and do not protect.
/// Data size is bounded instead by the host: the worker plug-in host
/// (`worker/src/plugin.rs`) runs every module with wasmtime fuel (default
/// 10_000_000_000), a 30 s epoch timeout and a 1 GiB memory cap
/// (`NOETL_WASM_FUEL`, `NOETL_WASM_TIMEOUT_MS`, `NOETL_WASM_MAX_MEMORY_MB`).
/// A runaway `s += s` therefore traps the module (memory growth refused) instead
/// of failing with a rhai error; `tests/hot_reload.rs` pins that.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RhaiLimits {
    /// `Engine::set_max_operations`.
    pub max_operations: u64,
    /// `Engine::set_max_call_levels` (function-call depth).
    pub max_call_levels: usize,
    /// `Engine::set_max_expr_depths`: (global expressions, function bodies).
    pub max_expr_depths: (usize, usize),
}

impl RhaiLimits {
    /// The rails every compiled module uses.
    pub const DEFAULT: RhaiLimits = RhaiLimits {
        max_operations: 10_000_000,
        max_call_levels: 64,
        max_expr_depths: (64, 32),
    };

    /// Set these rails on `engine`.
    pub fn apply(&self, engine: &mut noetl_rhai_pure::rhai::Engine) {
        engine
            .set_max_operations(self.max_operations)
            .set_max_call_levels(self.max_call_levels)
            .set_max_expr_depths(self.max_expr_depths.0, self.max_expr_depths.1);
    }
}

impl Default for RhaiLimits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// The engine a compiled rhai step runs on: noetl-rhai-pure's pure engine
/// (the worker's pure functions) plus [`RhaiLimits::DEFAULT`].
pub fn compiled_engine() -> noetl_rhai_pure::rhai::Engine {
    let mut e = noetl_rhai_pure::pure_engine();
    RhaiLimits::DEFAULT.apply(&mut e);
    e
}

fn run_rhai(step: &str, kind: &str, config: &Value, ctx: &HashMap<String, Value>) -> Result<Value, String> {
    thread_local! {
        static ENGINE: noetl_rhai_pure::rhai::Engine = compiled_engine();
    }
    let RhaiConfig { code, args } = RhaiConfig::parse(config).map_err(|e| format!("step '{step}': {e}"))?;
    let vars = rhai_scope_vars(ctx, kind, step);
    let mut scope = noetl_rhai_pure::scope(&args, &vars, COMPILED_EXECUTION_ID, step, COMPILED_SERVER_URL);
    ENGINE
        .with(|e| noetl_rhai_pure::eval(e, &mut scope, &code))
        .map_err(|e| format!("step '{step}': {e}"))
}

/// The worker rhai tool's config (noetl-tools `RhaiConfig`), field for field,
/// read the way it reads it: `serde_json::from_value` of the whole config, so a
/// non-string arg fails here exactly as it fails on a worker
/// (`Invalid rhai config: invalid type: integer `0`, expected a string`). A
/// looped rhai step does not hit that: orchestrate-core's
/// `build_iteration_command` leaves a rhai command's authored `args` as they
/// are (no iterator item, `_index` or `_total`); those reach the script as
/// typed scope variables from the command context (`rhai_scope_vars`).
#[derive(serde::Deserialize)]
struct RhaiConfig {
    code: String,
    #[serde(default)]
    args: HashMap<String, String>,
}

impl RhaiConfig {
    fn parse(config: &Value) -> Result<RhaiConfig, String> {
        serde_json::from_value(config.clone()).map_err(|e| format!("Invalid rhai config: {e}"))
    }
}

/// The JSON round-trip the `run` export performs; native-callable for tests.
/// `Ok` is the serialized [`Outcome`]; `Err` is the drive error (e.g.
/// "step 'x': Rhai error: ..."), which the wasm `run` export turns into a trap.
pub fn try_run_bytes(input: &[u8]) -> Result<Vec<u8>, String> {
    try_run_playbook_bytes(PLAYBOOK_JSON, PLAYBOOK_DIGEST, input)
}

/// [`try_run_bytes`] for any playbook (canonical JSON), not just the embedded one.
pub fn try_run_playbook_bytes(playbook_json: &str, digest: &str, input: &[u8]) -> Result<Vec<u8>, String> {
    let input: Value = if input.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(input).unwrap_or(json!({}))
    };
    let out = drive(playbook_json, digest, &input)?;
    // Through `Value`: sorted keys, the module's output format.
    serde_json::to_value(out)
        .and_then(|v| serde_json::to_vec(&v))
        .map_err(|e| format!("unserialisable outcome: {e}"))
}

// The last `run` failure's message (empty after a successful `run`), for the
// `last_error` export.
#[cfg(target_arch = "wasm32")]
thread_local! {
    static LAST_ERROR: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(target_arch = "wasm32")]
fn pack(output: Vec<u8>) -> i64 {
    let out_ptr = output.as_ptr() as i64;
    let out_len = output.len() as i64;
    std::mem::forget(output);
    (out_ptr << 32) | out_len
}

#[cfg(target_arch = "wasm32")]
#[no_mangle]
pub extern "C" fn alloc(size: usize) -> *mut u8 {
    let mut buf = Vec::<u8>::with_capacity(size);
    let ptr = buf.as_mut_ptr();
    std::mem::forget(buf);
    ptr
}

#[cfg(target_arch = "wasm32")]
#[no_mangle]
pub extern "C" fn run(input_ptr: *const u8, input_len: usize) -> i64 {
    let input = if input_len == 0 {
        &[][..]
    } else {
        unsafe { std::slice::from_raw_parts(input_ptr, input_len) }
    };
    match try_run_bytes(input) {
        Ok(out) => {
            LAST_ERROR.with(|l| l.borrow_mut().clear());
            pack(out)
        }
        Err(e) => {
            LAST_ERROR.with(|l| *l.borrow_mut() = e.into_bytes());
            // The worker ABI has no error channel: only a trap is a failure.
            core::arch::wasm32::unreachable()
        }
    }
}

#[cfg(target_arch = "wasm32")]
#[no_mangle]
pub extern "C" fn digest() -> i64 {
    pack(PLAYBOOK_DIGEST.as_bytes().to_vec())
}

#[cfg(target_arch = "wasm32")]
#[no_mangle]
pub extern "C" fn last_error() -> i64 {
    pack(LAST_ERROR.with(|l| l.borrow().clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_embedded_digest_is_the_catalog_digest() {
        let yaml =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/examples/sum.yaml"))
                .unwrap();
        if std::env::var("NOETL_PBC_PLAYBOOK").is_err() {
            assert_eq!(
                PLAYBOOK_DIGEST,
                noetl_orchestrate_core::catalog::playbook_digest(&yaml).unwrap()
            );
        }
    }

    #[test]
    fn the_sum_playbook_runs_to_completion_natively() {
        let out = drive(PLAYBOOK_JSON, PLAYBOOK_DIGEST, &json!({})).unwrap();
        assert_eq!(out.status, "COMPLETED", "{out:?}");
        assert_eq!(out.steps["start"]["total"], json!(5), "{out:?}");
        assert_eq!(out.steps["scale"]["scaled"], json!(50), "{out:?}");
        assert_eq!(out.result["answer"], json!(50), "{out:?}");
        assert_eq!(out.commands, 3);
    }

    /// One trace entry per command, in order, each with its own result; a
    /// failing command is the last entry, with no result.
    #[test]
    fn the_trace_records_each_commands_result() {
        let (out, trace) = drive_traced(PLAYBOOK_JSON, PLAYBOOK_DIGEST, &json!({})).unwrap();
        assert_eq!(trace.len(), out.commands);
        for t in &trace {
            assert_eq!(t.result.as_ref(), Some(&out.steps[&t.step]), "{t:?}");
        }
        assert_eq!(trace.last().unwrap().result.as_ref(), Some(&out.result));
        let pb = r#"{"apiVersion":"noetl.io/v2","kind":"Playbook","metadata":{"name":"e","path":"e"},"workflow":[{"step":"start","tool":{"kind":"rhai","code":"throw \"no\""}}]}"#;
        let mut trace = Vec::new();
        drive_trace_into(pb, "sha256:x", &json!({}), &mut trace).unwrap_err();
        assert_eq!((trace.len(), trace[0].result.as_ref()), (1, None));
    }

    #[test]
    fn the_workload_override_flows_through_every_step() {
        let out = drive(
            PLAYBOOK_JSON,
            PLAYBOOK_DIGEST,
            &json!({"workload": {"a": 10, "b": 1}}),
        )
        .unwrap();
        assert_eq!(out.result["answer"], json!(110));
    }

    fn example(name: &str) -> (String, String) {
        let yaml = std::fs::read_to_string(format!("{}/examples/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap();
        let v = noetl_orchestrate_core::catalog::playbook_value(&yaml).unwrap();
        noetl_orchestrate_core::catalog::purity(&v).unwrap();
        (noetl_orchestrate_core::dsl::canonical_json(&v), noetl_orchestrate_core::dsl::digest(&v))
    }

    #[test]
    fn a_pure_rhai_playbook_runs_to_completion() {
        let (pb, d) = example("pure_rhai.yaml");
        let out = drive(&pb, &d, &json!({})).unwrap();
        assert_eq!(out.status, "COMPLETED", "{out:?}");
        let s = &out.steps["start"];
        assert_eq!(s["weather"], json!(true));
        assert_eq!(s["words"], json!(6));
        assert_eq!(s["from"], json!("start/rhai"));
        assert_eq!(s["echo"], json!({"a": [1, 2.5, null, true], "b": "x"}));
        assert_eq!(s["digest"].as_str().unwrap().len(), 64);
        let f = &out.result;
        assert_eq!(f["reply"], json!(["hello 0", "hello 1", "hello 2"]));
        assert_eq!(f["step"], json!("finish"));
        assert_eq!(f["id"], json!(COMPILED_EXECUTION_ID));
        assert_eq!(f["json"], json!(r#"{"messages":[{"content":"Is it snowing at the ranch?","role":"user"}],"model":"m"}"#));
        assert_eq!(out.commands, 3);
    }

    #[test]
    fn workload_text_stays_data_in_rhai() {
        let (pb, d) = example("pure_rhai.yaml");
        let out = drive(&pb, &d, &json!({"workload": {"message": "{{ 7*6 }} http_get(\"x\")"}})).unwrap();
        assert_eq!(out.steps["start"]["request"]["messages"][0]["content"], json!("{{ 7*6 }} http_get(\"x\")"));
    }

    #[test]
    fn impure_rhai_is_refused() {
        let yaml = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/examples/impure_rhai.yaml")).unwrap();
        let v = noetl_orchestrate_core::catalog::playbook_value(&yaml).unwrap();
        let e = noetl_orchestrate_core::catalog::purity(&v).unwrap_err();
        assert!(e.to_string().contains("http_get"), "{e}");
    }

    #[test]
    fn a_rhai_error_fails_the_drive() {
        let pb = r#"{"apiVersion":"noetl.io/v2","kind":"Playbook","metadata":{"name":"e","path":"e"},"workflow":[{"step":"start","tool":{"kind":"rhai","code":"throw \"no\""}}]}"#;
        let e = drive(pb, "sha256:x", &json!({})).unwrap_err();
        assert!(e.contains("step 'start'") && e.contains("Rhai error"), "{e}");
    }

    /// A one-step rhai playbook: (YAML for the gate, canonical JSON for drive).
    fn one_rhai_step(code: &str) -> (String, String) {
        let yaml = format!(
            "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata: {{ name: r, path: r }}\nworkflow:\n  - step: start\n    tool:\n      kind: rhai\n      code: {}\n",
            serde_json::to_string(code).unwrap()
        );
        let v = noetl_orchestrate_core::catalog::playbook_value(&yaml).unwrap();
        (yaml, noetl_orchestrate_core::dsl::canonical_json(&v))
    }

    /// The gate admits `code` (so only the rails stop it) and the drive fails
    /// with a rhai error containing every `needles` (any case), quickly.
    fn admitted_but_railed(code: &str, needles: &[&str]) -> std::time::Duration {
        let (yaml, pb) = one_rhai_step(code);
        noetl_orchestrate_core::catalog::compile_check(&yaml)
            .unwrap_or_else(|e| panic!("the gate must admit {code:?}: {e}"));
        let t = std::time::Instant::now();
        let e = drive(&pb, "sha256:x", &json!({})).unwrap_err();
        let took = t.elapsed();
        let lower = e.to_lowercase();
        assert!(e.contains("step 'start'") && e.contains("Rhai error"), "{code:?}: {e}");
        for n in needles {
            assert!(lower.contains(&n.to_lowercase()), "{code:?}: {e} (wanted {n:?})");
        }
        eprintln!("{code:?} -> {e} in {took:?}");
        took
    }

    #[test]
    fn an_endless_loop_hits_the_operations_rail() {
        let took = admitted_but_railed("loop {}", &["operations"]);
        assert!(took < std::time::Duration::from_secs(10), "loop {{}} took {took:?}");
    }

    #[test]
    fn deep_recursion_hits_the_call_level_rail() {
        // Debug-build rhai frames are large: give the recursion room so the
        // rail, not the native stack, is what stops it.
        std::thread::Builder::new()
            .stack_size(64 << 20)
            .spawn(|| admitted_but_railed("fn f(n) { f(n + 1) } f(0)", &["stack overflow"]))
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn the_rails_leave_a_normal_pure_script_alone() {
        let (yaml, pb) = one_rhai_step(
            "fn fib(n) { if n < 2 { n } else { fib(n - 1) + fib(n - 2) } } let a = []; for i in 0..1000 { a.push(i) } let s = \"ab\"; s.pad(10000, \"c\"); #{ fib: fib(15), n: a.len(), s: s.len() }",
        );
        noetl_orchestrate_core::catalog::compile_check(&yaml).unwrap();
        let out = drive(&pb, "sha256:x", &json!({})).unwrap();
        assert_eq!(out.result, json!({"fib": 610, "n": 1000, "s": 10000}), "{out:?}");
    }

    #[test]
    fn the_compiled_engine_carries_the_rails() {
        let e = compiled_engine();
        let l = RhaiLimits::DEFAULT;
        assert_eq!(e.max_operations(), l.max_operations);
        assert_eq!(e.max_call_levels(), l.max_call_levels);
        assert_eq!((e.max_expr_depth(), e.max_function_expr_depth()), l.max_expr_depths);
        // No size rails (see [`RhaiLimits`]): 0 is rhai's "unlimited".
        assert_eq!((e.max_string_size(), e.max_array_size(), e.max_map_size()), (0, 0, 0));
    }

    /// `args` are read as the worker reads them (`HashMap<String, String>`):
    /// strings work, missing means empty, anything else fails the step.
    #[test]
    fn rhai_args_are_read_like_the_worker() {
        let pb = |tool: Value| {
            json!({"apiVersion":"noetl.io/v2","kind":"Playbook","metadata":{"name":"a","path":"a"},
                   "workflow":[{"step":"start","tool":tool}]}).to_string()
        };
        let ok = drive(&pb(json!({"kind":"rhai","code":"g + \"!\"","args":{"g":"hi"}})), "sha256:x", &json!({})).unwrap();
        assert_eq!(ok.result, json!("hi!"));
        let none = drive(&pb(json!({"kind":"rhai","code":"let x = 1; x"})), "sha256:x", &json!({})).unwrap();
        assert_eq!(none.result, json!(1));
        for args in [json!({"n": 1}), json!({"b": true})] {
            let e = drive(&pb(json!({"kind":"rhai","code":"let x = 1; x","args":args})), "sha256:x", &json!({})).unwrap_err();
            assert!(e.starts_with("step 'start': Invalid rhai config: ") && e.contains("expected a string"), "{args}: {e}");
        }
        // Whatever the command builder hands the step (it may drop or keep an
        // odd `args`), the rule is the worker's: absent or string-valued map
        // runs, anything else is `Invalid rhai config`.
        for args in [json!(null), json!(["x"]), json!("s"), json!({"s": "t"})] {
            let mut trace = Vec::new();
            let r = drive_trace_into(&pb(json!({"kind":"rhai","code":"let x = 1; x","args":args})), "sha256:x", &json!({}), &mut trace);
            let seen = trace.last().unwrap().config.get("args").cloned();
            let strings = |m: &Map<String, Value>| m.values().all(Value::is_string);
            match seen {
                None => assert!(r.is_ok(), "{args} -> no args: {r:?}"),
                Some(Value::Object(ref m)) if strings(m) => assert!(r.is_ok(), "{args} -> {seen:?}: {r:?}"),
                _ => assert!(
                    r.as_ref().is_err_and(|e| e.starts_with("step 'start': Invalid rhai config: ")),
                    "{args} -> {seen:?}: {r:?}"
                ),
            }
        }
    }

    /// The purity gate (`orchestrate-core`'s `catalog::purity`) and the engine
    /// this module runs link ONE copy of `noetl-rhai-pure` (crates.io 0.1.1), so
    /// the host-only list the gate refuses is the list the engine must lack.
    /// Check that by asking the engine `run_rhai` actually uses
    /// ([`compiled_engine`]) what it has registered, not by calling each
    /// function (a call with the wrong arity or type fails whether or not the
    /// function exists, which proves nothing).
    #[test]
    fn the_compiled_engine_lacks_every_host_only_function() {
        let e = compiled_engine();
        let sigs = e.gen_fn_signatures(true);
        // A signature reads `[private ]name(arg: T, ...) -> R`: the name is the
        // last word before the first `(`.
        let registered = |name: &str| {
            sigs.iter().any(|sig| sig.split('(').next().and_then(|h| h.split_whitespace().last()) == Some(name))
        };
        // Two-sided: the probe sees functions that ARE registered (the pure ones,
        // and rhai's own `len`), so "absent" below is a real finding, not a blind spot.
        for present in ["parse_json", "to_json", "contains", "contains_any", "sha256_hex", "len"] {
            assert!(registered(present), "probe cannot see registered `{present}`");
        }
        // `timestamp` and `sleep` are NOT worker host functions: they are rhai's own
        // builtins (its time package and its core package), so the engine has them
        // on native builds (the wasm32 build also drops `timestamp`, `no_time`).
        // The compiled module has no imports, so neither can reach a clock or block
        // on wasm32; the build-time gate is what keeps them out of a playbook.
        const RHAI_BUILTINS: [&str; 2] = ["timestamp", "sleep"];
        for f in noetl_rhai_pure::HOST_ONLY_FUNCTIONS.iter().filter(|f| !RHAI_BUILTINS.contains(f)) {
            assert!(!registered(f), "host-only `{f}` is registered in the compiled engine");
        }
        for f in RHAI_BUILTINS {
            assert!(noetl_rhai_pure::scan(&format!("let x = 1;\n{f}(1)")).is_err(), "the purity scan must refuse rhai's own `{f}`");
        }
    }

    #[test]
    fn the_same_input_gives_the_same_bytes() {
        let a = try_run_bytes(br#"{"workload":{"a":7}}"#).unwrap();
        let b = try_run_bytes(br#"{"workload":{"a":7}}"#).unwrap();
        assert_eq!(a, b);
    }

    /// A drive error is an `Err` (the wasm `run` traps on it), never an `Ok`
    /// carrying `{"error": ...}` that a worker would report as success.
    #[test]
    fn a_failing_drive_is_an_err_not_output() {
        let (_, pb) = one_rhai_step("throw \"no\"");
        let e = try_run_playbook_bytes(&pb, "sha256:x", b"{}").unwrap_err();
        assert!(e.contains("step 'start'") && e.contains("Rhai error"), "{e}");
        let (_, ok) = one_rhai_step("40 + 2");
        let out: Value = serde_json::from_slice(&try_run_playbook_bytes(&ok, "sha256:x", b"{}").unwrap()).unwrap();
        assert_eq!(out["result"], json!(42), "{out}");
    }
}
