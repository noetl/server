//! noetl/server#633: the compiled drive must finish a `loop:` over several
//! items (sequential and parallel), and must fan out a `loop:` on `start` the
//! way the server's `generate_initial_commands` does.
use noetl_playbook_wasm::{drive_trace_into, Outcome, Trace};
use serde_json::json;

const SEQ: &str = r#"apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: loop_noop, path: repro/loop_noop }
workload: { xs: [1, 2, 3] }
workflow:
  - step: start
    tool: { kind: noop }
    next: [ { step: each } ]
  - step: each
    loop: { in: "{{ workload.xs }}", iterator: x }
    tool: { kind: noop }
    next: [ { step: done } ]
  - step: done
    tool: { kind: noop }
"#;

const FIRST: &str = r#"apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: loop_first, path: repro/loop_first }
workload: { xs: [1, 2, 3] }
workflow:
  - step: start
    loop: { in: "{{ workload.xs }}", iterator: x }
    tool: { kind: noop }
"#;

const EMPTY_FIRST: &str = r#"apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: loop_empty_first, path: repro/loop_empty_first }
workload: { xs: [] }
workflow:
  - step: start
    loop: { in: "{{ workload.xs }}", iterator: x }
    tool: { kind: noop }
    next: [ { step: done } ]
  - step: done
    tool: { kind: noop }
"#;

const PARALLEL: &str = "iterator: x, spec: { mode: parallel } }";

fn run(yaml: &str) -> (Result<Outcome, String>, Vec<Trace>) {
    let c = noetl_orchestrate_core::catalog::compile_check(yaml).expect("the gate admits it");
    let pb = noetl_orchestrate_core::dsl::canonical_json(&c.value);
    let d = noetl_orchestrate_core::dsl::digest(&c.value);
    let mut trace = Vec::new();
    let r = drive_trace_into(&pb, &d, &json!({}), &mut trace);
    (r, trace)
}

fn steps(trace: &[Trace]) -> Vec<&str> {
    trace.iter().map(|t| t.step.as_str()).collect()
}

/// The `x` each command of `step` saw, in execution order.
fn xs(trace: &[Trace], step: &str) -> Vec<serde_json::Value> {
    trace
        .iter()
        .filter(|t| t.step == step)
        .map(|t| t.context.get("x").cloned().unwrap_or_default())
        .collect()
}

#[test]
fn a_sequential_loop_runs_every_item_then_the_next_step() {
    let (r, trace) = run(SEQ);
    let steps = steps(&trace);
    let out = r.unwrap_or_else(|e| panic!("{e}; commands run: {steps:?}"));
    assert_eq!(out.status, "COMPLETED");
    assert_eq!(steps, ["start", "each", "each", "each", "done"]);
    assert_eq!(xs(&trace, "each"), [json!(1), json!(2), json!(3)]);
}

#[test]
fn a_parallel_loop_runs_every_item_then_the_next_step() {
    let (r, trace) = run(&SEQ.replace("iterator: x }", PARALLEL));
    let steps = steps(&trace);
    let out = r.unwrap_or_else(|e| panic!("{e}; commands run: {steps:?}"));
    assert_eq!(out.status, "COMPLETED");
    assert_eq!(out.commands, 5);
    assert_eq!(steps.last(), Some(&"done"));
}

#[test]
fn a_looped_first_step_iterates() {
    let (r, trace) = run(FIRST);
    let out = r.unwrap_or_else(|e| panic!("{e}; commands run: {:?}", steps(&trace)));
    assert_eq!(out.status, "COMPLETED");
    assert_eq!(trace.len(), 3, "{trace:#?}");
    for (i, t) in trace.iter().enumerate() {
        assert_eq!(t.context.get("_index"), Some(&json!(i)), "{t:#?}");
        assert_eq!(t.context.get("_total"), Some(&json!(3)), "{t:#?}");
    }
    assert_eq!(xs(&trace, "start"), [json!(1), json!(2), json!(3)]);
}

#[test]
fn an_empty_looped_first_step_short_circuits_to_next() {
    let (r, trace) = run(EMPTY_FIRST);
    let steps = steps(&trace);
    let out = r.unwrap_or_else(|e| panic!("{e}; commands run: {steps:?}"));
    assert_eq!(out.status, "COMPLETED");
    assert_eq!(steps, ["done"]);
}

/// Iteration 0 of a looped `start` is built by the drive, the rest by the
/// core; both must render against the same canonical context.
#[test]
fn every_start_iteration_sees_the_same_metadata() {
    let (r, trace) = run(FIRST);
    r.unwrap_or_else(|e| panic!("{e}; commands run: {:?}", steps(&trace)));
    assert_eq!(trace.len(), 3, "{trace:#?}");
    for key in ["execution_id", "catalog_id", "path", "steps", "workload", "xs"] {
        for t in &trace {
            assert!(t.context.contains_key(key), "no '{key}' in {t:#?}");
        }
    }
    for key in ["execution_id", "catalog_id", "path", "workload"] {
        let first = trace[0].context.get(key);
        for t in &trace[1..] {
            assert_eq!(t.context.get(key), first, "'{key}' differs: {t:#?}");
        }
    }
}

#[test]
fn a_parallel_looped_first_step_iterates() {
    let (r, trace) = run(&FIRST.replace("iterator: x }", PARALLEL));
    let out = r.unwrap_or_else(|e| panic!("{e}; commands run: {:?}", steps(&trace)));
    assert_eq!(out.status, "COMPLETED");
    assert_eq!(xs(&trace, "start"), [json!(1), json!(2), json!(3)]);
}

const SKIP_INTO_JOIN: &str = r#"apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: skip_join, path: repro/skip_join }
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
    next: [ { step: c } ]
  - step: c
    tool: { kind: noop }
    next: [ { step: j } ]
  - step: j
    tool: { kind: noop }
"#;

/// The skip of `a` is recorded only in the `meta` of its event. A drive that
/// dropped it would stall, or run `j` before `c`.
#[test]
fn a_join_behind_a_skipped_step_waits_for_the_other_branch() {
    let (r, trace) = run(SKIP_INTO_JOIN);
    let steps = steps(&trace);
    let out = r.unwrap_or_else(|e| panic!("{e}; commands run: {steps:?}"));
    assert_eq!(out.status, "COMPLETED");
    assert_eq!(steps, ["start", "b", "c", "j"]);
}
