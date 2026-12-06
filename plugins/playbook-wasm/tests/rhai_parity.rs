//! Parity: every rhai command a compiled playbook runs gives byte-for-byte the
//! result the worker's rhai tool (noetl-tools RhaiTool, the code a worker pod
//! runs) gives for the same command, scope and metadata.
use noetl_playbook_wasm::{
    drive_trace_into, drive_traced, rhai_scope_vars, Trace, COMPILED_EXECUTION_ID, COMPILED_SERVER_URL,
};
use serde_json::{json, Value};
use std::collections::HashMap;

fn compiled(path: &str) -> (String, String) {
    let yaml = std::fs::read_to_string(path).unwrap();
    let v = noetl_orchestrate_core::catalog::playbook_value(&yaml).unwrap();
    noetl_orchestrate_core::catalog::purity(&v).unwrap();
    (
        noetl_orchestrate_core::dsl::canonical_json(&v),
        noetl_orchestrate_core::dsl::digest(&v),
    )
}

/// Run every rhai command of `playbook` (with `workload`) through RhaiTool and
/// compare it, byte for byte, with that same command's compiled result. Per
/// command, in execution order (`Trace::result`), not per step: a looped or
/// revisited step is checked on every run, not just its last.
pub fn assert_parity(playbook: &str, workload: Value) -> usize {
    let (pb, d) = compiled(playbook);
    let (_, trace) = drive_traced(&pb, &d, &json!({ "workload": workload })).unwrap();
    let tool = noetl_tools::tools::RhaiTool::new();
    let mut n = 0;
    for (i, t) in trace.iter().enumerate().filter(|(_, t)| t.kind == "rhai") {
        let code = t.config["code"].as_str().unwrap();
        let args: HashMap<String, String> = t
            .config
            .get("args")
            .and_then(Value::as_object)
            .map(|m| {
                m.iter()
                    .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string()))
                    .collect()
            })
            .unwrap_or_default();
        let mut ctx =
            noetl_tools::ExecutionContext::new(COMPILED_EXECUTION_ID, &t.step, COMPILED_SERVER_URL);
        ctx.variables = rhai_scope_vars(&t.context, &t.kind, &t.step);
        let worker = tool
            .execute_script(code, &args, &ctx)
            .unwrap()
            .data
            .unwrap();
        let mine = t
            .result
            .as_ref()
            .unwrap_or_else(|| panic!("command {i} (step {}) has no result", t.step));
        assert_eq!(
            serde_json::to_vec(&worker).unwrap(),
            serde_json::to_vec(mine).unwrap(),
            "command {i}, step {}",
            t.step
        );
        n += 1;
    }
    n
}

#[test]
fn pure_rhai_example_matches_the_worker() {
    let p = concat!(env!("CARGO_MANIFEST_DIR"), "/examples/pure_rhai.yaml");
    assert_eq!(assert_parity(p, json!({})), 2);
    assert_eq!(
        assert_parity(
            p,
            json!({"message": "Dinner nearby? {{ x }} `y` ${z}", "limit": 1})
        ),
        2
    );
}

/// Run one traced command through the worker's real entry point: the async
/// `Tool::execute` of noetl-tools `RhaiTool`, which renders the config and
/// deserializes it (`RhaiConfig`) before running the script.
fn worker_execute(t: &Trace) -> Result<noetl_tools::ToolResult, noetl_tools::ToolError> {
    use noetl_tools::Tool as _;
    let mut cfg = t.config.as_object().cloned().unwrap_or_default();
    cfg.insert("kind".into(), json!(t.kind));
    let config: noetl_tools::ToolConfig = serde_json::from_value(Value::Object(cfg)).unwrap();
    let mut ctx = noetl_tools::ExecutionContext::new(COMPILED_EXECUTION_ID, &t.step, COMPILED_SERVER_URL);
    ctx.variables = rhai_scope_vars(&t.context, &t.kind, &t.step);
    let tool = noetl_tools::tools::RhaiTool::new();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(tool.execute(&config, &ctx))
}

/// A rhai step under `loop:`. The drive puts the iterator item, `_index` and
/// `_total` into the command's `config.args`; `_index`/`_total` are numbers,
/// and the worker's rhai tool takes `args` as `HashMap<String, String>`, so
/// the worker refuses the first iteration with `Invalid rhai config`. The
/// compiled module must fail it the same way (it used to stringify the args
/// and succeed). Pinned on both sides: if either changes, this fails.
#[test]
fn a_looped_rhai_step_fails_like_the_worker() {
    let (pb, d) = compiled(concat!(env!("CARGO_MANIFEST_DIR"), "/examples/loop/loop_rhai.yaml"));
    let mut trace = Vec::new();
    let module = drive_trace_into(&pb, &d, &json!({}), &mut trace);
    let rhai: Vec<&Trace> = trace.iter().filter(|t| t.kind == "rhai").collect();
    // Exactly the commands both sides were handed. The drive stops at the
    // first failure, so this is iteration 0.
    assert_eq!(rhai.len(), 1, "{trace:#?}");
    let t = rhai[0];
    assert_eq!(t.step, "greet");
    assert_eq!(
        t.config["args"],
        json!({"_index": 0, "_total": 3, "city": "Mount Shasta", "greeting": "hello"}),
        "what a looped rhai step's args are"
    );
    let module_err = module.expect_err("the module must fail a looped rhai step, as the worker does");
    match worker_execute(t) {
        Err(noetl_tools::ToolError::Configuration(msg)) => {
            assert!(msg.starts_with("Invalid rhai config: "), "{msg}");
            assert!(msg.contains("expected a string"), "{msg}");
            assert_eq!(module_err, format!("step 'greet': {msg}"), "same error text on both sides");
            eprintln!("looped rhai step, worker and module: {msg}");
        }
        other => panic!("worker: expected ToolError::Configuration, got {other:?}"),
    }
}

/// Measured loop bounds for `let i = 0; while i < N { i += 1 } i` against
/// `RhaiLimits::DEFAULT.max_operations` (10_000_000, ~6 operations per
/// iteration): N = 1_666_665 is the largest that runs compiled, 1_666_666 the
/// first that fails.
const OPS_UNDER: u64 = 1_500_000;
const OPS_OVER: u64 = 1_700_000;

/// The pinned divergence (see `RhaiLimits`): the worker's RhaiTool has no rhai
/// limits, the compiled engine has a 10M operations rail. A script just over
/// the rail completes on the worker but fails the compiled step; comfortably
/// under it, both sides give byte-identical results.
///
/// WHEN noetl/tools ADOPTS THE SAME LIMITS in RhaiTool, update this test to
/// expect BOTH sides to fail the over-the-rail script.
#[test]
fn scripts_past_the_ops_rail_run_on_the_worker_but_not_compiled() {
    let code = |n: u64| format!("let i = 0; while i < {n} {{ i += 1 }} i");
    let playbook = |n: u64| {
        json!({"apiVersion":"noetl.io/v2","kind":"Playbook","metadata":{"name":"ops","path":"ops"},
               "workflow":[{"step":"start","tool":{"kind":"rhai","code":code(n)}}]})
        .to_string()
    };
    let worker = |n: u64| {
        let ctx = noetl_tools::ExecutionContext::new(COMPILED_EXECUTION_ID, "start", COMPILED_SERVER_URL);
        noetl_tools::tools::RhaiTool::new()
            .execute_script(&code(n), &HashMap::new(), &ctx)
            .map(|r| r.data.unwrap())
    };

    // Over the rail: the worker runs it to completion, the compiled drive fails.
    let w = worker(OPS_OVER).unwrap_or_else(|e| panic!("worker must run N={OPS_OVER}: {e:?}"));
    assert_eq!(w, json!(OPS_OVER));
    let e = noetl_playbook_wasm::drive(&playbook(OPS_OVER), "sha256:x", &json!({}))
        .expect_err("the compiled step must fail past the operations rail");
    assert!(e.starts_with("step 'start': Rhai error: ") && e.contains("Too many operations"), "{e}");
    eprintln!("N={OPS_OVER}: worker Ok({w}), compiled Err({e})");

    // Under the rail: byte-identical on both sides.
    let (out, trace) = drive_traced(&playbook(OPS_UNDER), "sha256:x", &json!({})).unwrap();
    let w = worker(OPS_UNDER).unwrap();
    assert_eq!(serde_json::to_vec(&w).unwrap(), serde_json::to_vec(&out.result).unwrap());
    assert_eq!(out.result, json!(OPS_UNDER));
    assert_eq!(trace.len(), 1);
}

/// Extra playbooks to check (e.g. a site's compiled playbooks):
/// NOETL_PBC_PARITY="a.yaml=workload.json;b.yaml=w2.json".
#[test]
fn listed_playbooks_match_the_worker() {
    let Ok(list) = std::env::var("NOETL_PBC_PARITY") else {
        return;
    };
    for item in list.split(';').filter(|s| !s.is_empty()) {
        let (pb, wl) = item.split_once('=').unwrap_or((item, ""));
        let workload: Value = if wl.is_empty() {
            json!({})
        } else {
            serde_json::from_str(&std::fs::read_to_string(wl).unwrap()).unwrap()
        };
        let n = assert_parity(pb, workload);
        eprintln!("parity ok: {pb} ({n} rhai steps)");
    }
}
