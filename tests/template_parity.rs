//! Template / guard parity table — noetl/server#623, Phase 0.
//!
//! Loads `parity/template_parity.json` and asserts every `mode: "today"` row
//! against the real `noetl-orchestrate-core` renderer:
//!
//! - `kind: "render"` rows go through [`TemplateRenderer::render_value`] (a
//!   string template is rendered with `render_to_value`, an object/array is
//!   rendered leaf by leaf, as tool configs are);
//! - `kind: "guard"` rows go through [`TemplateRenderer::evaluate_condition`]
//!   (the `when:` path).
//!
//! The rows document TODAY's behaviour, including the surprising parts
//! (mixed guards are always truthy, plain numeric-looking strings are typed as
//! numbers). This test changes no behaviour; it pins it so the planned strict
//! mode and the CLI mirror can be compared against one shared table.
//!
//! `mode: "strict"` rows describe the proposed behaviour and are NOT asserted
//! yet: they are validated for shape and then skipped explicitly (the skip is
//! printed). The schema is documented in `parity/README.md`.

use std::collections::{HashMap, HashSet};

use noetl_orchestrate_core::template::TemplateRenderer;
use serde::Deserialize;
use serde_json::{Map, Value};

const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/parity/template_parity.json");
const SCHEMA_VERSION: u64 = 1;
const KNOWN_MODES: &[&str] = &["today", "strict"];
const KNOWN_KINDS: &[&str] = &["render", "guard"];

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Table {
    version: u64,
    rows: Vec<Row>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    id: String,
    kind: String,
    template: Value,
    #[serde(default)]
    vars: Map<String, Value>,
    #[serde(default)]
    steps: Map<String, Value>,
    expected: Value,
    mode: String,
    note: String,
}

fn load() -> Table {
    let raw = std::fs::read_to_string(FIXTURE).unwrap_or_else(|e| panic!("read {FIXTURE}: {e}"));
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("parse {FIXTURE}: {e}"))
}

/// The context a template sees: workload vars at the top level, and each
/// step's user data at the top level under the step name — the shape
/// `state::build_context` exposes to `when:` guards and tool configs.
fn context(row: &Row) -> HashMap<String, Value> {
    let mut ctx: HashMap<String, Value> = HashMap::new();
    for (k, v) in &row.vars {
        ctx.insert(k.clone(), v.clone());
    }
    for (name, data) in &row.steps {
        assert!(
            !row.vars.contains_key(name),
            "row {}: step `{name}` shadows a var of the same name",
            row.id
        );
        ctx.insert(name.clone(), data.clone());
    }
    ctx
}

#[test]
fn parity_fixture_is_valid() {
    let table = load();
    assert_eq!(
        table.version, SCHEMA_VERSION,
        "unknown parity table version; update the consumers and parity/README.md together"
    );
    assert!(!table.rows.is_empty(), "parity table has no rows");

    let mut ids = HashSet::new();
    for row in &table.rows {
        assert!(!row.id.trim().is_empty(), "row with an empty id");
        assert!(ids.insert(row.id.as_str()), "duplicate row id `{}`", row.id);
        assert!(
            KNOWN_MODES.contains(&row.mode.as_str()),
            "row {}: unknown mode `{}` (known: {KNOWN_MODES:?})",
            row.id,
            row.mode
        );
        assert!(
            KNOWN_KINDS.contains(&row.kind.as_str()),
            "row {}: unknown kind `{}` (known: {KNOWN_KINDS:?})",
            row.id,
            row.kind
        );
        assert!(!row.note.trim().is_empty(), "row {}: empty note", row.id);
        if row.kind == "guard" {
            assert!(
                row.template.is_string(),
                "row {}: a guard template must be a string",
                row.id
            );
            assert!(
                row.expected.is_boolean(),
                "row {}: a guard expects a boolean",
                row.id
            );
        }
    }
    assert!(
        table.rows.iter().any(|r| r.mode == "today"),
        "parity table has no `today` rows to assert"
    );
}

#[test]
fn today_rows_match_the_core_renderer() {
    let table = load();
    let renderer = TemplateRenderer::new();
    let mut failures = Vec::new();
    let mut asserted = 0usize;
    let mut skipped = Vec::new();

    for row in &table.rows {
        match row.mode.as_str() {
            "today" => {}
            "strict" => {
                // Phase 0: strict rows are the proposed behaviour (noetl/server#623
                // Phase 1); nothing implements them yet, so they are not asserted.
                skipped.push(row.id.as_str());
                continue;
            }
            other => panic!(
                "row {}: unknown mode `{other}` (see parity_fixture_is_valid)",
                row.id
            ),
        }

        let ctx = context(row);
        let actual = match row.kind.as_str() {
            "render" => renderer
                .render_value(&row.template, &ctx)
                .map_err(|e| format!("render error: {e}")),
            "guard" => {
                let guard = row
                    .template
                    .as_str()
                    .unwrap_or_else(|| panic!("row {}: guard template is not a string", row.id));
                renderer
                    .evaluate_condition(guard, &ctx)
                    .map(Value::Bool)
                    .map_err(|e| format!("guard error: {e}"))
            }
            other => panic!("row {}: unknown kind `{other}`", row.id),
        };
        asserted += 1;

        match actual {
            Ok(v) if v == row.expected => {}
            Ok(v) => failures.push(format!(
                "{}: expected {} got {} ({})",
                row.id, row.expected, v, row.note
            )),
            Err(e) => failures.push(format!("{}: {e}", row.id)),
        }
    }

    eprintln!(
        "template parity: asserted {asserted} `today` rows; skipped {} `strict` rows (not asserted until Phase 1): {skipped:?}",
        skipped.len()
    );
    assert!(asserted > 0, "no `today` rows were asserted");
    assert!(
        failures.is_empty(),
        "template parity rows diverged from today's behaviour:\n  {}",
        failures.join("\n  ")
    );
}
