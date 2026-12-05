//! The published playbook JSON Schema must accept and refuse the same `next`
//! values as the parser (review r10).
//!
//! `NextSpec` has a hand-written `Deserialize` (shape dispatch, refusal of a
//! target-shaped map), while its schema is derived. The artifact freshness test
//! only proves the committed schema is what the types generate, not that the
//! generated schema describes what the decoder accepts. Here each value is run
//! through both the schema (draft 2020-12, via the `jsonschema` crate) and
//! `parse_playbook`, and the verdicts must agree. Every target names an
//! existing step and every `when` is a valid expression, so a parser rejection
//! is a shape rejection, which is what the schema covers.
#![cfg(feature = "json-schema")]

use noetl_orchestrate_core::dsl;
use noetl_orchestrate_core::parse::parse_playbook;
use noetl_orchestrate_core::playbook::ToolKindGates;

fn playbook_with_next(next: &str) -> String {
    format!(
        "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata:\n  name: parity\n\
         workflow:\n  - step: start\n    tool: {{ kind: noop }}\n    next: {next}\n\
         \x20 - step: end\n    tool: {{ kind: noop }}\n"
    )
}

fn validator() -> jsonschema::Validator {
    let schema = dsl::playbook_schema(ToolKindGates::OFF);
    jsonschema::draft202012::new(&schema).expect("the generated schema compiles")
}

/// (`next` value, whether the parser and the schema must both accept it).
const CASES: &[(&str, bool)] = &[
    // Accepted forms.
    ("end", true),
    ("null", true),
    ("[end]", true),
    ("[]", true),
    ("[{step: end}]", true),
    ("[{step: end, when: \"{{ true }}\", args: {a: 1}}]", true),
    ("{arcs: [{step: end}]}", true),
    ("{arcs: []}", true),
    ("{spec: {mode: inclusive}, arcs: [{step: end}]}", true),
    ("{spec: null, arcs: [{step: end}]}", true),
    (
        "{arcs: [{step: end, when: \"{{ true }}\", set: {x: 1}}]}",
        true,
    ),
    // A stray `step` beside `arcs` is an unknown key (a warning), not an error.
    ("{step: end, arcs: [{step: end}]}", true),
    // Unknown router keys only warn.
    ("{arcs: [{step: end}], ext: 1}", true),
    // A map without `step` is a router even without arcs (dispatches nothing).
    ("{}", true),
    ("{spec: {mode: exclusive}}", true),
    // Target-shaped maps: `step` and no `arcs`, with or without `spec` (r9, r10).
    ("{step: end}", false),
    ("{step: end, when: \"{{ true }}\"}", false),
    ("{step: end, args: {a: 1}}", false),
    ("{step: end, spec: {mode: exclusive}}", false),
    ("{step: end, spec: null}", false),
    ("{step: end, spec: {}}", false),
    // Malformed lists (r3): never a positional router.
    ("[{}, []]", false),
    ("[{}]", false),
    ("[1, 2]", false),
    ("[end, {step: end}]", false),
    ("[[end]]", false),
    // Malformed router members.
    ("{arcs: null}", false),
    ("{arcs: end}", false),
    ("{arcs: [[end]]}", false),
    ("{arcs: [end]}", false),
    ("{arcs: [{when: \"{{ true }}\"}]}", false),
    ("{spec: [exclusive], arcs: [{step: end}]}", false),
    ("{spec: exclusive, arcs: [{step: end}]}", false),
    // Wrong scalar types.
    ("1", false),
    ("true", false),
];

#[test]
fn schema_and_parser_agree_on_next_values() {
    let v = validator();
    let mut mismatches = Vec::new();
    for (next, expected) in CASES {
        let yaml = playbook_with_next(next);
        let parsed = parse_playbook(&yaml);
        let instance: serde_json::Value =
            serde_yaml::from_str(&yaml).unwrap_or_else(|e| panic!("{next}: not JSON-able: {e}"));
        let schema_ok = v.is_valid(&instance);
        let parser_ok = parsed.is_ok();
        if schema_ok != *expected || parser_ok != *expected {
            mismatches.push(format!(
                "next: {next}: expected {expected}, schema {schema_ok}, parser {parsed:?}"
            ));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

/// The router definition carries the keyword that encodes the r9/r10 rule, so
/// a schemars upgrade or a refactor that drops it fails here by name.
#[test]
fn router_schema_requires_arcs_when_step_is_present() {
    let schema = dsl::playbook_schema(ToolKindGates::OFF);
    assert_eq!(
        schema["$defs"]["NextRouter"]["dependentRequired"],
        serde_json::json!({"step": ["arcs"]}),
        "{:#}",
        schema["$defs"]["NextRouter"]
    );
}

/// Negative control: the validator really does evaluate `next` (a schema that
/// accepted everything would make the parity test vacuous).
#[test]
fn the_parity_check_can_fail() {
    let v = validator();
    let bad: serde_json::Value = serde_yaml::from_str(&playbook_with_next("1")).unwrap();
    assert!(!v.is_valid(&bad));
    let good: serde_json::Value = serde_yaml::from_str(&playbook_with_next("end")).unwrap();
    assert!(v.is_valid(&good));
}
