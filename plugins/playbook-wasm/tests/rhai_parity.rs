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
/// compare it with the compiled step result.
pub fn assert_parity(playbook: &str, workload: Value) -> usize {
    let (pb, d) = compiled(playbook);
    let (out, trace) = drive_traced(&pb, &d, &json!({ "workload": workload })).unwrap();
    let tool = noetl_tools::tools::RhaiTool::new();
    let mut n = 0;
    for t in trace.iter().filter(|t| t.kind == "rhai") {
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
        let mine = &out.steps[&t.step];
        assert_eq!(
            serde_json::to_vec(&worker).unwrap(),
            serde_json::to_vec(mine).unwrap(),
            "step {}",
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
