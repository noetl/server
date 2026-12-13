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

/// Drive a looped rhai playbook to completion and check every rhai command it
/// ran against the worker's real entry point ([`worker_execute`]), byte for
/// byte, per iteration. Returns the rhai commands, in execution order.
fn looped_rhai_matches_the_worker(path: &str) -> Vec<Trace> {
    let (pb, d) = compiled(path);
    let mut trace = Vec::new();
    let out = drive_trace_into(&pb, &d, &json!({}), &mut trace)
        .unwrap_or_else(|e| panic!("the module must run a looped rhai step: {e}\n{trace:#?}"));
    assert_eq!(out.status, "COMPLETED", "{out:?}");
    let rhai: Vec<Trace> = trace.into_iter().filter(|t| t.kind == "rhai").collect();
    for (i, t) in rhai.iter().enumerate() {
        let mine = t
            .result
            .as_ref()
            .unwrap_or_else(|| panic!("rhai command {i} (step {}) has no result", t.step));
        let worker = worker_execute(t)
            .unwrap_or_else(|e| panic!("worker, rhai command {i} (step {}): {e:?}", t.step))
            .data
            .unwrap_or_else(|| panic!("worker, rhai command {i} (step {}): no data", t.step));
        assert_eq!(
            serde_json::to_vec(&worker).unwrap(),
            serde_json::to_vec(mine).unwrap(),
            "rhai command {i}, step {}",
            t.step
        );
    }
    rhai
}

/// A rhai step under `loop:`. The iterator item, `_index` and `_total` reach
/// the script through the command context (typed rhai scope variables), not
/// `config.args`: orchestrate-core's `build_iteration_command` does not inject
/// them into a rhai command's args, because the worker's rhai tool reads
/// `args` as `HashMap<String, String>` and refused the numbers (`Invalid rhai
/// config`). So the loop runs on both sides, the authored args arrive
/// untouched, and the worker and the module agree on every iteration.
#[test]
fn a_looped_rhai_step_matches_the_worker() {
    let p = concat!(env!("CARGO_MANIFEST_DIR"), "/examples/loop/loop_rhai.yaml");
    let rhai = looped_rhai_matches_the_worker(p);
    assert_eq!(rhai.len(), 3, "{rhai:#?}");
    let cities = ["Mount Shasta", "Weed", "Dunsmuir"];
    let mut seen = Vec::new();
    for t in &rhai {
        assert_eq!(t.step, "greet");
        assert_eq!(t.config["args"], json!({"greeting": "hello"}), "authored args only");
        let r = t.result.as_ref().unwrap();
        assert!(r["index"].is_i64(), "index must be an integer: {r}");
        let index = r["index"].as_i64().unwrap();
        assert_eq!(json!(index), t.context["_index"], "{r}");
        let city = cities[index as usize];
        assert_eq!(r["line"], json!(format!("hello {city}")), "{r}");
        seen.push(index);
    }
    seen.sort();
    assert_eq!(seen, vec![0, 1, 2]);
    // The plain `RhaiTool::execute_script` path agrees too.
    assert_eq!(assert_parity(p, json!({})), 3);
}

/// Loop items of every JSON type except float (6 items: integer, string,
/// object, array, bool, null) reach the rhai scope with their own type
/// (rhai `type_of`), identically on the worker and in the module, and with no
/// `args` created on a rhai step that authored none.
#[test]
fn looped_rhai_items_of_every_type_match_the_worker() {
    let p = concat!(env!("CARGO_MANIFEST_DIR"), "/examples/loop/loop_rhai_typed.yaml");
    // Must match the playbook's `workload.items` (6 items). Floats are not
    // covered here on purpose: rendering the loop collection
    // `{{ workload.items }}` stringifies them (2.5 -> "2.5"), a separate
    // pre-existing behaviour.
    let items = [
        json!(42),
        json!("Weed"),
        json!({"city": "Dunsmuir", "elev": 2289}),
        json!([1, "two", null]),
        json!(true),
        Value::Null,
    ];
    let types = ["i64", "string", "map", "array", "bool", "()"];
    let rhai = looped_rhai_matches_the_worker(p);
    assert_eq!(rhai.len(), items.len(), "{rhai:#?}");
    let mut seen = Vec::new();
    for t in &rhai {
        assert_eq!(t.step, "echo");
        assert!(t.config.get("args").is_none(), "no args created: {}", t.config);
        let r = t.result.as_ref().unwrap();
        assert!(r["index"].is_i64() && r["total"].is_i64(), "{r}");
        let i = r["index"].as_i64().unwrap() as usize;
        assert_eq!(r["total"], json!(items.len()), "{r}");
        assert_eq!(r["item"], items[i], "{r}");
        assert_eq!(r["iter_item"], items[i], "{r}");
        assert_eq!(r["rhai_type"], json!(types[i]), "{r}");
        seen.push(i);
    }
    seen.sort();
    assert_eq!(seen, (0..items.len()).collect::<Vec<_>>());
    assert_eq!(assert_parity(p, json!({})), items.len());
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
