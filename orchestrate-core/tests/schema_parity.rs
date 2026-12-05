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

/// A playbook whose steps include names spelled like scalars (`"123"`,
/// `"true"`, `"1.5"`, `"null"`), so a target naming one of them is never
/// refused as an unknown step: a refusal here is a type refusal.
fn playbook_with_scalar_named_steps(next: &str) -> String {
    let mut y = playbook_with_next(next);
    for name in ["123", "true", "1.5", "null"] {
        y.push_str(&format!(
            "  - step: \"{name}\"\n    tool: {{ kind: noop }}\n"
        ));
    }
    y
}

/// Review r16: `step`, `when` and `mode` in list targets, router arcs and the
/// router spec must be real strings. serde_yaml's string deserializer reads any
/// scalar as text, so the streaming decoder accepted `when: false` as
/// `"false"`, `step: true` as `"true"`, `mode: 1` as `"1"`, while `main`, JSON
/// and the schema refuse them. A quoted or `!!str` scalar is a string; a null
/// `when`/`mode` is absent (as on `main` and in the schema). Each value goes
/// through the schema, `parse_playbook` (YAML), a direct YAML `NextSpec`
/// decode, and a direct JSON `NextSpec` decode of the same value; all four
/// verdicts must match.
const MEMBER_SCALAR_CASES: &[(&str, bool)] = &[
    // Strings, including scalar-looking ones that are quoted or `!!str`.
    ("[{step: \"123\"}]", true),
    ("[{step: !!str 123}]", true),
    ("[{step: \"true\"}]", true),
    ("[{step: \"null\"}]", true),
    ("[{step: end, when: \"false\"}]", true),
    ("[{step: end, when: !!str false}]", true),
    ("{arcs: [{step: \"1.5\"}]}", true),
    ("{arcs: [{step: end, when: \"1\"}]}", true),
    ("{spec: {mode: \"inclusive\"}, arcs: [{step: end}]}", true),
    ("{spec: {mode: !!str exclusive}, arcs: [{step: end}]}", true),
    // A null optional member is absent.
    ("[{step: end, when: null}]", true),
    ("{arcs: [{step: end, when: ~}]}", true),
    ("{spec: {mode: null}, arcs: [{step: end}]}", true),
    // List targets: boolean, numeric, null `step`; boolean, numeric `when`.
    ("[{step: true}]", false),
    ("[{step: 123}]", false),
    ("[{step: 1.5}]", false),
    ("[{step: null}]", false),
    ("[{step: end, when: false}]", false),
    ("[{step: end, when: 1}]", false),
    ("[{step: end, when: 1.5}]", false),
    // Router arcs.
    ("{arcs: [{step: true}]}", false),
    ("{arcs: [{step: 123}]}", false),
    ("{arcs: [{step: 1.5}]}", false),
    ("{arcs: [{step: null}]}", false),
    ("{arcs: [{step: end, when: true}]}", false),
    ("{arcs: [{step: end, when: 0}]}", false),
    ("{arcs: [{step: end, when: 1.5}]}", false),
    // Router spec.
    ("{spec: {mode: true}, arcs: [{step: end}]}", false),
    ("{spec: {mode: 1}, arcs: [{step: end}]}", false),
    ("{spec: {mode: 1.5}, arcs: [{step: end}]}", false),
];

#[test]
fn schema_and_parser_agree_on_next_member_scalar_types() {
    use noetl_orchestrate_core::playbook::NextSpec;
    let v = validator();
    let mut mismatches = Vec::new();
    for (next, expected) in MEMBER_SCALAR_CASES {
        let yaml = playbook_with_scalar_named_steps(next);
        let instance: serde_json::Value =
            serde_yaml::from_str(&yaml).unwrap_or_else(|e| panic!("{next}: not JSON-able: {e}"));
        let next_json: serde_json::Value = serde_yaml::from_str(next).unwrap();
        let verdicts = [
            ("schema", v.is_valid(&instance)),
            ("parse_playbook", parse_playbook(&yaml).is_ok()),
            (
                "yaml NextSpec",
                serde_yaml::from_str::<NextSpec>(next).is_ok(),
            ),
            (
                "json NextSpec",
                serde_json::from_str::<NextSpec>(&next_json.to_string()).is_ok(),
            ),
        ];
        for (who, ok) in verdicts {
            if ok != *expected {
                mismatches.push(format!("next: {next}: expected {expected}, {who} {ok}"));
            }
        }
        // A refusal by the parser is a parse (type) error, never a semantic one.
        if !expected {
            match parse_playbook(&yaml) {
                Err(noetl_orchestrate_core::parse::ParseError::Parse(_)) => {}
                other => mismatches.push(format!("next: {next}: not a parse error: {other:?}")),
            }
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

/// A cursor loop with one numeric `loop.spec` / `loop.spec.frame` field set.
fn playbook_with_loop_field(field: &str, value: &str) -> String {
    let (spec, frame) = if field == "max_in_flight" {
        (format!("max_in_flight: {value}, "), String::new())
    } else {
        (String::new(), format!("{field}: {value}"))
    };
    format!(
        "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata:\n  name: parity\n\
         workflow:\n  - step: start\n    loop:\n      iterator: row\n\
         \x20     cursor: {{ claim: \"select 1\" }}\n\
         \x20     spec: {{ mode: cursor, {spec}frame: {{ {frame} }} }}\n\
         \x20   tool: {{ kind: noop }}\n"
    )
}

/// noetl/server#617 review r3: the numeric loop/frame fields
/// (`NumberOrTemplate`) take the same values in the parser and the schema.
/// (value, accepted by the integer fields, accepted by the float fields).
const NUMERIC_FIELD_CASES: &[(&str, bool, bool)] = &[
    ("5", true, true),
    ("-1", true, true),
    ("0x10", true, true),
    ("1.5", false, true),
    ("\"{{ workload.n }}\"", true, true),
    ("\"{% if a %}1{% else %}2{% endif %}\"", true, true),
    ("\"x {{ a }} y\"", true, true),
    // Not template syntax under the schema's ordered pattern.
    ("\"}} {{\"", false, false),
    ("\"%} {%\"", false, false),
    ("\"{{\"", false, false),
    // Leading-zero decimals: a plain `f64` field read the plain `01`, which
    // reaches both the parser and the schema as the string "01".
    ("01", false, true),
    ("\"01\"", false, true),
    ("\"-007\"", false, true),
    ("\"+01\"", false, true),
    // Other strings.
    ("\"5\"", false, false),
    ("\"1.5\"", false, false),
    ("\"abc\"", false, false),
    ("\" 01\"", false, false),
    ("\"\"", false, false),
    // Other types.
    ("true", false, false),
    ("[1]", false, false),
    ("{a: 1}", false, false),
];

#[test]
fn schema_and_parser_agree_on_numeric_loop_fields() {
    const INTEGER_FIELDS: &[&str] = &["max_in_flight", "max_rows", "max_bytes", "row_concurrency"];
    const FLOAT_FIELDS: &[&str] = &["max_seconds", "lease_seconds", "heartbeat_seconds"];
    let v = validator();
    let mut mismatches = Vec::new();
    // Review r10: long leading-zero decimals, finite at any length (no digit
    // cap, as the old plain `Option<f64>` field read them).
    let long_cases = [
        (format!("\"0{}\"", "9".repeat(308)), false, true),
        (format!("\"-0{}\"", "9".repeat(308)), false, true),
        (format!("\"0{}\"", "0".repeat(309)), false, true),
        (format!("\"0{}1\"", "0".repeat(398)), false, true),
    ];
    let cases = NUMERIC_FIELD_CASES
        .iter()
        .map(|&(value, int_ok, float_ok)| (value.to_string(), int_ok, float_ok))
        .chain(long_cases);
    for (value, int_ok, float_ok) in cases {
        let (value, int_ok, float_ok) = (&value, &int_ok, &float_ok);
        let fields = INTEGER_FIELDS
            .iter()
            .map(|f| (f, int_ok))
            .chain(FLOAT_FIELDS.iter().map(|f| (f, float_ok)));
        for (field, expected) in fields {
            let yaml = playbook_with_loop_field(field, value);
            let instance: serde_json::Value = serde_yaml::from_str(&yaml)
                .unwrap_or_else(|e| panic!("{field}: {value}: not JSON-able: {e}"));
            let schema_ok = v.is_valid(&instance);
            let parsed = parse_playbook(&yaml);
            if schema_ok != *expected || parsed.is_ok() != *expected {
                mismatches.push(format!(
                    "{field}: {value}: expected {expected}, schema {schema_ok}, parser {parsed:?}"
                ));
            }
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

/// noetl/server#617 review r10: the one known superset. A JSON Schema pattern
/// cannot express "parses to a finite number", so the float fields' schema
/// admits a leading-zero string that overflows to infinity, which the parser
/// refuses (as the old plain `Option<f64>` field did). Recorded here so the
/// gap stays explicit; the parity test above does not claim the schema
/// rejects it.
#[test]
fn schema_admits_overflowing_leading_zero_float_parser_refuses() {
    const FLOAT_FIELDS: &[&str] = &["max_seconds", "lease_seconds", "heartbeat_seconds"];
    let v = validator();
    for digits in [309, 399] {
        let value = format!("\"0{}\"", "9".repeat(digits));
        for field in FLOAT_FIELDS {
            let yaml = playbook_with_loop_field(field, &value);
            let instance: serde_json::Value = serde_yaml::from_str(&yaml).unwrap();
            assert!(
                v.is_valid(&instance),
                "{field}: schema superset ({digits} nines)"
            );
            assert!(
                parse_playbook(&yaml).is_err(),
                "{field}: parser refuses the non-finite value ({digits} nines)"
            );
        }
    }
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
