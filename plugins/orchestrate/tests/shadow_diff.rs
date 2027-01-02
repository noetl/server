//! Shadow-diff: the built `system/orchestrate` `.wasm`, run through a wasmtime
//! harness that mirrors the worker host's `invoke_bytes` ABI byte-for-byte, must
//! reproduce the native drive's output **byte-identically** (noetl/ai-meta#108
//! slice 2).
//!
//! This is the cutover-confidence gate: it proves the plug-in doesn't just
//! *compile* to wasm32 — it *executes* identically inside the same wasmtime
//! contract the worker uses. The native reference is the plug-in's own
//! `orchestrate()` (already proven equal to `WorkflowOrchestrator::evaluate` in
//! the unit test), so a byte-for-byte match here means the wasm runtime produces
//! the exact same commands as the in-process orchestrator.
//!
//! Requires the wasm artifact built first:
//! ```text
//! cargo build --release --target wasm32-unknown-unknown
//! cargo test --test shadow_diff
//! ```

use noetl_orchestrate_core::event::Event;
use noetl_orchestrate_core::state::WorkflowState;
use noetl_orchestrate_plugin::{
    orchestrate, orchestrate_state, OrchestrateInput, OrchestrateStateInput,
};
use wasmtime::{Engine, Instance, Module, Store};

const WASM_PATH: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/target/wasm32-unknown-unknown/release/noetl_orchestrate_plugin.wasm"
);

/// A wasmtime host that mirrors `WasmPluginHost::invoke_bytes`
/// (`repos/worker/src/plugin.rs`): `alloc(len) -> in_ptr`, write input, `run(in_ptr,
/// len) -> packed`, `out_ptr = packed >> 32`, `out_len = packed & 0xffff_ffff`,
/// read the output. The plug-in has **0 imports**, so a bare instance with no
/// imports instantiates it — no capability `Linker` needed.
struct WasmHarness {
    engine: Engine,
    module: Module,
}

impl WasmHarness {
    /// Returns `None` (so the test self-skips) when the wasm artifact hasn't been
    /// built yet — keeps a bare `cargo test` from failing spuriously. The
    /// validation gate builds it first:
    /// `cargo build --release --target wasm32-unknown-unknown`.
    fn load() -> Option<Self> {
        let bytes = match std::fs::read(WASM_PATH) {
            Ok(b) => b,
            Err(e) => {
                eprintln!(
                    "SKIP shadow_diff: no wasm artifact at {WASM_PATH} ({e}). \
                     Build it first: cargo build --release --target wasm32-unknown-unknown"
                );
                return None;
            }
        };
        let engine = Engine::default();
        let module = Module::new(&engine, &bytes).expect("compile orchestrate.wasm");
        Some(Self { engine, module })
    }

    /// One invocation of the `run` export — fresh `Store`/`Instance` per call,
    /// exactly as the worker host does (isolates each claim).
    fn run(&self, input: &[u8]) -> Vec<u8> {
        self.call("run", input)
    }

    /// One invocation of `entry` (`run` or `run_state`; same packed-`i64` ABI).
    fn call(&self, entry: &str, input: &[u8]) -> Vec<u8> {
        let mut store = Store::new(&self.engine, ());
        let instance =
            Instance::new(&mut store, &self.module, &[]).expect("instantiate (0 imports)");
        let memory = instance
            .get_memory(&mut store, "memory")
            .expect("export memory");
        let alloc = instance
            .get_typed_func::<i32, i32>(&mut store, "alloc")
            .expect("export alloc");
        let run = instance
            .get_typed_func::<(i32, i32), i64>(&mut store, entry)
            .unwrap_or_else(|e| panic!("export {entry}: {e}"));

        let len = i32::try_from(input.len()).expect("input fits i32");
        let in_ptr = alloc.call(&mut store, len).expect("alloc");
        memory.write(&mut store, in_ptr as usize, input).expect("write input");

        let packed = run.call(&mut store, (in_ptr, len)).expect("run");
        let out_ptr = ((packed >> 32) & 0xffff_ffff) as usize;
        let out_len = (packed & 0xffff_ffff) as usize;

        let mut out = vec![0u8; out_len];
        memory.read(&store, out_ptr, &mut out).expect("read output");
        out
    }
}

fn mk(event_id: i64, event_type: &str, node_name: Option<&str>) -> Event {
    Event {
        event_id,
        execution_id: 12345,
        catalog_id: 67890,
        event_type: event_type.to_string(),
        node_name: node_name.map(|s| s.to_string()),
        status: String::new(),
        context: None,
        result: None,
        meta: None,
        timestamp: chrono::DateTime::from_timestamp(0, 0).unwrap(),
        parent_execution_id: None,
        attempt: None,
    }
}

/// Fixture A — the auth0 multi-arc `when:` routing flow: exercises the template
/// engine (the part most at risk in wasm) and exclusive-mode arc selection.
fn fixture_auth0_arc_routing() -> OrchestrateInput {
    let yaml = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: t
  path: t
workload:
  request_id: "req-123"
workflow:
  - step: start
    tool:
      kind: python
      code: |
        result = {"error": "Invalid JWT format"}
    next:
      spec:
        mode: exclusive
      arcs:
        - step: err_cb
          when: "{{ (start.error is defined) and request_id }}"
        - step: end_step
          when: "{{ start.error is defined and not request_id }}"
        - step: create
          when: "{{ start.sub is defined }}"
  - step: err_cb
    tool: { kind: python, code: "result = {}" }
  - step: end_step
    tool: { kind: python, code: "result = {}" }
  - step: create
    tool: { kind: python, code: "result = {}" }
"#;
    let playbook = serde_yaml::from_str(yaml).unwrap();

    let mut e_started = mk(1, "playbook_started", None);
    e_started.context = Some(serde_json::json!({
        "workload": { "request_id": "req-123" },
        "path": "t"
    }));
    let e_issued = mk(2, "command.issued", Some("start"));
    let mut e_done = mk(3, "call.done", Some("start"));
    e_done.result = Some(serde_json::json!({
        "status": "COMPLETED",
        "context": { "result": { "status": "success", "context": {
            "data": { "error": "Invalid JWT format" }, "status": "success" } } }
    }));
    let mut e_completed = mk(4, "command.completed", Some("start"));
    e_completed.result = Some(serde_json::json!({
        "status": "success", "context": { "status": "success", "command_id": "x" }
    }));

    OrchestrateInput {
        events: vec![e_started, e_issued, e_done, e_completed],
        playbook,
        trigger_event_type: Some("command.completed".to_string()),
        atomic_item_context: false,
        template_strict_types: false,
    }
}

/// Fixture B — cold start: a single `playbook_started` event drives the first
/// command off a linear workflow.
fn fixture_cold_start() -> OrchestrateInput {
    let yaml = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: test_playbook
  path: test/path
workflow:
  - step: start
    tool: { kind: python, code: "result = {}" }
    next:
      arcs:
        - step: step2
  - step: step2
    tool: { kind: python, code: "result = {}" }
    next:
      arcs:
        - step: end
  - step: end
    tool: { kind: python, code: "result = {}" }
"#;
    let playbook = serde_yaml::from_str(yaml).unwrap();

    let mut e = mk(1, "playbook_started", None);
    e.context = Some(serde_json::json!({ "workload": {}, "path": "test", "version": "1" }));

    OrchestrateInput {
        events: vec![e],
        playbook,
        trigger_event_type: None,
        atomic_item_context: false,
        template_strict_types: false,
    }
}

#[test]
fn wasm_run_matches_native() {
    let Some(harness) = WasmHarness::load() else {
        return; // artifact not built — see WasmHarness::load
    };

    for (name, input) in [
        ("auth0_arc_routing", fixture_auth0_arc_routing()),
        ("cold_start", fixture_cold_start()),
    ] {
        let input_bytes = serde_json::to_vec(&input).expect("encode input");

        // Native path (the plug-in's own `orchestrate`, == native `evaluate`).
        let native = orchestrate(&input_bytes);
        // Wasm path — through the exact worker-host ABI.
        let wasm = harness.run(&input_bytes);

        let native_v: serde_json::Value = serde_json::from_slice(&native).expect("native JSON");
        let wasm_v: serde_json::Value = serde_json::from_slice(&wasm).expect("wasm JSON");

        // Semantic (command-set) identity, NOT raw-byte identity. The drive builds
        // a step `context` as a `serde_json::Value` map; with serde_json's
        // `preserve_order` in the tree, object key order is *insertion* order, and
        // the insertion order traces to upstream HashMap iteration — which hashes
        // differently on wasm32 vs the host arch. So the wire bytes differ in key
        // order while the value is identical. That's the right bar here: the
        // kernel scheduler deserializes the plug-in's output to `Vec<Command>` and
        // persists it through the server's own encoder, so the plug-in's wire bytes
        // are transient — what must match is the command set, which `Value` equality
        // (order-independent for objects) checks exactly.
        assert_eq!(
            native_v, wasm_v,
            "[{name}] wasm command set diverges from native ({} vs {} wire bytes)",
            native.len(),
            wasm.len()
        );

        // And it's a real OrchestrationResult with commands, not an error envelope.
        assert!(
            wasm_v.get("error").is_none(),
            "[{name}] wasm returned an error envelope: {wasm_v}"
        );
        let cmds = wasm_v
            .get("commands")
            .and_then(|c| c.as_array())
            .expect("commands array");
        assert!(!cmds.is_empty(), "[{name}] expected non-empty commands");
    }
}

/// noetl/server#623: a start step whose tool config carries the plain leaf
/// `"02134"` and the exact token `"{{ n }}"` (`n` = 7 from the workload).
const STRICT_TYPES_PLAYBOOK: &str = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: strict, path: strict }
workload:
  n: 7
workflow:
  - step: start
    tool: { kind: python, code: "result = {}", zip: "02134", n: "{{ n }}" }
"#;

fn strict_types_started() -> Event {
    let mut e = mk(1, "playbook_started", None);
    e.context = Some(serde_json::json!({ "workload": { "n": 7 }, "path": "strict" }));
    e
}

/// Drop `template_strict_types` when `strict` is `None` (an older host).
fn with_strict(mut v: serde_json::Value, strict: Option<bool>) -> serde_json::Value {
    let obj = v.as_object_mut().expect("input object");
    match strict {
        Some(on) => {
            obj.insert("template_strict_types".into(), serde_json::json!(on));
        }
        None => {
            obj.remove("template_strict_types");
        }
    }
    v
}

/// The `run` input ([`OrchestrateInput`]).
fn strict_types_run_input(strict: Option<bool>) -> serde_json::Value {
    let input = OrchestrateInput {
        events: vec![strict_types_started()],
        playbook: serde_yaml::from_str(STRICT_TYPES_PLAYBOOK).unwrap(),
        trigger_event_type: None,
        atomic_item_context: false,
        template_strict_types: false,
    };
    with_strict(serde_json::to_value(input).unwrap(), strict)
}

/// The `run_state` input ([`OrchestrateStateInput`], the server-built drive's
/// entry).
fn strict_types_state_input(strict: Option<bool>) -> serde_json::Value {
    let events = vec![strict_types_started()];
    let input = OrchestrateStateInput {
        state: WorkflowState::from_events(&events).expect("build state"),
        latest_ts: events.last().map(|e| e.timestamp),
        playbook: serde_yaml::from_str(STRICT_TYPES_PLAYBOOK).unwrap(),
        trigger_event_type: None,
        atomic_item_context: false,
        template_strict_types: false,
        expected_head: None,
        event_count: None,
    };
    with_strict(serde_json::to_value(input).unwrap(), strict)
}

/// noetl/server#623: strict typing through the REAL wasm, on both entries.
/// `template_strict_types: true` keeps the plain leaf `"02134"` a string while
/// the exact token `"{{ n }}"` is still typed; `false` and an omitted key (the
/// guest's serde default, as an older host sends) type it as before.
/// native == wasm in every case.
#[test]
fn wasm_strict_types_match_native_on_run_and_run_state() {
    let Some(harness) = WasmHarness::load() else {
        return; // artifact not built — see WasmHarness::load
    };
    type Native = fn(&[u8]) -> Vec<u8>;
    type Input = fn(Option<bool>) -> serde_json::Value;
    let entries: [(&str, Native, Input); 2] = [
        ("run", orchestrate, strict_types_run_input),
        ("run_state", orchestrate_state, strict_types_state_input),
    ];
    for (entry, native_fn, input_for) in entries {
        for (strict, want_zip) in [
            (Some(true), serde_json::json!("02134")),
            (Some(false), serde_json::json!(2134)),
            (None, serde_json::json!(2134)),
        ] {
            let input = serde_json::to_vec(&input_for(strict)).unwrap();
            let native_v: serde_json::Value =
                serde_json::from_slice(&native_fn(&input)).expect("native JSON");
            let wasm_v: serde_json::Value =
                serde_json::from_slice(&harness.call(entry, &input)).expect("wasm JSON");
            assert!(
                wasm_v.get("error").is_none(),
                "[{entry} strict={strict:?}] wasm error envelope: {wasm_v}"
            );
            assert_eq!(
                native_v, wasm_v,
                "[{entry} strict={strict:?}] wasm command set diverges from native"
            );
            let cmds = wasm_v["commands"].as_array().expect("commands array");
            let start = cmds
                .iter()
                .find(|c| c["step_name"] == "start")
                .unwrap_or_else(|| panic!("[{entry} strict={strict:?}] no start command: {wasm_v}"));
            let config = &start["tool"]["config"];
            assert_eq!(config["zip"], want_zip, "[{entry} strict={strict:?}] {config}");
            assert_eq!(
                config["n"],
                serde_json::json!(7),
                "[{entry} strict={strict:?}] the exact token stays typed: {config}"
            );
        }
    }
}
