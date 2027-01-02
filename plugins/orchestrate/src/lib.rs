//! The `system/orchestrate` WASM plug-in (noetl/ai-meta#108, step 2 of #107).
//!
//! Wraps the pure drive core (`noetl-orchestrate-core`) behind the worker
//! plug-in ABI. Input bytes are a JSON [`OrchestrateInput`] (the bounded event
//! slice + the playbook + the trigger event type); output bytes are the JSON
//! [`OrchestrationResult`](noetl_orchestrate_core::orchestrator::OrchestrationResult)
//! (or a JSON error envelope `{"error": "..."}`).
//!
//! The whole drive core — the condition evaluator and the minijinja template
//! engine included — is wasm-resident (noetl/ai-meta#109), so this plug-in
//! needs **no** host `render` callback: it computes the next commands entirely
//! in-guest and hands them back over the byte data-plane. That retires the main
//! feasibility risk #108 flagged ("does the template engine compile to wasm32,
//! or must the plug-in call back to a host capability?").
//!
//! Built explicitly for `wasm32-unknown-unknown`:
//! ```text
//! cargo build --release --target wasm32-unknown-unknown
//! ```

use noetl_orchestrate_core::event::Event;
use noetl_orchestrate_core::orchestrator::{OrchestrationResult, WorkflowOrchestrator};
use noetl_orchestrate_core::playbook::Playbook;
use noetl_orchestrate_core::state::WorkflowState;
use noetl_orchestrate_core::template::TemplateOptions;
use serde::{Deserialize, Serialize};

/// The plug-in's input contract — the drive read-set the scheduler hands in.
///
/// The host serializes this to JSON, copies it into the guest's linear memory,
/// and the guest deserializes it here. `Serialize` is derived so the kernel
/// scheduler (host side) can build the same shape it sends.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrchestrateInput {
    /// The bounded event slice for one execution, oldest-first (the same slice
    /// `trigger_orchestrator` loads: projection snapshot + events-since).
    pub events: Vec<Event>,
    /// The playbook (blueprint) for the execution, loaded from the catalog.
    pub playbook: Playbook,
    /// The event type that triggered this evaluation (`None` on a cold start).
    #[serde(default)]
    pub trigger_event_type: Option<String>,
    /// Narrow each worker-bound command context to the minimal working-item
    /// slice (RFC noetl/ai-meta#115 Phase 5).  `#[serde(default)]` keeps the
    /// wire shape back-compatible: an older host that omits the field drives
    /// with full-context dispatch exactly as before.
    #[serde(default)]
    pub atomic_item_context: bool,
    /// Type only exact-token leaves of tool configs and `set:` (the server's
    /// `NOETL_TEMPLATE_STRICT_TYPES`, noetl/server#623). The guest has no
    /// environment, so the host passes the value it read at startup.
    /// `#[serde(default)]`: an older host that omits it renders as before.
    /// Serialized only when `true`, so a default-mode input keeps its old
    /// wire shape (absent means off).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub template_strict_types: bool,
}

/// The plug-in's **state** input contract — an already-built `WorkflowState`
/// plus the playbook + trigger. This is what the in-server shadow uses: it hands
/// the plug-in the same incrementally-maintained `WorkflowState` the in-process
/// orchestrator drives, so the diff isolates the wasm runtime from any
/// event-slice / snapshot reconstruction (noetl/ai-meta#108 slice 4). The
/// kernel scheduler will later use the event-slice [`OrchestrateInput`] path.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrchestrateStateInput {
    /// The drive state (the projection-snapshot shape the server already
    /// serializes). The plug-in mutates its own deserialized copy.
    pub state: WorkflowState,
    /// The most recent event's timestamp (stamps a cursor-drain completion).
    #[serde(default)]
    pub latest_ts: Option<chrono::DateTime<chrono::Utc>>,
    pub playbook: Playbook,
    #[serde(default)]
    pub trigger_event_type: Option<String>,
    /// Narrow each worker-bound command context to the minimal working-item
    /// slice (RFC noetl/ai-meta#115 Phase 5).  Back-compatible default (false).
    #[serde(default)]
    pub atomic_item_context: bool,
    /// Exact-token-only typing (noetl/server#623); see
    /// [`OrchestrateInput::template_strict_types`]. Back-compatible default
    /// (false); serialized only when `true`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub template_strict_types: bool,
}

/// The drive for one input: atomic-item-context and template options as the
/// host sent them.
fn orchestrator_for(
    atomic_item_context: bool,
    template_strict_types: bool,
) -> WorkflowOrchestrator {
    WorkflowOrchestrator::with_options(
        atomic_item_context,
        TemplateOptions::default().with_strict_types(template_strict_types),
    )
}

/// The error envelope returned when evaluation fails, so the scheduler can tell
/// a real `OrchestrationResult` from a drive error without a side channel.
#[derive(Debug, Serialize, Deserialize)]
pub struct OrchestrateError {
    pub error: String,
}

/// The pure round-trip: decode input bytes → run the drive → encode output
/// bytes. Native-testable (the in-process half of the shadow-diff); the wasm
/// `run` export is a thin linear-memory wrapper over this.
pub fn orchestrate(input: &[u8]) -> Vec<u8> {
    match orchestrate_inner(input) {
        Ok(bytes) => bytes,
        Err(msg) => serde_json::to_vec(&OrchestrateError { error: msg }).unwrap_or_else(|_| {
            br#"{"error":"failed to serialize orchestrate error"}"#.to_vec()
        }),
    }
}

fn orchestrate_inner(input: &[u8]) -> Result<Vec<u8>, String> {
    let parsed: OrchestrateInput =
        serde_json::from_slice(input).map_err(|e| format!("decode OrchestrateInput: {e}"))?;
    reject_duplicate_keys(input, "OrchestrateInput")?;
    let orchestrator = orchestrator_for(parsed.atomic_item_context, parsed.template_strict_types);
    let result: OrchestrationResult = orchestrator
        .evaluate(
            &parsed.events,
            &parsed.playbook,
            parsed.trigger_event_type.as_deref(),
        )
        .map_err(|e| format!("evaluate: {e}"))?;
    serde_json::to_vec(&result).map_err(|e| format!("encode OrchestrationResult: {e}"))
}

/// State-input round-trip: decode an [`OrchestrateStateInput`] → run
/// `evaluate_state` on its (owned) state → encode the `OrchestrationResult`.
/// The in-server shadow's wasm entry point.
pub fn orchestrate_state(input: &[u8]) -> Vec<u8> {
    match orchestrate_state_inner(input) {
        Ok(bytes) => bytes,
        Err(msg) => serde_json::to_vec(&OrchestrateError { error: msg }).unwrap_or_else(|_| {
            br#"{"error":"failed to serialize orchestrate error"}"#.to_vec()
        }),
    }
}

fn orchestrate_state_inner(input: &[u8]) -> Result<Vec<u8>, String> {
    let mut parsed: OrchestrateStateInput =
        serde_json::from_slice(input).map_err(|e| format!("decode OrchestrateStateInput: {e}"))?;
    reject_duplicate_keys(input, "OrchestrateStateInput")?;
    let orchestrator = orchestrator_for(parsed.atomic_item_context, parsed.template_strict_types);
    let result: OrchestrationResult = orchestrator
        .evaluate_state(
            &mut parsed.state,
            parsed.latest_ts,
            &parsed.playbook,
            parsed.trigger_event_type.as_deref(),
        )
        .map_err(|e| format!("evaluate_state: {e}"))?;
    serde_json::to_vec(&result).map_err(|e| format!("encode OrchestrationResult: {e}"))
}

/// Refuse input whose JSON repeats a key in any object (noetl/server#619).
/// `serde_json` keeps the last copy, so a playbook with two `x` keys in an arc
/// `set` (or any other map) would drive differently from what the canonical
/// parser, which refuses duplicates, accepts. Runs after a successful decode so
/// malformed input keeps its established `decode ...` error.
fn reject_duplicate_keys(input: &[u8], what: &str) -> Result<(), String> {
    noetl_orchestrate_core::parse::check_json_duplicate_keys(input)
        .map_err(|e| format!("decode {what}: {}", e.message()))
}

// ---- wasm32 data-plane ABI -------------------------------------------------
// The host's contract (worker `WasmPluginHost::invoke_bytes`): the guest exports
// `memory` + `alloc(size) -> ptr` + `run(in_ptr, in_len) -> packed_i64` where
// `packed = (out_ptr << 32) | out_len`. `std` on wasm32-unknown-unknown brings a
// global allocator, so `Vec` backs both `alloc` and the output buffer; the host
// uses a fresh `Store` per invocation, so leaking within a call is discarded
// with the instance.

/// Data-plane ABI: hand back an isolated block in linear memory for the host to
/// write the input buffer into.
#[cfg(target_arch = "wasm32")]
#[no_mangle]
pub extern "C" fn alloc(size: usize) -> *mut u8 {
    let mut buf = Vec::<u8>::with_capacity(size);
    let ptr = buf.as_mut_ptr();
    std::mem::forget(buf);
    ptr
}

/// Entry point: read the input buffer the host copied into linear memory, run
/// the drive, write the output, and return `packed = (out_ptr << 32) | out_len`.
#[cfg(target_arch = "wasm32")]
#[no_mangle]
pub extern "C" fn run(input_ptr: *const u8, input_len: usize) -> i64 {
    let input = unsafe { std::slice::from_raw_parts(input_ptr, input_len) };
    let output = orchestrate(input);
    let out_ptr = output.as_ptr() as i64;
    let out_len = output.len() as i64;
    std::mem::forget(output);
    (out_ptr << 32) | out_len
}

/// State-input entry point (same packed-`i64` data-plane ABI as `run`) — the
/// in-server shadow invokes this with an [`OrchestrateStateInput`].
#[cfg(target_arch = "wasm32")]
#[no_mangle]
pub extern "C" fn run_state(input_ptr: *const u8, input_len: usize) -> i64 {
    let input = unsafe { std::slice::from_raw_parts(input_ptr, input_len) };
    let output = orchestrate_state(input);
    let out_ptr = output.as_ptr() as i64;
    let out_len = output.len() as i64;
    std::mem::forget(output);
    (out_ptr << 32) | out_len
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The miniature shadow-diff: the plug-in's JSON round-trip
    /// (`orchestrate(bytes)`) must reproduce the native `evaluate` byte-for-byte.
    /// Uses the auth0-arc-routing fixture from the core's own orchestrator tests
    /// (a real multi-arc `when:` flow that exercises the template engine).
    #[test]
    fn orchestrate_matches_native_evaluate() {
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
        let playbook = serde_yaml::from_str::<Playbook>(yaml).unwrap();

        let mk = |event_id: i64, event_type: &str, node_name: Option<&str>| Event {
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
        };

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

        let events = vec![e_started, e_issued, e_done, e_completed];
        let trigger = Some("command.completed".to_string());

        // Native drive — the reference half of the diff.
        let native = WorkflowOrchestrator::new()
            .evaluate(&events, &playbook, trigger.as_deref())
            .expect("native evaluate ok");

        // Plug-in path — JSON in, JSON out, through the same boundary the host uses.
        let input = OrchestrateInput {
            events,
            playbook,
            trigger_event_type: trigger,
            atomic_item_context: false,
            template_strict_types: false,
        };
        let input_bytes = serde_json::to_vec(&input).expect("encode input");
        let output_bytes = orchestrate(&input_bytes);
        let plugin: OrchestrationResult =
            serde_json::from_slice(&output_bytes).expect("decode OrchestrationResult (not an error envelope)");

        // Byte-identical command issuance — the cutover gate in miniature.
        assert_eq!(
            serde_json::to_value(&native.commands).unwrap(),
            serde_json::to_value(&plugin.commands).unwrap(),
            "plug-in commands diverge from native drive"
        );
        assert_eq!(native.should_complete, plugin.should_complete);
        assert_eq!(
            serde_json::to_value(&native.events_to_emit).unwrap(),
            serde_json::to_value(&plugin.events_to_emit).unwrap(),
            "plug-in events_to_emit diverge from native drive"
        );
        // The fixture routes start→err_cb (request_id set); the drive issues the
        // err_cb command, so the round-trip carries a real command set.
        let steps: Vec<&str> = plugin.commands.iter().map(|c| c.step_name.as_str()).collect();
        assert!(steps.contains(&"err_cb"), "expected err_cb command, got {steps:?}");
    }

    /// The engine's routing records travel in `events_to_emit[..].meta`: both
    /// entry points must hand them to the host as the native drive does.
    #[test]
    fn routing_records_cross_the_boundary() {
        let yaml = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: t, path: t }
workflow:
  - step: start
    tool: { kind: noop }
    next:
      spec: { mode: inclusive }
      arcs: [ { step: a }, { step: b } ]
  - step: a
    when: "{{ false }}"
    tool: { kind: noop }
    next: [ { step: j } ]
  - step: b
    tool: { kind: noop }
    next: [ { step: j } ]
  - step: j
    tool: { kind: noop }
"#;
        let playbook: Playbook = serde_yaml::from_str(yaml).unwrap();
        let events: Vec<Event> = ["playbook_started", "command.issued", "command.completed"]
            .iter()
            .zip(1..)
            .map(|(event_type, id)| {
                let command = (id > 1).then(|| serde_json::json!({ "command_id": "c1" }));
                serde_json::from_value(serde_json::json!({
                    "event_id": id, "execution_id": 1, "catalog_id": 2,
                    "event_type": event_type,
                    "node_name": command.as_ref().map(|_| "start"),
                    "status": "", "context": null, "result": null, "meta": command,
                    "timestamp": "1970-01-01T00:00:00Z",
                    "parent_execution_id": null, "attempt": null,
                }))
                .expect("event")
            })
            .collect();
        let trigger = Some("command.completed".to_string());
        let native = WorkflowOrchestrator::new()
            .evaluate(&events, &playbook, trigger.as_deref())
            .expect("native evaluate ok");
        let want = serde_json::to_value(&native.events_to_emit).unwrap();
        let skip = want.as_array().unwrap().iter().find(|e| e["event_type"] == "step.skipped");
        assert!(skip.expect("`a` is skipped")["meta"]["flow"]["seq"].is_u64());

        let state = serde_json::to_vec(&OrchestrateStateInput {
            state: WorkflowState::from_events(&events).expect("build state"),
            latest_ts: events.last().map(|e| e.timestamp),
            playbook: playbook.clone(),
            trigger_event_type: trigger.clone(),
            atomic_item_context: false,
            template_strict_types: false,
        })
        .unwrap();
        let log = serde_json::to_vec(&OrchestrateInput {
            events,
            playbook,
            trigger_event_type: trigger,
            atomic_item_context: false,
            template_strict_types: false,
        })
        .unwrap();
        for output in [orchestrate(&log), orchestrate_state(&state)] {
            let result: OrchestrationResult = serde_json::from_slice(&output).expect("a result");
            assert_eq!(serde_json::to_value(&result.events_to_emit).unwrap(), want);
        }
    }

    /// The **state** path (used by the in-server shadow): `orchestrate_state`
    /// reproduces native `evaluate_state` on the same `WorkflowState`.
    #[test]
    fn orchestrate_state_matches_native_evaluate_state() {
        let yaml = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: test, path: test }
workflow:
  - step: start
    tool: { kind: python, code: "result = {}" }
    next:
      arcs:
        - step: end
  - step: end
    tool: { kind: python, code: "result = {}" }
"#;
        let playbook: Playbook = serde_yaml::from_str(yaml).unwrap();
        let mut started = Event {
            event_id: 1,
            execution_id: 12345,
            catalog_id: 67890,
            event_type: "playbook_started".to_string(),
            node_name: None,
            status: String::new(),
            context: Some(serde_json::json!({ "workload": {}, "path": "test" })),
            result: None,
            meta: None,
            timestamp: chrono::DateTime::from_timestamp(0, 0).unwrap(),
            parent_execution_id: None,
            attempt: None,
        };
        started.event_id = 1;
        let events = vec![started];
        let state = WorkflowState::from_events(&events).expect("build state");
        let latest_ts = events.last().map(|e| e.timestamp);

        // Native evaluate_state on a clone (evaluate_state mutates its state).
        let native = WorkflowOrchestrator::new()
            .evaluate_state(&mut state.clone(), latest_ts, &playbook, None)
            .expect("native evaluate_state");

        // Plug-in state path — JSON in, JSON out.
        let input = OrchestrateStateInput {
            state,
            latest_ts,
            playbook,
            trigger_event_type: None,
            atomic_item_context: false,
            template_strict_types: false,
        };
        let out = orchestrate_state(&serde_json::to_vec(&input).unwrap());
        let plugin: OrchestrationResult =
            serde_json::from_slice(&out).expect("decode OrchestrationResult (not an error)");

        assert_eq!(
            serde_json::to_value(&native.commands).unwrap(),
            serde_json::to_value(&plugin.commands).unwrap(),
            "state-path commands diverge from native evaluate_state"
        );
        assert!(!plugin.commands.is_empty(), "expected a first command");
    }

    /// noetl/server#623: `template_strict_types` reaches the guest's drive (a
    /// plain `"02134"` tool-config leaf stays a string only when it is set), the
    /// guest agrees with the native drive in both modes, and an input from an
    /// older host (no field) decodes as off.
    #[test]
    fn template_strict_types_reaches_the_drive() {
        let yaml = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: test, path: test }
workflow:
  - step: start
    tool: { kind: python, code: "result = {}", zip: "02134" }
"#;
        let playbook: Playbook = serde_yaml::from_str(yaml).unwrap();
        let started = Event {
            event_id: 1,
            execution_id: 12345,
            catalog_id: 67890,
            event_type: "playbook_started".to_string(),
            node_name: None,
            status: String::new(),
            context: Some(serde_json::json!({ "workload": {}, "path": "test" })),
            result: None,
            meta: None,
            timestamp: chrono::DateTime::from_timestamp(0, 0).unwrap(),
            parent_execution_id: None,
            attempt: None,
        };
        let events = vec![started];
        let state = WorkflowState::from_events(&events).expect("build state");
        let latest_ts = events.last().map(|e| e.timestamp);

        let zip_of = |r: &OrchestrationResult| -> serde_json::Value {
            let c = r.commands.first().expect("a first command");
            c.tool.config.as_ref().expect("tool config")["zip"].clone()
        };
        for strict in [false, true] {
            let native = orchestrator_for(false, strict)
                .evaluate_state(&mut state.clone(), latest_ts, &playbook, None)
                .expect("native evaluate_state");
            let input = OrchestrateStateInput {
                state: state.clone(),
                latest_ts,
                playbook: playbook.clone(),
                trigger_event_type: None,
                atomic_item_context: false,
                template_strict_types: strict,
            };
            let out = orchestrate_state(&serde_json::to_vec(&input).unwrap());
            let plugin: OrchestrationResult =
                serde_json::from_slice(&out).expect("decode OrchestrationResult (not an error)");
            assert_eq!(
                serde_json::to_value(&native.commands).unwrap(),
                serde_json::to_value(&plugin.commands).unwrap(),
                "strict={strict}: guest diverges from the native drive"
            );
            let want = if strict {
                serde_json::json!("02134")
            } else {
                serde_json::json!(2134)
            };
            assert_eq!(zip_of(&plugin), want, "strict={strict}");
        }

        // An older host omits the field: it decodes as off.
        let mut old = serde_json::to_value(OrchestrateStateInput {
            state,
            latest_ts,
            playbook,
            trigger_event_type: None,
            atomic_item_context: false,
            template_strict_types: true,
        })
        .unwrap();
        old.as_object_mut().unwrap().remove("template_strict_types");
        let decoded: OrchestrateStateInput = serde_json::from_value(old.clone()).unwrap();
        assert!(!decoded.template_strict_types);
        let plugin: OrchestrationResult =
            serde_json::from_slice(&orchestrate_state(&serde_json::to_vec(&old).unwrap()))
                .expect("decode OrchestrationResult (not an error)");
        assert_eq!(zip_of(&plugin), serde_json::json!(2134));
        let old_events: OrchestrateInput = serde_json::from_value(serde_json::json!({
            "events": [], "playbook": decoded.playbook
        }))
        .unwrap();
        assert!(!old_events.template_strict_types);

        // Review r3 (Claude P3-5): serialized only when on, both structs.
        let off = serde_json::to_value(&old_events).unwrap();
        assert!(off.get("template_strict_types").is_none(), "{off}");
        let on = serde_json::to_value(OrchestrateInput {
            template_strict_types: true,
            ..old_events
        })
        .unwrap();
        assert_eq!(on["template_strict_types"], serde_json::json!(true));
        let off_state = serde_json::to_value(&decoded).unwrap();
        assert!(off_state.get("template_strict_types").is_none());
        let on_state = serde_json::to_value(OrchestrateStateInput {
            template_strict_types: true,
            ..decoded
        })
        .unwrap();
        assert_eq!(on_state["template_strict_types"], serde_json::json!(true));
    }

    /// A malformed input yields the error envelope, not a panic — the scheduler
    /// can always distinguish a drive failure from a result.
    #[test]
    fn malformed_input_returns_error_envelope() {
        let out = orchestrate(b"not json");
        let err: OrchestrateError = serde_json::from_slice(&out).expect("error envelope");
        assert!(err.error.contains("decode OrchestrateInput"), "{}", err.error);

        let out2 = orchestrate_state(b"not json");
        let err2: OrchestrateError = serde_json::from_slice(&out2).expect("error envelope");
        assert!(err2.error.contains("decode OrchestrateStateInput"), "{}", err2.error);
    }

    /// An `OrchestrateInput` (no events) around a playbook whose start step
    /// routes with `next`.
    fn input_with_next(next: &str) -> Vec<u8> {
        format!(
            r#"{{"events":[],"trigger_event_type":null,"playbook":{{"apiVersion":"noetl.io/v2","kind":"Playbook","metadata":{{"name":"t"}},"workflow":[{{"step":"start","tool":{{"kind":"noop"}},"next":{next}}},{{"step":"end","tool":{{"kind":"noop"}}}}]}}}}"#
        )
        .into_bytes()
    }

    fn error_of(out: &[u8]) -> Option<String> {
        serde_json::from_slice::<OrchestrateError>(out)
            .ok()
            .map(|e| e.error)
    }

    /// noetl/server#619: the JSON ABI refuses a duplicate key, as the
    /// canonical parser does, instead of driving with the last copy.
    #[test]
    fn duplicate_keys_in_input_return_error_envelope() {
        let ok = input_with_next(r#"{"arcs":[{"step":"end","set":{"x":1}}]}"#);
        // Valid input gets past decoding (an empty event slice may still be a
        // drive error, which is not what this test is about).
        if let Some(err) = error_of(&orchestrate(&ok)) {
            assert!(!err.starts_with("decode"), "valid input must decode: {err}");
        }

        for bad in [
            r#"{"arcs":[{"step":"end","set":{"x":1,"x":2}}]}"#,
            r#"{"arcs":[{"step":"end","when":"a","when":"b"}]}"#,
            r#"{"arcs":[],"arcs":[{"step":"end"}]}"#,
            r#"{"spec":{"mode":"exclusive"},"spec":{"mode":"inclusive"},"arcs":[{"step":"end"}]}"#,
            r#"[{"step":"end","args":{"x":1,"x":2}}]"#,
        ] {
            let err = error_of(&orchestrate(&input_with_next(bad)))
                .unwrap_or_else(|| panic!("{bad}: expected an error envelope"));
            assert!(err.starts_with("decode OrchestrateInput"), "{bad}: {err}");
        }
        let err = error_of(&orchestrate(&input_with_next(
            r#"{"arcs":[{"step":"end","set":{"x":1,"x":2}}]}"#,
        )))
        .unwrap();
        assert!(err.contains("duplicate key `x`"), "{err}");

        // The state entry point runs the same check: an otherwise valid
        // `OrchestrateStateInput` decodes, and the same text with a repeated
        // map key (which serde alone would accept, keeping the last copy) is
        // refused by the duplicate-key checker.
        let ok = state_input_with_set(r#"{"x":1}"#);
        if let Some(err) = error_of(&orchestrate_state(&ok)) {
            assert!(
                !err.starts_with("decode"),
                "valid state input must decode: {err}"
            );
        }
        let err = error_of(&orchestrate_state(&state_input_with_set(
            r#"{"x":1,"x":2}"#,
        )))
        .expect("expected an error envelope");
        assert!(err.starts_with("decode OrchestrateStateInput"), "{err}");
        assert!(err.contains("duplicate key `x`"), "{err}");
    }

    /// An `OrchestrateStateInput` (state after `playbook_started`) around a
    /// playbook whose start step routes to `end` with the given arc `set`.
    fn state_input_with_set(set: &str) -> Vec<u8> {
        let started = Event {
            event_id: 1,
            execution_id: 12345,
            catalog_id: 67890,
            event_type: "playbook_started".to_string(),
            node_name: None,
            status: String::new(),
            context: Some(serde_json::json!({ "workload": {}, "path": "t" })),
            result: None,
            meta: None,
            timestamp: chrono::DateTime::from_timestamp(0, 0).unwrap(),
            parent_execution_id: None,
            attempt: None,
        };
        let state = WorkflowState::from_events(&[started]).expect("build state");
        let state = serde_json::to_string(&state).expect("encode state");
        format!(
            r#"{{"state":{state},"latest_ts":null,"trigger_event_type":null,"playbook":{{"apiVersion":"noetl.io/v2","kind":"Playbook","metadata":{{"name":"t"}},"workflow":[{{"step":"start","tool":{{"kind":"noop"}},"next":{{"arcs":[{{"step":"end","set":{set}}}]}}}},{{"step":"end","tool":{{"kind":"noop"}}}}]}}}}"#
        )
        .into_bytes()
    }

    /// Non-finite floats cannot reach a `next` field over the JSON ABI.
    #[test]
    fn non_finite_next_floats_return_error_envelope() {
        for bad in [
            r#"{"arcs":[{"step":"end","set":{"x":NaN}}]}"#,
            r#"{"arcs":[{"step":"end","set":{"x":1e999}}]}"#,
            r#"[{"step":"end","args":{"x":-1e999}}]"#,
        ] {
            let err = error_of(&orchestrate(&input_with_next(bad)))
                .unwrap_or_else(|| panic!("{bad}: expected an error envelope"));
            assert!(err.starts_with("decode OrchestrateInput"), "{bad}: {err}");
        }
    }
}
