//! Template / guard parity table — noetl/server#623 (Phase 0 table, Phase 1
//! strict mode).
//!
//! Loads `parity/template_parity.json` and asserts every row against the real
//! `noetl-orchestrate-core` renderer:
//!
//! - `mode: "today"` rows against the default renderer
//!   ([`TemplateRenderer::new`]), which is what the server runs unless
//!   `NOETL_TEMPLATE_STRICT_TYPES` is on;
//! - `mode: "strict"` rows against the strict renderer
//!   ([`TemplateRenderer::with_strict_types`]`(true)`), what the server runs
//!   with `NOETL_TEMPLATE_STRICT_TYPES` on.
//!
//! In both modes:
//!
//! - `kind: "render"` rows go through [`TemplateRenderer::render_value`] (a
//!   string template is one leaf, an object/array is rendered leaf by leaf, as
//!   tool configs, headers, params, body and `set:` are);
//! - `kind: "guard"` rows go through [`TemplateRenderer::evaluate_condition`]
//!   (the `when:` path). Guard evaluation is the same in both modes: a mixed
//!   guard is reported at parse time (`mixed_template_guard`), not changed at
//!   runtime.
//!
//! The `today` rows document the default behaviour, including the surprising
//! parts (mixed guards are always truthy, plain numeric-looking strings are
//! typed as numbers). The schema is documented in `parity/README.md`.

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
    for mode in KNOWN_MODES {
        assert!(
            table.rows.iter().any(|r| r.mode == *mode),
            "parity table has no `{mode}` rows to assert"
        );
    }
}

#[test]
fn today_rows_match_the_core_renderer() {
    let renderer = TemplateRenderer::new();
    assert!(!renderer.options().strict_types);
    assert_rows("today", &renderer);
}

/// noetl/server#623 Phase 1: the strict rows, asserted (they were skipped in
/// Phase 0) against the renderer the server builds when
/// `NOETL_TEMPLATE_STRICT_TYPES` is on.
#[test]
fn strict_rows_match_the_strict_renderer() {
    let renderer = TemplateRenderer::with_strict_types(true);
    assert!(renderer.options().strict_types);
    assert_rows("strict", &renderer);
}

/// Assert every row of `mode` against `renderer`; report all failures at once.
fn assert_rows(mode: &str, renderer: &TemplateRenderer) {
    let table = load();
    let mut failures = Vec::new();
    let mut asserted = 0usize;

    for row in table.rows.iter().filter(|r| r.mode == mode) {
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

    eprintln!("template parity: asserted {asserted} `{mode}` rows");
    assert!(asserted > 0, "no `{mode}` rows were asserted");
    assert!(
        failures.is_empty(),
        "template parity `{mode}` rows diverged from the renderer:\n  {}",
        failures.join("\n  ")
    );
}
