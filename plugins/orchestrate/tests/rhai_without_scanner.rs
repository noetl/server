//! This crate links noetl-orchestrate-core WITHOUT its `rhai-purity` feature
//! (no build-time scanner, no rhai), so the purity gate must refuse every
//! `kind: rhai` step, even an obviously pure one: a refusal is the safe
//! default. orchestrate-core's own tests always run with the feature (its
//! self dev-dependency), so this is where the no-feature path is observed.
//! Native only; does not need the built `.wasm`:
//! `cargo test --test rhai_without_scanner`.

use noetl_orchestrate_core::catalog::{compile_check, playbook_value, purity};

const PURE_RHAI: &str = concat!(
    "apiVersion: noetl.io/v2\nkind: Playbook\n",
    "metadata: { name: r, path: compiled/r }\n",
    "workflow:\n  - step: start\n    tool:\n      kind: rhai\n      code: '1 + 1'\n",
);

const REFUSAL: &str = "only accepted with noetl-orchestrate-core's `rhai-purity` feature";

#[test]
fn a_pure_rhai_step_is_refused_without_the_scanner() {
    let err = purity(&playbook_value(PURE_RHAI).unwrap()).unwrap_err();
    assert_eq!(err.step.as_deref(), Some("start"));
    assert!(err.why.contains(REFUSAL), "{err}");
    let err = compile_check(PURE_RHAI).unwrap_err();
    assert!(err.contains(REFUSAL), "{err}");
}

#[test]
fn noop_graphs_still_pass_without_the_scanner() {
    let yaml = PURE_RHAI.replace("kind: rhai\n      code: '1 + 1'", "kind: noop");
    purity(&playbook_value(&yaml).unwrap()).expect("noop is pure");
}
