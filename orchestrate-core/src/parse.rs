//! The playbook parser and validator: the single source of truth for "is this
//! a valid `noetl.io/v2` playbook?".
//!
//! Moved here from the server's `src/playbook/parser.rs` so the server, the CLI
//! (`noetl dsl validate`, local runs) and the wasm32 plug-ins all accept the
//! same language from one implementation. The server keeps a thin wrapper that
//! maps [`ParseError`] onto its `AppError`, with identical messages.
//!
//! Pure: no filesystem, no environment reads beyond the process-wide tool-kind
//! gates (which callers can override per parse with [`ParseOptions::with_gates`]),
//! so it builds for `wasm32-unknown-unknown`.
//!
//! What [`parse_playbook_with`] does, in order:
//!
//! 1. YAML syntax check.
//! 2. Rejects step-level `case:` blocks (the canonical format uses `step.when` and
//!    `next[].when`/`next.arcs[].when`).
//! 3. Rejects non-finite floats (`.nan`, `.inf`, `-.inf`, any spelling) in the
//!    `next` fields the runtime keeps: `next` itself, list entries and their
//!    `step`/`when`/`args`, router `spec` and its known keys, `arcs`, and arc
//!    `step`/`when`/`set`. This is a hard [`ParseError`], raised before any
//!    warning is collected; unknown keys and ignored fields (list-entry `set`,
//!    arc `args`) are not checked.
//! 4. Collects **warnings** (only when [`ParseOptions::collect_warnings`] is
//!    set; [`parse_playbook`], the server's execute path, never walks for them) for keys the grammar does not know (every closed
//!    authoring struct, including `tool.eval` entries) and for fields it parses
//!    but no runtime reads (step `vars`, router-arc `args`, list-form
//!    `next[].set`, top-level `vars`, `step.spec.timeout`/`on_error`,
//!    `loop.spec.max_in_flight`, the advisory `loop.spec.frame` fields,
//!    `workbook[].sink`, `tool.eval`), and for `when:` guards that mix `{{ }}`
//!    tokens with other text (`mixed_template_guard`: step `when`, router-arc
//!    `when`, list `next[].when`). Warnings never fail a parse.
//!    Unknown keys only warn, with two exceptions that are hard parse errors
//!    and get no `unknown_key` warning (the parse error is the only verdict):
//!    (a) inside `next`, a complex or custom-tagged key directly on a list
//!    target, router arc or router spec (`next_member_key_is_hard_error`);
//!    (b) outside `next`, a complex (sequence or map) key on any closed
//!    struct: playbook, step, `step.spec`, `loop`, `loop.cursor`,
//!    `loop.spec`, `loop.spec.frame`, workbook task, `tool.eval` entries
//!    (`outer_key_is_hard_error`, noetl/server#622). A custom-tagged scalar
//!    key (`!custom k: 1`) outside `next` is a hard error only inside
//!    `tool.eval` entries (`eval_key_is_hard_error`: a tool decodes through
//!    serde's untagged buffer, which refuses custom tags); everywhere else
//!    outside `next` it is read as its plain name and only warns.
//! 5. Deserialises into [`Playbook`] under the effective tool-kind gates.
//! 6. Resolves `tool.kind: workbook` references into inline tool specs.
//! 7. Runs [`validate_playbook`] (apiVersion, kind, `start` step, unique names,
//!    tool/eval/loop/next checks).

use std::collections::{HashMap, HashSet};

use serde::Serialize;

use crate::playbook::{
    EvalEntry, GateScope, Loop, LoopMode, NextSpec, PipelineItem, Playbook, ToolDefinition,
    ToolKind, ToolKindGates, ToolSpec,
};

/// Why a playbook was rejected.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ParseError {
    /// The document is not YAML, or does not deserialise into the grammar.
    #[error("Parse error: {0}")]
    Parse(String),
    /// The document deserialises but breaks a semantic rule.
    #[error("Validation error: {0}")]
    Validation(String),
}

impl ParseError {
    /// The message without the `Parse error:` / `Validation error:` prefix.
    pub fn message(&self) -> &str {
        match self {
            ParseError::Parse(m) | ParseError::Validation(m) => m,
        }
    }
}

/// Result alias for this module.
pub type ParseResult<T> = Result<T, ParseError>;

/// Options for [`parse_playbook_with`].
///
/// `#[non_exhaustive]`: build it with [`ParseOptions::default`] and the `with_*`
/// methods so new options do not break callers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ParseOptions {
    /// Tool-kind gates for this parse. `None` = the process-wide gates
    /// ([`ToolKindGates::current`]), which is what the server uses.
    pub gates: Option<ToolKindGates>,
    /// Walk the document for [`ParseWarning`]s. Default `true`. With `false`,
    /// [`ParsedPlaybook::warnings`] is empty and no warning work is done.
    pub collect_warnings: bool,
}

impl Default for ParseOptions {
    fn default() -> Self {
        ParseOptions {
            gates: None,
            collect_warnings: true,
        }
    }
}

impl ParseOptions {
    /// Skip the warning walk (the result's `warnings` is empty).
    pub fn without_warnings(mut self) -> Self {
        self.collect_warnings = false;
        self
    }

    /// Parse under these gates instead of the process-wide ones. Scoped to the
    /// parse call on the current thread; nothing global changes.
    pub fn with_gates(mut self, gates: ToolKindGates) -> Self {
        self.gates = Some(gates);
        self
    }
}

/// A non-fatal finding: the playbook parses, but something in it has no effect.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ParseWarning {
    /// Stable rule id: [`RULE_UNKNOWN_KEY`], [`RULE_IGNORED_FIELD`] or
    /// [`RULE_MIXED_TEMPLATE_GUARD`].
    pub rule: &'static str,
    /// Human-readable explanation, including what to write instead when known.
    pub message: String,
    /// The step the finding is on, when it is inside `workflow:`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    /// Dotted path to the key, e.g. `workflow[2].next.arcs[0].args`.
    pub path: String,
}

/// A key the grammar does not define. It is dropped by the parser.
pub const RULE_UNKNOWN_KEY: &str = "unknown_key";
/// A key the grammar accepts but the engine does not act on.
pub const RULE_IGNORED_FIELD: &str = "ignored_field";
/// A `when:` guard (step, router arc or list `next[]` entry) that mixes
/// `{{ }}` tokens with other text, e.g. `"{{ a }} == 'false'"`. The runtime
/// renders it and tests the rendered text for truthiness, so it almost always
/// fires (noetl/server#623). Detected by
/// [`crate::template::is_mixed_template_guard`]. A deprecation warning: the
/// server still runs such a guard unchanged; strict consumers (the CLI's
/// `--strict`) refuse it.
pub const RULE_MIXED_TEMPLATE_GUARD: &str = "mixed_template_guard";

/// A successfully parsed playbook plus its warnings.
#[derive(Debug, Clone)]
pub struct ParsedPlaybook {
    pub playbook: Playbook,
    pub warnings: Vec<ParseWarning>,
}

/// Parse and validate a playbook under the process-wide gates. This is exactly
/// what the server runs at execute time, so it does no warning work at all (no
/// walk, no allocation); use [`parse_playbook_with`] to get warnings.
pub fn parse_playbook(yaml_content: &str) -> ParseResult<Playbook> {
    parse_inner(yaml_content, None, false).map(|p| p.playbook)
}

/// Parse and validate a playbook with explicit options. Warnings are collected
/// unless [`ParseOptions::without_warnings`] was set.
pub fn parse_playbook_with(yaml_content: &str, opts: &ParseOptions) -> ParseResult<ParsedPlaybook> {
    parse_inner(yaml_content, opts.gates, opts.collect_warnings)
}

fn parse_inner(
    yaml_content: &str,
    gates: Option<ToolKindGates>,
    collect_warnings: bool,
) -> ParseResult<ParsedPlaybook> {
    let value: serde_yaml::Value =
        serde_yaml::from_str(yaml_content).map_err(|e| ParseError::Parse(e.to_string()))?;

    validate_no_case_blocks(&value)?;
    validate_finite_next(&value)?;
    let warnings = if collect_warnings {
        playbook_warnings(&value)
    } else {
        Vec::new()
    };

    // Deserialise from the text (not the Value) so serde errors keep their
    // line/column, exactly as before the move.
    let mut playbook: Playbook = {
        let _scope = gates.map(GateScope::enter);
        serde_yaml::from_str(yaml_content).map_err(|e| ParseError::Parse(e.to_string()))?
    };

    // Resolve `tool.kind: workbook` references before validation: any step
    // whose tool kind is `workbook` is rewritten in place to the inline action
    // from the top-level `workbook:` list, so validation, command building and
    // dispatch only ever see regular tool specs (noetl/ai-meta#59).
    resolve_workbook_references(&mut playbook)?;

    validate_playbook(&playbook)?;

    Ok(ParsedPlaybook { playbook, warnings })
}

/// Substitute every `tool.kind: workbook` reference with the resolved inline
/// action from `playbook.workbook`.
///
/// ```yaml
/// tool:
///   kind: workbook
///   name: compute_flag    # action label in playbook.workbook[]
///   input: { ... }        # overrides the workbook task's `input:` defaults
/// ```
///
/// After substitution the step's tool is the workbook task's tool spec with
/// `input` keys merged (step input wins over workbook input defaults).
fn resolve_workbook_references(playbook: &mut Playbook) -> ParseResult<()> {
    let workbook_index: HashMap<String, ToolSpec> = playbook
        .workbook
        .as_ref()
        .map(|tasks| {
            tasks
                .iter()
                .map(|t| (t.name.clone(), t.tool.clone()))
                .collect()
        })
        .unwrap_or_default();

    for step in playbook.workflow.iter_mut() {
        let ToolDefinition::Single(spec) = &mut step.tool else {
            continue;
        };
        if spec.kind != ToolKind::Workbook {
            continue;
        }

        // The action label rides the flattened `extra` map (`name:` next to
        // `kind: workbook`); ToolSpec has no dedicated slot for it.
        let action_name = spec
            .extra
            .get("name")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| {
                ParseError::Validation(format!(
                    "Step '{}': tool.kind=workbook requires a 'name' field referencing a workbook action",
                    step.step
                ))
            })?;

        let resolved_tool = workbook_index.get(&action_name).cloned().ok_or_else(|| {
            ParseError::Validation(format!(
                "Step '{}': workbook action '{}' not found in playbook.workbook[] \
                 (available: [{}])",
                step.step,
                action_name,
                workbook_index
                    .keys()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        })?;

        // Merge the step's input (aliased into `args`) over the workbook
        // task's defaults; if either side is not an object, the step input
        // replaces wholesale.
        let merged_args = match (&resolved_tool.args, &spec.args) {
            (Some(serde_json::Value::Object(base)), Some(serde_json::Value::Object(over))) => {
                let mut merged = base.clone();
                for (k, v) in over {
                    merged.insert(k.clone(), v.clone());
                }
                Some(serde_json::Value::Object(merged))
            }
            (_, Some(step_input)) => Some(step_input.clone()),
            (base, None) => base.clone(),
        };

        let mut substituted = resolved_tool;
        substituted.args = merged_args;
        step.tool = ToolDefinition::Single(Box::new(substituted));
    }

    Ok(())
}

/// Reject YAML non-finite floats (`.nan`, `.inf`, `-.inf`, any spelling) in
/// the `next` fields the runtime keeps (review r4).
///
/// `NextSpec` used to decode through a `serde_json::Value` buffer, and JSON
/// has no NaN or infinity: such a float became `null`. So `when: .nan` decoded
/// as "no condition" (an unconditional transition) and a `.nan` in `args`,
/// `set` or `spec` silently vanished. The buffer is gone (review r8), but
/// `args`/`set` values are still `serde_json::Value`, and a non-finite float
/// is never a meaningful `next` value, so the rule stays. Only retained fields
/// are checked: `next`
/// itself, list entries and their `step`/`when`/`args`, router `spec` and its
/// known keys, `arcs`, and arc `step`/`when`/`set`. Unknown keys and the
/// ignored fields (list-entry `set`, arc `args`) are left alone; they only
/// ever produce warnings. Map keys are not checked (their spelling is kept).
/// A custom-tagged key (`!custom spec`) is an unknown key here as in the
/// decoder and the warning walker (`plain_key`, review r11). The enclosing
/// `workflow`/`next`/`step` fields are found with `field` (review r12): there
/// `!custom next` IS `next`, as in the decoder.
fn validate_finite_next(value: &serde_yaml::Value) -> ParseResult<()> {
    let Some(workflow) = field(value, "workflow").and_then(|w| w.as_sequence()) else {
        return Ok(());
    };
    for (idx, step) in workflow.iter().enumerate() {
        let Some(next) = field(step, "next") else {
            continue;
        };
        if let Some((path, f)) = non_finite_in_next(next, "next".to_string()) {
            let fallback = format!("workflow[{idx}]");
            let label = field(step, "step")
                .and_then(|s| s.as_str())
                .unwrap_or(&fallback);
            let shown = if f.is_nan() {
                ".nan"
            } else if f > 0.0 {
                ".inf"
            } else {
                "-.inf"
            };
            return Err(ParseError::Parse(format!(
                "Step '{label}': {path} is a non-finite float ({shown}), which a next field \
                 cannot hold. Quote it if a string was meant."
            )));
        }
    }
    Ok(())
}

/// The name of a `next` mapping key, if it is a plain string key. Inside
/// `next`, custom-tagged keys (`!custom spec`) are NOT the key `spec`: the
/// decoder classifies them as unknown (`RouterKey::Other`, `KeyChecked`), so
/// the `next` walkers must too (review r11). `Value::as_str` strips tags, so
/// it must not be used on those keys.
/// Core-tagged keys (`!!str spec`) are resolved to plain strings by the YAML
/// loader and the decoder alike, so they stay canonical.
fn plain_key(k: &serde_yaml::Value) -> Option<&str> {
    match k {
        serde_yaml::Value::String(s) => Some(s),
        _ => None,
    }
}

/// A key the `next` decoder refuses when it sits directly on a list target, a
/// router arc or the router spec: a complex key (sequence or map) or a
/// custom-tagged key (owner decision, `KeyChecked`). Core-tagged keys
/// (`!!str k`) arrive as plain strings and are not refused. The other
/// exception to warn-only unknown keys, outside `next`, is
/// [`outer_key_is_hard_error`].
fn next_member_key_is_hard_error(k: &serde_yaml::Value) -> bool {
    matches!(
        k,
        serde_yaml::Value::Sequence(_)
            | serde_yaml::Value::Mapping(_)
            | serde_yaml::Value::Tagged(_)
    )
}

/// The name of a mapping key OUTSIDE `next` (review r12). The derived struct
/// decoders (playbook, step, loop, specs, workbook task, ...) are handed a
/// custom-tagged scalar key (`!custom when`) as its plain string, so there it
/// IS the canonical field. `Value::as_str` strips tags the same way. Every
/// raw-value lookup outside the `next` maps goes through this one rule:
/// [`field`], [`has_field`] and the unknown-key walker. Inside `next` the rule
/// is [`plain_key`] (review r11).
fn outer_key(k: &serde_yaml::Value) -> Option<&str> {
    k.as_str()
}

/// A key the derived struct decoders OUTSIDE `next` refuse (noetl/server#622,
/// owner decision): a complex key (sequence or map, custom-tagged or not) on
/// a closed authoring struct (playbook, step, `step.spec`, `loop`,
/// `loop.cursor`, `loop.spec`, `loop.spec.frame`, workbook task, `tool.eval`
/// entries) fails the parse with "invalid type: ..., expected field
/// identifier". This is the second exception to warn-only unknown keys, beside
/// [`next_member_key_is_hard_error`]; the parse error is the only verdict, so
/// the unknown-key walker gives such a key no "is ignored" warning. A
/// custom-tagged scalar key on these structs is read as its plain name
/// ([`outer_key`]) and only warns, EXCEPT inside `tool.eval` entries: see
/// [`eval_key_is_hard_error`]. Non-string scalar keys are unknown fields and
/// only warn.
fn outer_key_is_hard_error(k: &serde_yaml::Value) -> bool {
    matches!(
        untag(k),
        serde_yaml::Value::Sequence(_) | serde_yaml::Value::Mapping(_)
    )
}

/// A key the parser refuses inside a `tool.eval` entry (or its `else` map):
/// a complex key ([`outer_key_is_hard_error`]) or ANY custom-tagged key,
/// scalar included (`!custom ext: 1`). A tool decodes through serde's untagged
/// buffer, which refuses custom tags ("untagged and internally tagged enums do
/// not support enum input"); existing behaviour, unchanged by #622. The parse
/// error is the only verdict, so such a key gets no "is ignored" warning.
/// Core-tagged keys (`!!str k`) arrive as plain strings and are not refused.
fn eval_key_is_hard_error(k: &serde_yaml::Value) -> bool {
    matches!(k, serde_yaml::Value::Tagged(_)) || outer_key_is_hard_error(k)
}

/// The value of field `name` of a map outside `next`, matching keys with
/// [`outer_key`] (so `!custom case` is `case`). `Value::get` compares keys
/// exactly and must not be used for this. A tagged container (`!custom {..}`)
/// is looked into, as `as_mapping` and the decoder do. With a duplicate the
/// first match wins; the decoder rejects duplicate known fields anyway.
fn field<'a>(v: &'a serde_yaml::Value, name: &str) -> Option<&'a serde_yaml::Value> {
    v.as_mapping()?
        .iter()
        .find_map(|(k, x)| (outer_key(k) == Some(name)).then_some(x))
}

/// Whether a map outside `next` has field `name` (see [`field`]).
fn has_field(v: &serde_yaml::Value, name: &str) -> bool {
    field(v, name).is_some()
}

/// The value of field `name` of a `next` map (router, router spec, arc, list
/// entry): plain string keys only ([`plain_key`], review r11).
fn next_field<'a>(v: &'a serde_yaml::Value, name: &str) -> Option<&'a serde_yaml::Value> {
    v.as_mapping()?
        .iter()
        .find_map(|(k, x)| (plain_key(k) == Some(name)).then_some(x))
}

fn untag(v: &serde_yaml::Value) -> &serde_yaml::Value {
    match v {
        serde_yaml::Value::Tagged(t) => untag(&t.value),
        other => other,
    }
}

/// First non-finite float in the retained parts of a `next` value.
fn non_finite_in_next(next: &serde_yaml::Value, path: String) -> Option<(String, f64)> {
    use serde_yaml::Value;
    match untag(next) {
        // Router form: { spec: { mode }, arcs: [ { step, when, set } ] }
        Value::Mapping(m) => {
            for (k, v) in m {
                match plain_key(k) {
                    Some("spec") => {
                        let spath = format!("{path}.spec");
                        let found = match untag(v) {
                            Value::Mapping(_) => non_finite_in_entry(v, spath, ROUTER_SPEC_KEYS),
                            _ => non_finite_anywhere(v, spath),
                        };
                        if found.is_some() {
                            return found;
                        }
                    }
                    Some("arcs") => {
                        let apath = format!("{path}.arcs");
                        let found = match untag(v) {
                            Value::Sequence(arcs) => {
                                arcs.iter().enumerate().find_map(|(j, arc)| {
                                    non_finite_in_entry(arc, format!("{apath}[{j}]"), ARC_KEYS)
                                })
                            }
                            _ => non_finite_anywhere(v, apath),
                        };
                        if found.is_some() {
                            return found;
                        }
                    }
                    _ => {}
                }
            }
            None
        }
        // List form: [ "name" | { step, when, args } ]
        Value::Sequence(items) => items
            .iter()
            .enumerate()
            .find_map(|(j, item)| non_finite_in_entry(item, format!("{path}[{j}]"), TARGET_KEYS)),
        other => non_finite_anywhere(other, path),
    }
}

/// A list entry, arc or router spec: check the retained `keys` of a map (any
/// other key is unknown or ignored), or the whole value if it is not a map.
fn non_finite_in_entry(
    entry: &serde_yaml::Value,
    path: String,
    keys: &[&str],
) -> Option<(String, f64)> {
    match untag(entry) {
        serde_yaml::Value::Mapping(m) => m.iter().find_map(|(k, v)| {
            let k = plain_key(k).filter(|k| keys.contains(k))?;
            non_finite_anywhere(v, format!("{path}.{k}"))
        }),
        _ => non_finite_anywhere(entry, path),
    }
}

/// First non-finite float at any depth of a retained value.
fn non_finite_anywhere(v: &serde_yaml::Value, path: String) -> Option<(String, f64)> {
    use serde_yaml::Value;
    match untag(v) {
        Value::Number(n) => n.as_f64().filter(|f| !f.is_finite()).map(|f| (path, f)),
        Value::Sequence(items) => items
            .iter()
            .enumerate()
            .find_map(|(i, item)| non_finite_anywhere(item, format!("{path}[{i}]"))),
        Value::Mapping(m) => m.iter().find_map(|(k, item)| {
            let key = match untag(k) {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                Value::Bool(b) => b.to_string(),
                Value::Null => "null".to_string(),
                _ => "<key>".to_string(),
            };
            non_finite_anywhere(item, format!("{path}.{key}"))
        }),
        _ => None,
    }
}

/// Reject step-level `case:` blocks.
fn validate_no_case_blocks(value: &serde_yaml::Value) -> ParseResult<()> {
    if let Some(workflow) = field(value, "workflow").and_then(|w| w.as_sequence()) {
        for (idx, step) in workflow.iter().enumerate() {
            if has_field(step, "case") {
                let fallback = format!("workflow[{}]", idx);
                let step_name = field(step, "step")
                    .and_then(|s| s.as_str())
                    .unwrap_or(&fallback);

                return Err(ParseError::Validation(format!(
                    "Step '{}': 'case' blocks are not allowed in canonical format. \
                     Use 'step.when' for enable guards and 'next[].when' for conditional routing. \
                     For pipelines, use 'tool: [- label: {{kind: ...}}]' directly on the step.",
                    step_name
                )));
            }
        }
    }
    Ok(())
}

/// Validate a parsed playbook (semantic rules only).
pub fn validate_playbook(playbook: &Playbook) -> ParseResult<()> {
    if playbook.api_version != crate::dsl::API_VERSION {
        return Err(ParseError::Validation(format!(
            "Unsupported API version: {}. Expected {}",
            playbook.api_version,
            crate::dsl::API_VERSION
        )));
    }

    if playbook.kind != crate::dsl::PLAYBOOK_KIND {
        return Err(ParseError::Validation(format!(
            "Invalid kind: {}. Expected {}",
            playbook.kind,
            crate::dsl::PLAYBOOK_KIND
        )));
    }

    if !playbook.has_start_step() {
        return Err(ParseError::Validation(
            "Workflow must have a step named 'start'".to_string(),
        ));
    }

    let mut seen_steps = HashSet::new();
    for step in &playbook.workflow {
        if !seen_steps.insert(&step.step) {
            return Err(ParseError::Validation(format!(
                "Duplicate step name: {}",
                step.step
            )));
        }
    }

    let step_names: HashSet<&str> = playbook.workflow.iter().map(|s| s.step.as_str()).collect();

    for step in &playbook.workflow {
        validate_tool_definition(&step.tool, &step.step)?;

        if let Some(ref loop_config) = step.r#loop {
            validate_loop_config(loop_config, &step.step)?;
        }

        if let Some(ref when) = step.when {
            if !is_valid_jinja_expression(when) {
                return Err(ParseError::Validation(format!(
                    "Step '{}': invalid 'when' expression: {}",
                    step.step, when
                )));
            }
        }

        if let Some(ref next) = step.next {
            validate_next_refs(next, &step_names, &step.step)?;
        }
    }

    Ok(())
}

const VALID_EVAL_ACTIONS: [&str; 5] = ["continue", "retry", "break", "jump", "fail"];

/// Validate a tool definition (single or pipeline).
fn validate_tool_definition(tool: &ToolDefinition, step_name: &str) -> ParseResult<()> {
    match tool {
        ToolDefinition::Single(spec) => {
            if let Some(ref eval) = spec.eval {
                validate_eval_conditions(eval, step_name, None)?;
            }
        }
        ToolDefinition::Pipeline(tasks) => {
            if tasks.is_empty() {
                return Err(ParseError::Validation(format!(
                    "Step '{}': tool pipeline must have at least one task",
                    step_name
                )));
            }

            for (idx, task) in tasks.iter().enumerate() {
                // Flat form labels by the spec's `name`; nested form by its
                // single map key.
                let entries: Vec<(String, &ToolSpec)> = match task {
                    PipelineItem::Flat(spec) => {
                        let label = spec
                            .extra
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        vec![(label, spec)]
                    }
                    PipelineItem::Nested(map) => {
                        if map.len() != 1 {
                            return Err(ParseError::Validation(format!(
                                "Step '{}': pipeline task[{}] must have exactly one labeled entry (got {})",
                                step_name,
                                idx,
                                map.len()
                            )));
                        }
                        map.iter().map(|(k, v)| (k.clone(), v)).collect()
                    }
                };

                for (label, spec) in entries {
                    if let Some(ref eval) = spec.eval {
                        validate_eval_conditions(eval, step_name, Some(&label))?;
                    }
                }
            }
        }
    }
    Ok(())
}

/// Validate an eval list; `task_label` is set for pipeline tasks and changes
/// the location prefix in messages (`eval[i]` vs `tool[].<label>.eval[i]`).
fn validate_eval_conditions(
    eval: &[EvalEntry],
    step_name: &str,
    task_label: Option<&str>,
) -> ParseResult<()> {
    let at = |idx: usize| match task_label {
        Some(label) => format!("tool[].{}.eval[{}]", label, idx),
        None => format!("eval[{}]", idx),
    };
    for (idx, entry) in eval.iter().enumerate() {
        match entry {
            EvalEntry::Condition(cond) => {
                if let Some(ref expr) = cond.expr {
                    if !is_valid_jinja_expression(expr) {
                        return Err(ParseError::Validation(format!(
                            "Step '{}': {} has invalid expression: {}",
                            step_name,
                            at(idx),
                            expr
                        )));
                    }
                }
                if !VALID_EVAL_ACTIONS.contains(&cond.action.as_str()) {
                    return Err(ParseError::Validation(format!(
                        "Step '{}': {} has invalid action '{}'. Valid: {:?}",
                        step_name,
                        at(idx),
                        cond.action,
                        VALID_EVAL_ACTIONS
                    )));
                }
            }
            EvalEntry::Else { r#else } => {
                if !VALID_EVAL_ACTIONS.contains(&r#else.action.as_str()) {
                    return Err(ParseError::Validation(format!(
                        "Step '{}': {} else has invalid action '{}'. Valid: {:?}",
                        step_name,
                        at(idx),
                        r#else.action,
                        VALID_EVAL_ACTIONS
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Validate a loop block.
fn validate_loop_config(loop_config: &Loop, step_name: &str) -> ParseResult<()> {
    // `in:` is absent for cursor loops.
    if let Some(in_expr) = loop_config.in_expr.as_deref() {
        if !is_valid_jinja_expression(in_expr) {
            return Err(ParseError::Validation(format!(
                "Step '{}': loop.in has invalid expression: {}",
                step_name, in_expr
            )));
        }
    }

    if loop_config.iterator.is_empty() {
        return Err(ParseError::Validation(format!(
            "Step '{}': loop.iterator must not be empty",
            step_name
        )));
    }

    // cursor: requires `loop.cursor`; sequential / parallel: require `in:`.
    if loop_config.mode() == LoopMode::Cursor {
        if loop_config.cursor.is_none() {
            return Err(ParseError::Validation(format!(
                "Step '{}': loop.spec.mode=cursor requires a loop.cursor block with a claim query",
                step_name
            )));
        }
    } else if loop_config
        .in_expr
        .as_deref()
        .unwrap_or("")
        .trim()
        .is_empty()
    {
        return Err(ParseError::Validation(format!(
            "Step '{}': loop requires `in:` (the collection expression) for mode={:?}",
            step_name,
            loop_config.mode()
        )));
    }

    Ok(())
}

/// Basic check that a string looks like a Jinja expression (no Jinja parser).
fn is_valid_jinja_expression(expr: &str) -> bool {
    !expr.is_empty() && (expr.contains("{{") || !expr.contains('{'))
}

/// Validate `next` targets.
fn validate_next_refs(
    next: &NextSpec,
    valid_steps: &HashSet<&str>,
    current_step: &str,
) -> ParseResult<()> {
    let unknown = |name: &str, where_: &str| {
        ParseError::Validation(format!(
            "Step '{}' references unknown step '{}' in {}",
            current_step, name, where_
        ))
    };
    match next {
        NextSpec::Single(name) => {
            if !valid_steps.contains(name.as_str()) {
                return Err(unknown(name, "next"));
            }
        }
        NextSpec::List(names) => {
            for name in names {
                if !valid_steps.contains(name.as_str()) {
                    return Err(unknown(name, "next"));
                }
            }
        }
        NextSpec::Router(router) => {
            for arc in &router.arcs {
                if !valid_steps.contains(arc.step.as_str()) {
                    return Err(unknown(&arc.step, "next.arcs"));
                }
                if let Some(ref when) = arc.when {
                    if !is_valid_jinja_expression(when) {
                        return Err(ParseError::Validation(format!(
                            "Step '{}': next.arcs[].when has invalid expression: {}",
                            current_step, when
                        )));
                    }
                }
            }
        }
        NextSpec::Targets(targets) => {
            for target in targets {
                if !valid_steps.contains(target.step.as_str()) {
                    return Err(unknown(&target.step, "next"));
                }
                if let Some(ref when) = target.when {
                    if !is_valid_jinja_expression(when) {
                        return Err(ParseError::Validation(format!(
                            "Step '{}': next[].when has invalid expression: {}",
                            current_step, when
                        )));
                    }
                }
            }
        }
    }
    Ok(())
}

// ============================================================================
// Warnings: unknown keys and ignored fields
// ============================================================================

// Field names of the authoring structs in `crate::playbook`, as YAML keys.
// Structs that flatten an `extra` map (Metadata, ToolSpec, KeychainDef) are not
// listed: any key is legal there. Kept honest by
// `known_key_lists_match_the_schema` (it compares each list to the schemars
// schema derived from the same types).
pub(crate) const PLAYBOOK_KEYS: &[&str] = &[
    "apiVersion",
    "kind",
    "metadata",
    "workload",
    "vars",
    "keychain",
    "workbook",
    "workflow",
];
/// Top-level keys that are editor annotations, not grammar: known (never an
/// `unknown_key` warning) whatever their value, and ignored by the parser. Not
/// in `PLAYBOOK_KEYS` because the `Playbook` struct has no such field (so the
/// schema-parity test would rightly flag it). `$schema` points an editor at the
/// JSON Schema; both the legacy `https://noetl.io/schema/playbook.schema.json`
/// and `https://noetl.ai/schema/v2/playbook.schema.json` are approved values,
/// and the CLI uses this same policy through the shared parser.
pub(crate) const PLAYBOOK_ANNOTATION_KEYS: &[&str] = &["$schema"];
pub(crate) const STEP_KEYS: &[&str] = &[
    "step", "desc", "spec", "when", "args", "vars", "set", "loop", "tool", "next",
];
pub(crate) const STEP_SPEC_KEYS: &[&str] = &["next_mode", "timeout", "on_error"];
pub(crate) const LOOP_KEYS: &[&str] = &["in", "cursor", "iterator", "spec"];
pub(crate) const LOOP_SPEC_KEYS: &[&str] = &["mode", "max_in_flight", "frame"];
pub(crate) const FRAME_KEYS: &[&str] = &[
    "max_rows",
    "max_seconds",
    "max_bytes",
    "lease_seconds",
    "heartbeat_seconds",
    "row_concurrency",
    "process",
];
pub(crate) const CURSOR_KEYS: &[&str] = &["kind", "auth", "claim"];
pub(crate) const ROUTER_KEYS: &[&str] = &["spec", "arcs"];
pub(crate) const ROUTER_SPEC_KEYS: &[&str] = &["mode"];
pub(crate) const ARC_KEYS: &[&str] = &["step", "when", "set"];
pub(crate) const TARGET_KEYS: &[&str] = &["step", "when", "args"];
pub(crate) const WORKBOOK_TASK_KEYS: &[&str] = &["name", "tool", "sink"];
pub(crate) const EVAL_CONDITION_KEYS: &[&str] = &[
    "expr", "do", "attempts", "backoff", "delay", "set_vars", "target",
];
/// The `- else: { ... }` wrapper entry of a `tool.eval` list.
pub(crate) const EVAL_ELSE_ENTRY_KEYS: &[&str] = &["else"];
pub(crate) const EVAL_ELSE_KEYS: &[&str] = &["do", "set_vars"];

// Fields the grammar accepts but no runtime reads: not the server, not
// orchestrate-core (the drive), not the worker, not noetl-tools. Each is
// warned as `ignored_field`. Before adding a reader for one, delete its entry
// here; before adding an entry, check all four (step/loop specs never reach the
// worker: `Command.spec` carries only `next_mode`).
const UNREAD_PLAYBOOK_VARS: &str = "no runtime reads it. Put inputs in 'workload:', \
     or write variables from a step result with step-level 'set:'.";
const UNREAD_WORKBOOK_SINK: &str =
    "a 'tool.kind: workbook' reference copies only the task's 'tool:' block, so 'sink' is dropped.";
const UNREAD_STEP_SPEC: &[(&str, &str)] = &[
    (
        "timeout",
        "no runtime enforces a step timeout. Use the tool's own timeout setting where its kind has one.",
    ),
    (
        "on_error",
        "no runtime reads it, so it does not change what happens when the step fails.",
    ),
];
const UNREAD_LOOP_SPEC: &[(&str, &str)] = &[(
    "max_in_flight",
    "it does not bound fan-out: a parallel loop dispatches every item at once. \
     For cursor loops, 'loop.spec.frame.row_concurrency' bounds rows per frame.",
)];
const FRAME_ADVISORY: &str = "advisory only. Of the frame fields, only 'max_rows' and \
     'row_concurrency' are read; stale-row reclaim is up to the claim SQL.";
const UNREAD_FRAME: &[(&str, &str)] = &[
    ("max_seconds", FRAME_ADVISORY),
    ("max_bytes", FRAME_ADVISORY),
    ("lease_seconds", FRAME_ADVISORY),
    ("heartbeat_seconds", FRAME_ADVISORY),
    ("process", FRAME_ADVISORY),
];
const UNREAD_EVAL: &str = "the server validates it, but no runtime evaluates it, so its \
     conditions, retries, jumps and set_vars have no effect. Inside a tool pipeline, the \
     worker's task_sequence acts on a task's 'spec.policy.rules' instead.";

/// Warnings for a playbook document: keys the grammar does not define, and
/// fields it parses but the engine ignores. Never fails; works on any YAML
/// value (a document that will not parse still gets its warnings).
pub fn playbook_warnings(value: &serde_yaml::Value) -> Vec<ParseWarning> {
    #[cfg(test)]
    tests::WARNING_WALKS.with(|c| c.set(c.get() + 1));
    let mut w = Warnings::default();
    let Some(root) = value.as_mapping() else {
        return w.0;
    };
    w.unknown_keys_except(root, PLAYBOOK_KEYS, PLAYBOOK_ANNOTATION_KEYS, "", None);
    if has_field(value, "vars") {
        w.ignored(
            None,
            "vars".into(),
            "top-level 'vars'",
            UNREAD_PLAYBOOK_VARS,
        );
    }

    if let Some(tasks) = field(value, "workbook").and_then(|v| v.as_sequence()) {
        for (i, task) in tasks.iter().enumerate() {
            if let Some(m) = task.as_mapping() {
                let path = format!("workbook[{i}]");
                w.unknown_keys(m, WORKBOOK_TASK_KEYS, &path, None);
                if has_field(task, "sink") {
                    w.ignored(
                        None,
                        format!("{path}.sink"),
                        &format!("{path}.sink"),
                        UNREAD_WORKBOOK_SINK,
                    );
                }
                if let Some(tool) = field(task, "tool") {
                    w.tool_warnings(tool, &format!("{path}.tool"), None);
                }
            }
        }
    }

    if let Some(steps) = field(value, "workflow").and_then(|v| v.as_sequence()) {
        for (i, step) in steps.iter().enumerate() {
            let Some(m) = step.as_mapping() else { continue };
            let path = format!("workflow[{i}]");
            let name = field(step, "step")
                .and_then(|s| s.as_str())
                .map(str::to_string);
            let label = name.clone().unwrap_or_else(|| path.clone());
            // `case` is a hard error (validate_no_case_blocks), not an unknown key.
            w.unknown_keys_except(m, STEP_KEYS, &["case"], &path, name.as_deref());

            if has_field(step, "vars") {
                w.push(
                    RULE_IGNORED_FIELD,
                    format!(
                        "Step '{label}': 'vars' is parsed but ignored. Use step-level 'set:' \
                         to write variables from the step result (e.g. set: {{ ctx.total: \"{{{{ result.total }}}}\" }})."
                    ),
                    name.as_deref(),
                    format!("{path}.vars"),
                );
            }
            w.mixed_guard(
                field(step, "when"),
                name.as_deref(),
                &label,
                format!("{path}.when"),
            );
            if let Some(spec) = field(step, "spec").and_then(|v| v.as_mapping()) {
                w.unknown_keys(
                    spec,
                    STEP_SPEC_KEYS,
                    &format!("{path}.spec"),
                    name.as_deref(),
                );
                w.unread_keys(
                    spec,
                    UNREAD_STEP_SPEC,
                    &format!("{path}.spec"),
                    "spec",
                    name.as_deref(),
                );
            }
            if let Some((lp_v, lp)) =
                field(step, "loop").and_then(|v| v.as_mapping().map(|m| (v, m)))
            {
                let lpath = format!("{path}.loop");
                w.unknown_keys(lp, LOOP_KEYS, &lpath, name.as_deref());
                if let Some(c) = field(lp_v, "cursor").and_then(|v| v.as_mapping()) {
                    w.unknown_keys(c, CURSOR_KEYS, &format!("{lpath}.cursor"), name.as_deref());
                }
                if let Some(s) = field(lp_v, "spec") {
                    if let Some(sm) = s.as_mapping() {
                        w.unknown_keys(
                            sm,
                            LOOP_SPEC_KEYS,
                            &format!("{lpath}.spec"),
                            name.as_deref(),
                        );
                        w.unread_keys(
                            sm,
                            UNREAD_LOOP_SPEC,
                            &format!("{lpath}.spec"),
                            "loop.spec",
                            name.as_deref(),
                        );
                    }
                    if let Some(f) = field(s, "frame").and_then(|v| v.as_mapping()) {
                        w.unknown_keys(
                            f,
                            FRAME_KEYS,
                            &format!("{lpath}.spec.frame"),
                            name.as_deref(),
                        );
                        w.unread_keys(
                            f,
                            UNREAD_FRAME,
                            &format!("{lpath}.spec.frame"),
                            "loop.spec.frame",
                            name.as_deref(),
                        );
                    }
                }
            }
            if let Some(tool) = field(step, "tool") {
                w.tool_warnings(tool, &format!("{path}.tool"), name.as_deref());
            }
            if let Some(next) = field(step, "next") {
                w.next_warnings(next, &format!("{path}.next"), name.as_deref(), &label);
            }
        }
    }
    w.0
}

/// Which `PipelineItem` variant serde picks for this item. Asks serde itself
/// (the untagged enum tries `Flat(ToolSpec)` first), so the walker cannot
/// disagree with the parser: `{ kind: { kind: noop } }` is a nested task labeled
/// `kind`, not a flat one. Decoded with every gate open because only the shape
/// matters here (with a gate closed neither variant decodes and the parse fails
/// anyway). Only runs on the warning path.
fn pipeline_item_is_flat(item: &serde_yaml::Value) -> bool {
    let _open = GateScope::enter(ToolKindGates::ALL_ON);
    match serde_yaml::from_value::<PipelineItem>(item.clone()) {
        Ok(PipelineItem::Flat(_)) => true,
        Ok(PipelineItem::Nested(_)) => false,
        // Neither shape decodes, so the parse fails; best effort for the
        // warnings: flat when `kind` is a scalar string, as only then could it be.
        Err(_) => field(item, "kind").is_some_and(|k| k.is_string()),
    }
}

/// Which `EvalEntry` variant serde picks (`Condition` is tried first and needs
/// a string `do`; otherwise the `- else: {...}` wrapper). Same reasoning as
/// [`pipeline_item_is_flat`]. On a decode error, keys the parser hard-rejects
/// in an eval entry ([`eval_key_is_hard_error`], e.g. `!custom do`) do not
/// decide the shape, so the real `else` is not reported as ignored.
fn eval_entry_is_else(entry: &serde_yaml::Value) -> bool {
    match serde_yaml::from_value::<EvalEntry>(entry.clone()) {
        Ok(EvalEntry::Else { .. }) => true,
        Ok(EvalEntry::Condition(_)) => false,
        Err(_) => {
            let has = |name: &str| {
                entry.as_mapping().is_some_and(|m| {
                    m.keys()
                        .any(|k| !eval_key_is_hard_error(k) && outer_key(k) == Some(name))
                })
            };
            has("else") && !has("do")
        }
    }
}

#[derive(Default)]
struct Warnings(Vec<ParseWarning>);

impl Warnings {
    fn push(&mut self, rule: &'static str, message: String, step: Option<&str>, path: String) {
        self.0.push(ParseWarning {
            rule,
            message,
            step: step.map(str::to_string),
            path,
        });
    }

    /// An `ignored_field` warning: `what` parses but no runtime reads it.
    fn ignored(&mut self, step: Option<&str>, path: String, what: &str, why: &str) {
        let at = match step {
            Some(s) => format!("Step '{s}': "),
            None => String::new(),
        };
        self.push(
            RULE_IGNORED_FIELD,
            format!("{at}'{what}' is parsed but ignored: {why}"),
            step,
            path,
        );
    }

    /// `mixed_template_guard` when `when` is a string guard that mixes `{{ }}`
    /// tokens with other text ([`crate::template::is_mixed_template_guard`]).
    /// A non-string `when` is the decoder's business, not this rule's.
    fn mixed_guard(
        &mut self,
        when: Option<&serde_yaml::Value>,
        step: Option<&str>,
        label: &str,
        path: String,
    ) {
        let Some(guard) = when.and_then(|v| v.as_str()) else {
            return;
        };
        if !crate::template::is_mixed_template_guard(guard) {
            return;
        }
        self.push(
            RULE_MIXED_TEMPLATE_GUARD,
            format!(
                "Step '{label}': guard {path} = {guard:?} mixes template tokens with other text. \
                 The runtime renders it and tests the rendered TEXT for truthiness: the comparison \
                 outside the braces is never evaluated, and arbitrary rendered text is truthy unless \
                 it is one of the runtime's false-like spellings (empty, false, 0, no, none, null, \
                 off, {{}}, []), so the guard almost always fires. Write the \
                 whole condition as one expression, e.g. \"{{{{ a == 'false' }}}}\", or without \
                 braces, e.g. \"a == 'false'\". (noetl/server#623; a parse error in a future major.)"
            ),
            step,
            path,
        );
    }

    /// `ignored_field` for each key of `m` listed in `unread`.
    fn unread_keys(
        &mut self,
        m: &serde_yaml::Mapping,
        unread: &[(&str, &str)],
        path: &str,
        display: &str,
        step: Option<&str>,
    ) {
        for (key, why) in unread {
            if m.keys().any(|k| outer_key(k) == Some(*key)) {
                self.ignored(
                    step,
                    format!("{path}.{key}"),
                    &format!("{display}.{key}"),
                    why,
                );
            }
        }
    }

    fn unknown_keys(
        &mut self,
        m: &serde_yaml::Mapping,
        known: &[&str],
        path: &str,
        step: Option<&str>,
    ) {
        self.unknown_keys_except(m, known, &[], path, step);
    }

    fn unknown_keys_except(
        &mut self,
        m: &serde_yaml::Mapping,
        known: &[&str],
        skip: &[&str],
        path: &str,
        step: Option<&str>,
    ) {
        // Derived struct decoders (playbook, step, loop, ...) read a
        // custom-tagged key as its plain string, so here `!custom when` IS
        // `when`: the same `outer_key` rule as every `field` lookup (r12).
        // A complex key here is a hard parse error, not an ignored key, so it
        // gets no warning (`outer_key_is_hard_error`, noetl/server#622).
        let warnable = m.keys().filter(|k| !outer_key_is_hard_error(k));
        self.unknown_keys_by(warnable, known, skip, path, step, outer_key);
    }

    /// Unknown keys of a `tool.eval` entry or its `else` map. Unlike the other
    /// closed structs outside `next`, a custom-tagged scalar key is a hard
    /// parse error here too, so it gets no warning (`eval_key_is_hard_error`).
    fn unknown_eval_keys(
        &mut self,
        m: &serde_yaml::Mapping,
        known: &[&str],
        path: &str,
        step: Option<&str>,
    ) {
        let warnable = m.keys().filter(|k| !eval_key_is_hard_error(k));
        self.unknown_keys_by(warnable, known, &[], path, step, outer_key);
    }

    /// Unknown keys of a `next` map (router, router spec, arc, list entry).
    /// The `next` decoder treats a custom-tagged key as unknown, never as the
    /// canonical key of the same name, so only plain string keys can be known
    /// here and a tagged key is reported with its tag (review r11).
    fn unknown_next_keys(
        &mut self,
        m: &serde_yaml::Mapping,
        known: &[&str],
        skip: &[&str],
        path: &str,
        step: Option<&str>,
    ) {
        self.unknown_keys_by(m.keys(), known, skip, path, step, plain_key);
    }

    /// Unknown keys of a list target, a router arc or the router spec. A
    /// complex or custom-tagged key placed directly on one of these maps is a
    /// hard parse error (owner decision, `KeyChecked` in the decoder), not an
    /// ignored key, so it gets no "is ignored" warning (review r15); the parse
    /// error is the finding. Non-string scalar keys (`1`, `true`, `~`) are
    /// unknown fields to the decoder and still warn. Router-level keys of any
    /// shape go through [`Self::unknown_next_keys`] and always warn.
    fn unknown_member_keys(
        &mut self,
        m: &serde_yaml::Mapping,
        known: &[&str],
        skip: &[&str],
        path: &str,
        step: Option<&str>,
    ) {
        let warnable: serde_yaml::Mapping = m
            .iter()
            .filter(|(k, _)| !next_member_key_is_hard_error(k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        self.unknown_next_keys(&warnable, known, skip, path, step);
    }

    fn unknown_keys_by<'k>(
        &mut self,
        keys: impl Iterator<Item = &'k serde_yaml::Value>,
        known: &[&str],
        skip: &[&str],
        path: &str,
        step: Option<&str>,
        name: fn(&serde_yaml::Value) -> Option<&str>,
    ) {
        for key in keys {
            let k = match name(key) {
                Some(s) if known.contains(&s) || skip.contains(&s) => continue,
                Some(s) => s.to_string(),
                None => serde_yaml::to_string(key)
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default(),
            };
            let full = if path.is_empty() {
                k.clone()
            } else {
                format!("{path}.{k}")
            };
            let at = match step {
                Some(s) => format!("Step '{s}': "),
                None => String::new(),
            };
            self.push(
                RULE_UNKNOWN_KEY,
                format!(
                    "{at}unknown key '{full}' is ignored (not part of the {} grammar). Known keys here: {}",
                    crate::dsl::API_VERSION,
                    known.join(", ")
                ),
                step,
                full,
            );
        }
    }

    /// `tool:` itself is open (ToolSpec flattens `extra`), but its `eval` list is
    /// made of closed structs: a typo there (`exrp:`) silently changes control
    /// flow. Walks a single tool, both pipeline shapes, and workbook task tools.
    fn tool_warnings(&mut self, tool: &serde_yaml::Value, path: &str, step: Option<&str>) {
        match tool {
            serde_yaml::Value::Mapping(_) => {
                if let Some(eval) = field(tool, "eval") {
                    self.eval_warnings(eval, &format!("{path}.eval"), step);
                }
            }
            serde_yaml::Value::Sequence(items) => {
                for (j, item) in items.iter().enumerate() {
                    let Some(m) = item.as_mapping() else { continue };
                    // Flat item `{ name, kind, ... }` or nested `{ <label>: { kind, ... } }`,
                    // decided the way serde decides (a nested label may be `kind`).
                    if pipeline_item_is_flat(item) {
                        if let Some(eval) = field(item, "eval") {
                            self.eval_warnings(eval, &format!("{path}[{j}].eval"), step);
                        }
                    } else {
                        for (label, spec) in m {
                            let label = label.as_str().unwrap_or("?");
                            if let Some(eval) = field(spec, "eval") {
                                self.eval_warnings(
                                    eval,
                                    &format!("{path}[{j}].{label}.eval"),
                                    step,
                                );
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn eval_warnings(&mut self, eval: &serde_yaml::Value, path: &str, step: Option<&str>) {
        self.ignored(step, path.to_string(), path, UNREAD_EVAL);
        let Some(entries) = eval.as_sequence() else {
            return;
        };
        for (k, entry) in entries.iter().enumerate() {
            let Some(em) = entry.as_mapping() else {
                continue;
            };
            let epath = format!("{path}[{k}]");
            if eval_entry_is_else(entry) {
                self.unknown_eval_keys(em, EVAL_ELSE_ENTRY_KEYS, &epath, step);
                if let Some(e) = field(entry, "else").and_then(|v| v.as_mapping()) {
                    self.unknown_eval_keys(e, EVAL_ELSE_KEYS, &format!("{epath}.else"), step);
                }
            } else {
                self.unknown_eval_keys(em, EVAL_CONDITION_KEYS, &epath, step);
            }
        }
    }

    fn next_warnings(
        &mut self,
        next: &serde_yaml::Value,
        path: &str,
        step: Option<&str>,
        label: &str,
    ) {
        match next {
            // Router form: { spec: { mode }, arcs: [ { step, when, set } ] }
            serde_yaml::Value::Mapping(m) => {
                // A target-shaped map (`step` and no `arcs`) is refused as a
                // whole (reviews r9/r10): none of its keys is "ignored", so it
                // gets no warnings; the parse error is the finding (r15).
                if next_field(next, "step").is_some() && next_field(next, "arcs").is_none() {
                    return;
                }
                self.unknown_next_keys(m, ROUTER_KEYS, &[], path, step);
                if let Some(s) = next_field(next, "spec").and_then(|v| v.as_mapping()) {
                    self.unknown_member_keys(
                        s,
                        ROUTER_SPEC_KEYS,
                        &[],
                        &format!("{path}.spec"),
                        step,
                    );
                }
                if let Some(arcs) = next_field(next, "arcs").and_then(|v| v.as_sequence()) {
                    for (j, arc) in arcs.iter().enumerate() {
                        let Some(am) = arc.as_mapping() else { continue };
                        let apath = format!("{path}.arcs[{j}]");
                        self.unknown_member_keys(am, ARC_KEYS, &["args"], &apath, step);
                        self.mixed_guard(
                            next_field(arc, "when"),
                            step,
                            label,
                            format!("{apath}.when"),
                        );
                        if next_field(arc, "args").is_some() {
                            self.push(
                                RULE_IGNORED_FIELD,
                                format!(
                                    "Step '{label}': next.arcs[{j}].args is ignored. Use 'set:' on the arc \
                                     to write variables when it fires."
                                ),
                                step,
                                format!("{apath}.args"),
                            );
                        }
                    }
                }
            }
            // List form: [ "name" | { step, when, args } ]
            serde_yaml::Value::Sequence(items) => {
                for (j, item) in items.iter().enumerate() {
                    let Some(im) = item.as_mapping() else {
                        continue;
                    };
                    let ipath = format!("{path}[{j}]");
                    self.unknown_member_keys(im, TARGET_KEYS, &["set"], &ipath, step);
                    self.mixed_guard(
                        next_field(item, "when"),
                        step,
                        label,
                        format!("{ipath}.when"),
                    );
                    if next_field(item, "set").is_some() {
                        self.push(
                            RULE_IGNORED_FIELD,
                            format!(
                                "Step '{label}': 'set' on a next list entry (next[{j}].set) is ignored. \
                                 Use the router form: next: {{ arcs: [ {{ step, when, set }} ] }}."
                            ),
                            step,
                            format!("{ipath}.set"),
                        );
                    }
                }
            }
            _ => {}
        }
    }
}

/// Reject JSON text in which any object has the same key twice (noetl/server#619).
///
/// [`parse_playbook`] reads YAML through a `serde_yaml::Value` first, which
/// refuses duplicate keys anywhere in the document. Code that decodes a
/// [`Playbook`] straight from JSON (the `system/orchestrate` plug-in's JSON
/// ABI) has no such pass: `serde_json` keeps the last of two keys in a map
/// (`set: {x: 1, x: 2}`, `args`, an unknown key) and a `serde_json::Value`
/// cannot recover the duplicate afterwards. Run this on the same bytes before
/// (or after) decoding them to get the canonical parser's rule on that path.
///
/// Only checks: it builds nothing and never rewrites keys, so key spelling is
/// whatever the decoder reads. Two keys are duplicates when they are equal
/// after JSON unescaping (`"a"` and its `\u`-escaped form), which is how `serde_json`
/// matches them. JSON has no NaN or infinity literal and `serde_json` refuses
/// an out-of-range number (`1e999`), so non-finite floats cannot reach a
/// `next` field on this path. Malformed JSON is reported as a parse error too.
pub fn check_json_duplicate_keys(json: &[u8]) -> ParseResult<()> {
    use serde::de::Deserializer as _;
    let mut de = serde_json::Deserializer::from_slice(json);
    de.deserialize_any(json_dup::Checker)
        .and_then(|()| de.end())
        .map_err(|e| ParseError::Parse(e.to_string()))
}

mod json_dup {
    use std::collections::HashSet;
    use std::fmt;

    use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};

    /// Walks any JSON value, failing on the first object with a repeated key.
    pub(super) struct Checker;

    impl<'de> DeserializeSeed<'de> for Checker {
        type Value = ();
        fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
            d.deserialize_any(Checker)
        }
    }

    impl<'de> Visitor<'de> for Checker {
        type Value = ();

        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("any JSON value")
        }

        fn visit_bool<E: de::Error>(self, _: bool) -> Result<(), E> {
            Ok(())
        }
        fn visit_i64<E: de::Error>(self, _: i64) -> Result<(), E> {
            Ok(())
        }
        fn visit_u64<E: de::Error>(self, _: u64) -> Result<(), E> {
            Ok(())
        }
        fn visit_f64<E: de::Error>(self, _: f64) -> Result<(), E> {
            Ok(())
        }
        fn visit_str<E: de::Error>(self, _: &str) -> Result<(), E> {
            Ok(())
        }
        fn visit_unit<E: de::Error>(self) -> Result<(), E> {
            Ok(())
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
            while seq.next_element_seed(Checker)?.is_some() {}
            Ok(())
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
            let mut seen = HashSet::new();
            while let Some(key) = map.next_key::<String>()? {
                if seen.contains(&key) {
                    return Err(de::Error::custom(format_args!(
                        "duplicate key `{key}` in JSON object"
                    )));
                }
                seen.insert(key);
                map.next_value_seed(Checker)?;
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        /// How many times `playbook_warnings` ran on this thread.
        pub(super) static WARNING_WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    fn walks() -> usize {
        WARNING_WALKS.with(|c| c.get())
    }

    /// Every closed authoring struct and its key list. Checked against the
    /// schema by `known_key_lists_match_the_schema` and against the walker by
    /// `every_closed_struct_location_reports_unknown_keys`.
    const KEY_TABLE: &[(&str, &[&str])] = &[
        ("Playbook", PLAYBOOK_KEYS),
        ("Step", STEP_KEYS),
        ("StepSpec", STEP_SPEC_KEYS),
        ("Loop", LOOP_KEYS),
        ("LoopSpec", LOOP_SPEC_KEYS),
        ("FrameSpec", FRAME_KEYS),
        ("CursorClaim", CURSOR_KEYS),
        ("NextRouter", ROUTER_KEYS),
        ("NextRouterSpec", ROUTER_SPEC_KEYS),
        ("NextArc", ARC_KEYS),
        ("CanonicalNextTarget", TARGET_KEYS),
        ("WorkbookTask", WORKBOOK_TASK_KEYS),
        ("EvalCondition", EVAL_CONDITION_KEYS),
        ("EvalElse", EVAL_ELSE_KEYS),
        ("EvalEntry::{else}", EVAL_ELSE_ENTRY_KEYS),
    ];

    const HEADER: &str = "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata:\n  name: test\n";

    fn doc(body: &str) -> String {
        format!("{HEADER}{body}")
    }

    #[test]
    fn workbook_reference_resolves_to_inline_action() {
        // noetl/ai-meta#59: `tool.kind: workbook` with a `name:` must rewrite the
        // step's tool to the inline action, merging the step's input over the
        // workbook's defaults.
        let yaml = doc(r#"workload:
  temperature_c: 30
workbook:
  - name: compute_flag
    tool:
      kind: python
      input:
        temperature_c: null
      code: "result = {'is_hot': float(temperature_c) >= 25.0}"
workflow:
  - step: start
    tool:
      kind: workbook
      name: compute_flag
      input:
        temperature_c: "{{ temperature_c }}"
"#);
        let playbook = parse_playbook(&yaml).expect("workbook ref must parse");
        let start = playbook.get_step("start").expect("start step present");
        match &start.tool {
            ToolDefinition::Single(spec) => {
                assert_eq!(spec.kind, ToolKind::Python);
                assert_eq!(
                    spec.code.as_deref(),
                    Some("result = {'is_hot': float(temperature_c) >= 25.0}")
                );
                let args = spec.args.as_ref().expect("merged input present");
                assert_eq!(
                    args.get("temperature_c").and_then(|v| v.as_str()),
                    Some("{{ temperature_c }}"),
                    "step's input overrides workbook's default"
                );
            }
            other => panic!("expected ToolDefinition::Single, got {:?}", other),
        }
    }

    #[test]
    fn workbook_reference_unknown_action_errors() {
        let yaml = doc(r#"workbook:
  - name: compute_flag
    tool:
      kind: python
      code: "result = {}"
workflow:
  - step: start
    tool:
      kind: workbook
      name: missing_action
"#);
        let err = parse_playbook(&yaml).unwrap_err();
        assert!(matches!(err, ParseError::Validation(_)));
        assert!(err.message().contains("missing_action"), "{err}");
        assert!(err.message().contains("compute_flag"), "{err}");
    }

    #[test]
    fn workbook_reference_missing_name_errors() {
        let yaml = doc(r#"workbook:
  - name: x
    tool:
      kind: python
      code: "result = {}"
workflow:
  - step: start
    tool:
      kind: workbook
"#);
        let err = parse_playbook(&yaml).unwrap_err();
        assert!(err.message().contains("requires a 'name'"), "{err}");
    }

    #[test]
    fn yaml_and_shape_errors_are_parse_errors() {
        assert!(matches!(
            parse_playbook("a: [unclosed").unwrap_err(),
            ParseError::Parse(_)
        ));
        // Missing `tool:` on a step: does not deserialise.
        let err = parse_playbook(&doc("workflow:\n  - step: start\n")).unwrap_err();
        assert!(matches!(err, ParseError::Parse(_)), "{err:?}");
    }

    #[test]
    fn semantic_rules_are_validation_errors_with_the_server_messages() {
        let cases = [
            (
                "apiVersion: noetl.io/v1\nkind: Playbook\nmetadata:\n  name: t\nworkflow:\n  - step: start\n    tool: { kind: noop }\n".to_string(),
                "Unsupported API version: noetl.io/v1. Expected noetl.io/v2",
            ),
            (
                "apiVersion: noetl.io/v2\nkind: Workflow\nmetadata:\n  name: t\nworkflow:\n  - step: start\n    tool: { kind: noop }\n".to_string(),
                "Invalid kind: Workflow. Expected Playbook",
            ),
            (
                doc("workflow:\n  - step: begin\n    tool: { kind: noop }\n"),
                "Workflow must have a step named 'start'",
            ),
            (
                doc("workflow:\n  - step: start\n    tool: { kind: noop }\n  - step: start\n    tool: { kind: noop }\n"),
                "Duplicate step name: start",
            ),
            (
                doc("workflow:\n  - step: start\n    tool: { kind: noop }\n    next:\n      - step: nonexistent\n"),
                "Step 'start' references unknown step 'nonexistent' in next",
            ),
            (
                doc("workflow:\n  - step: start\n    tool: { kind: noop }\n    next:\n      arcs:\n        - step: nowhere\n"),
                "Step 'start' references unknown step 'nowhere' in next.arcs",
            ),
            (
                doc("workflow:\n  - step: start\n    tool: []\n"),
                "Step 'start': tool pipeline must have at least one task",
            ),
            (
                doc("workflow:\n  - step: start\n    tool:\n      kind: noop\n      eval:\n        - expr: \"{{ x }}\"\n          do: explode\n"),
                "Step 'start': eval[0] has invalid action 'explode'. Valid: [\"continue\", \"retry\", \"break\", \"jump\", \"fail\"]",
            ),
            (
                doc("workflow:\n  - step: start\n    tool:\n      - a:\n          kind: noop\n          eval:\n            - else:\n                do: explode\n"),
                "Step 'start': tool[].a.eval[0] else has invalid action 'explode'. Valid: [\"continue\", \"retry\", \"break\", \"jump\", \"fail\"]",
            ),
            (
                doc("workflow:\n  - step: start\n    loop:\n      iterator: item\n    tool: { kind: noop }\n"),
                "Step 'start': loop requires `in:` (the collection expression) for mode=Sequential",
            ),
            (
                doc("workflow:\n  - step: start\n    loop:\n      iterator: item\n      spec: { mode: cursor }\n    tool: { kind: noop }\n"),
                "Step 'start': loop.spec.mode=cursor requires a loop.cursor block with a claim query",
            ),
        ];
        for (yaml, want) in cases {
            match parse_playbook(&yaml) {
                Err(ParseError::Validation(m)) => assert_eq!(m, want),
                other => panic!("expected Validation({want:?}), got {other:?}"),
            }
        }
    }

    #[test]
    fn case_blocks_are_rejected() {
        let yaml = doc(r#"workflow:
  - step: start
    tool:
      kind: python
      code: return {}
    case:
      - when: "{{ result.value > 5 }}"
        then:
          - next:
              step: high
"#);
        let err = parse_playbook(&yaml).unwrap_err();
        assert!(matches!(err, ParseError::Validation(_)));
        assert!(err
            .message()
            .starts_with("Step 'start': 'case' blocks are not allowed"));
    }

    #[test]
    fn canonical_shapes_parse_cleanly_without_warnings() {
        let yaml = doc(r#"workload:
  items: [1, 2]
workflow:
  - step: start
    desc: entry
    when: "{{ workload.enabled }}"
    spec: { next_mode: exclusive }
    loop:
      in: "{{ workload.items }}"
      iterator: item
      spec: { mode: parallel }
    tool:
      - fetch:
          kind: http
          url: "https://api.example.com"
          method: GET
      - transform:
          kind: python
          code: "result = {}"
    set:
      ctx.seen: "{{ result }}"
    next:
      spec: { mode: exclusive }
      arcs:
        - step: high
          when: "{{ start.value > 5 }}"
          set: { flag: true }
        - step: low
  - step: high
    tool: { kind: noop }
    next:
      - step: low
        when: "{{ true }}"
        args: { a: 1 }
  - step: low
    tool: { kind: noop }
"#);
        let parsed = parse_playbook_with(&yaml, &ParseOptions::default()).expect("parses");
        assert!(parsed.warnings.is_empty(), "{:#?}", parsed.warnings);
    }

    /// Review r16: a custom-tagged *string* in `step`/`when`/`mode` keeps the
    /// r10 behaviour (tag dropped), but a custom tag cannot turn a non-string
    /// scalar into a string. The untagged type cases (YAML and JSON) are in
    /// `tests/schema_parity.rs`.
    #[test]
    fn tagged_next_member_values_must_still_be_strings() {
        let pb = |next: &str| {
            doc(&format!(
                "workflow:\n  - step: start\n    tool: {{ kind: noop }}\n    next: {next}\n  - step: end\n    tool: {{ kind: noop }}\n"
            ))
        };
        for ok in [
            "[{step: !custom end}]",
            "[{step: end, when: !custom x}]",
            "{arcs: [{step: !custom end, when: !custom x}]}",
            "{spec: {mode: !custom inclusive}, arcs: [{step: end}]}",
        ] {
            parse_playbook(&pb(ok)).unwrap_or_else(|e| panic!("{ok}: {e}"));
        }
        for bad in [
            "[{step: end, when: !custom false}]",
            "{arcs: [{step: end, when: !custom 1}]}",
            "{spec: {mode: !custom 1}, arcs: [{step: end}]}",
        ] {
            match parse_playbook(&pb(bad)) {
                Err(ParseError::Parse(m)) => {
                    assert!(m.contains("untagged enum NextSpec"), "{bad}: {m}")
                }
                other => panic!("{bad}: expected a parse error, got {other:?}"),
            }
        }
    }

    /// Review r3: a sequence must never decode positionally into `NextRouter`.
    /// Before the shape-dispatching `Deserialize`, `next: [{}, []]` became a
    /// router with no arcs: no error, no warning, no successor dispatched.
    #[test]
    fn malformed_next_sequences_are_errors_not_empty_routers() {
        for bad in [
            "[{}, []]",
            "[{}]",
            "[{mode: exclusive}, []]",
            "[{spec: {mode: exclusive}}, [{step: end}]]",
            "[null, null]",
            "[1, 2]",
            "[[end]]",
            "[{step: end}, end]",
            "[[end, \"{{ true }}\"]]",
            "{arcs: [[end]]}",
            "{arcs: [{step: end}, [end]]}",
            "{spec: [exclusive], arcs: [{step: end}]}",
            "7",
            "true",
        ] {
            let yaml = doc(&format!(
                "workflow:\n  - step: start\n    tool: {{ kind: noop }}\n    next: {bad}\n  - step: end\n    tool: {{ kind: noop }}\n"
            ));
            match parse_playbook(&yaml) {
                Err(ParseError::Parse(m)) => assert!(
                    m.contains("did not match any variant of untagged enum NextSpec"),
                    "{bad}: {m}"
                ),
                other => panic!("next: {bad} must be a parse error, got {other:?}"),
            }
            assert!(
                parse_playbook_with(&yaml, &ParseOptions::default()).is_err(),
                "{bad}"
            );
        }
    }

    /// Reviews r9/r10: a map shaped like a single target (`step` and no
    /// `arcs`, with or without `spec`) used to decode as a router with no
    /// arcs, which validates clean and ends the run without dispatching `end`
    /// (origin/main at 0.2.0 does the same). It is now a parse error with
    /// migration guidance, on the playbook path and on a direct decode.
    #[test]
    fn target_shaped_next_maps_are_errors_not_empty_routers() {
        for bad in [
            "{step: end}",
            "{step: end, when: \"{{ true }}\"}",
            "{step: end, args: {a: 1}}",
            "{step: end, ext: 1}",
            "{step: [end]}",
            "{step: null}",
            // r10: `spec` does not make it a router; only `arcs` does.
            "{step: end, spec: {mode: exclusive}}",
            "{step: end, spec: {mode: inclusive}, when: \"{{ true }}\"}",
            "{step: end, spec: null}",
            "{step: end, spec: {}}",
        ] {
            let yaml = doc(&format!(
                "workflow:\n  - step: start\n    tool: {{ kind: noop }}\n    next: {bad}\n  - step: end\n    tool: {{ kind: noop }}\n"
            ));
            for res in [
                parse_playbook(&yaml),
                parse_playbook_with(&yaml, &ParseOptions::default()).map(|p| p.playbook),
            ] {
                match res {
                    Err(ParseError::Parse(m)) => {
                        assert!(
                            m.contains("`next` is a map with `step` but no `arcs`"),
                            "{bad}: {m}"
                        );
                        assert!(m.contains("next: [{step: end}]"), "{bad}: {m}");
                        assert!(m.contains("next: {arcs: [{step: end}]}"), "{bad}: {m}");
                    }
                    other => panic!("next: {bad} must be a parse error, got {other:?}"),
                }
            }
            let err = serde_yaml::from_str::<NextSpec>(bad).expect_err(bad);
            assert!(err.to_string().contains("no `arcs`"), "{bad}: {err}");
        }
        // A router that has `arcs` is not target-shaped: a stray `step`
        // beside it stays an unknown key (a warning), as before.
        for ok in [
            "{step: end, arcs: [{step: end}]}",
            "{step: end, spec: {mode: exclusive}, arcs: [{step: end}]}",
            "{step: end, spec: null, arcs: [{step: end}]}",
        ] {
            let yaml = doc(&format!(
                "workflow:\n  - step: start\n    tool: {{ kind: noop }}\n    next: {ok}\n  - step: end\n    tool: {{ kind: noop }}\n"
            ));
            let parsed = parse_playbook_with(&yaml, &ParseOptions::default()).expect(ok);
            assert!(
                parsed
                    .warnings
                    .iter()
                    .any(|w| w.path == "workflow[0].next.step"),
                "{ok}: {:#?}",
                parsed.warnings
            );
        }
        // The list and router spellings the message recommends both parse.
        for good in ["[{step: end}]", "{arcs: [{step: end}]}"] {
            let yaml = doc(&format!(
                "workflow:\n  - step: start\n    tool: {{ kind: noop }}\n    next: {good}\n  - step: end\n    tool: {{ kind: noop }}\n"
            ));
            parse_playbook(&yaml).expect(good);
        }
    }

    /// Every valid `next` form still decodes to its variant after the
    /// shape-dispatching `Deserialize` (and an empty list is still `Targets`).
    #[test]
    fn every_valid_next_form_decodes_to_its_variant() {
        type IsVariant = fn(&NextSpec) -> bool;
        let cases: &[(&str, IsVariant)] = &[
            ("end", |n| matches!(n, NextSpec::Single(s) if s == "end")),
            ("[end]", |n| matches!(n, NextSpec::List(l) if l == &["end"])),
            (
                "[{step: end, when: \"{{ true }}\"}]",
                |n| matches!(n, NextSpec::Targets(t) if t.len() == 1 && t[0].step == "end"),
            ),
            ("[]", |n| matches!(n, NextSpec::Targets(t) if t.is_empty())),
            (
                "{arcs: [{step: end}]}",
                |n| matches!(n, NextSpec::Router(r) if r.arcs.len() == 1 && r.spec.is_none()),
            ),
            (
                "{spec: {mode: inclusive}, arcs: [{step: end}]}",
                |n| matches!(n, NextSpec::Router(r) if r.arcs.len() == 1 && r.spec.is_some()),
            ),
            (
                "{}",
                |n| matches!(n, NextSpec::Router(r) if r.arcs.is_empty()),
            ),
        ];
        for (form, ok) in cases {
            let yaml = doc(&format!(
                "workflow:\n  - step: start\n    tool: {{ kind: noop }}\n    next: {form}\n  - step: end\n    tool: {{ kind: noop }}\n"
            ));
            let pb = parse_playbook(&yaml).unwrap_or_else(|e| panic!("{form}: {e:?}"));
            let next = pb.workflow[0].next.as_ref().expect("next");
            assert!(ok(next), "next: {form} decoded as {next:?}");
        }
        // The JSON path (the server re-reads stored playbooks) agrees.
        let n: NextSpec = serde_json::from_str(r#"[{"step":"end"}]"#).unwrap();
        assert!(matches!(n, NextSpec::Targets(_)));
        assert!(serde_json::from_str::<NextSpec>(r#"[{}, []]"#).is_err());
    }

    fn with_next(next: &str) -> String {
        doc(&format!(
            "workflow:\n  - step: start\n    tool: {{ kind: noop }}\n    next: {next}\n  - step: end\n    tool: {{ kind: noop }}\n"
        ))
    }

    /// Review r4: a non-finite float in a retained `next` field is a named
    /// parse error, not a silent `null` (`when: .nan` was an unconditional
    /// transition; `.nan` in `args`/`set`/`spec` vanished).
    #[test]
    fn non_finite_floats_in_retained_next_fields_are_rejected() {
        let positions: &[(&str, &str)] = &[
            // list form
            ("[{step: end, when: NF}]", "next[0].when"),
            ("[{step: end, args: {x: NF}}]", "next[0].args.x"),
            (
                "[{step: end, args: {x: [1, {y: NF}]}}]",
                "next[0].args.x[1].y",
            ),
            ("[{step: end, args: {x: !t NF}}]", "next[0].args.x"),
            ("[{step: NF}]", "next[0].step"),
            ("[NF]", "next[0]"),
            ("NF", "next"),
            // router form
            ("{spec: NF, arcs: [{step: end}]}", "next.spec"),
            ("{spec: {mode: NF}, arcs: [{step: end}]}", "next.spec.mode"),
            ("{arcs: NF}", "next.arcs"),
            ("{arcs: [NF]}", "next.arcs[0]"),
            ("{arcs: [{step: end, when: NF}]}", "next.arcs[0].when"),
            ("{arcs: [{step: end, set: {x: NF}}]}", "next.arcs[0].set.x"),
            (
                "{arcs: [{step: end, set: {x: {y: [NF]}}}]}",
                "next.arcs[0].set.x.y[0]",
            ),
            ("{arcs: [{step: end, set: NF}]}", "next.arcs[0].set"),
        ];
        for nf in [
            ".nan", ".NaN", ".NAN", ".inf", "+.inf", "-.inf", ".Inf", "-.INF", "+.INF",
        ] {
            for (form, path) in positions {
                let next = form.replace("NF", nf);
                let yaml = with_next(&next);
                for res in [
                    parse_playbook(&yaml).map(|_| ()),
                    parse_playbook_with(&yaml, &ParseOptions::default()).map(|_| ()),
                ] {
                    match res {
                        Err(ParseError::Parse(m)) => assert!(
                            m.starts_with(&format!("Step 'start': {path} is a non-finite float")),
                            "next: {next}: {m}"
                        ),
                        other => panic!("next: {next} must be rejected, got {other:?}"),
                    }
                }
            }
        }
        // Quoted, it is just a string.
        let pb = parse_playbook(&with_next("[{step: end, args: {x: \".nan\"}}]")).unwrap();
        let Some(NextSpec::Targets(t)) = &pb.workflow[0].next else {
            panic!("targets")
        };
        assert_eq!(t[0].args.as_ref().unwrap()["x"], serde_json::json!(".nan"));
    }

    /// The non-finite check stays out of unknown and ignored fields: those
    /// still parse with only a warning.
    #[test]
    fn non_finite_floats_in_unknown_or_ignored_next_fields_only_warn() {
        let cases: &[(&str, &str)] = &[
            (
                "{arcs: [{step: end, args: {x: .nan}}]}",
                "next.arcs[0].args",
            ),
            ("{arcs: [{step: end, args: .inf}]}", "next.arcs[0].args"),
            (
                "{arcs: [{step: end, extension: .nan}]}",
                "next.arcs[0].extension",
            ),
            ("{arcs: [{step: end}], extension: -.inf}", "next.extension"),
            (
                "{spec: {mode: exclusive, extension: .nan}, arcs: [{step: end}]}",
                "next.spec.extension",
            ),
            ("[{step: end, set: {x: .nan}}]", "next[0].set"),
            ("[{step: end, extension: .NaN}]", "next[0].extension"),
        ];
        for (next, path) in cases {
            let parsed = parse_playbook_with(&with_next(next), &ParseOptions::default())
                .unwrap_or_else(|e| panic!("next: {next}: {e:?}"));
            let paths: Vec<&str> = parsed.warnings.iter().map(|w| w.path.as_str()).collect();
            assert_eq!(paths, vec![format!("workflow[0].{path}")], "next: {next}");
            parse_playbook(&with_next(next)).unwrap_or_else(|e| panic!("next: {next}: {e:?}"));
        }
    }

    /// Non-string scalar keys in `args`/`set` keep their source spelling
    /// (as at r3): `True` is not `true`, `~` is not `null`, `0x1` is not `1`.
    #[test]
    fn next_scalar_keys_keep_their_spelling() {
        let pb = parse_playbook(&with_next(
            "{arcs: [{step: end, set: {True: a, ~: b, 0x1: c}}]}",
        ))
        .unwrap();
        let Some(NextSpec::Router(r)) = &pb.workflow[0].next else {
            panic!("router")
        };
        let set = serde_json::to_value(&r.arcs[0].set_vars).unwrap();
        let mut keys: Vec<String> = set.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, vec!["0x1", "True", "~"]);

        let pb =
            parse_playbook(&with_next("[{step: end, args: {True: a, ~: b, 0x1: c}}]")).unwrap();
        let Some(NextSpec::Targets(t)) = &pb.workflow[0].next else {
            panic!("targets")
        };
        let mut keys: Vec<&str> = t[0]
            .args
            .as_ref()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort();
        assert_eq!(keys, vec!["0x1", "True", "~"]);
    }

    /// Review r8: legal YAML that JSON cannot represent, inside an unknown key
    /// or an ignored field (`arcs[].args`, list-entry `set`), parses with only
    /// the warning. A complex key (`? [a, b]: 1`) there also parses on
    /// origin/main (crates.io 0.2.0); the `serde_json::Value` buffer had made
    /// it a hard error. Tagged values (`!custom`) failed on main too (serde's
    /// untagged buffer rejects enum input); they now skip like any other
    /// ignored value.
    #[test]
    fn complex_keys_and_tags_in_unknown_or_ignored_next_fields_only_warn() {
        let cases: &[(&str, &str)] = &[
            (
                "{arcs: [{step: end, args: {? [a, b]: 1}}]}",
                "next.arcs[0].args",
            ),
            (
                "{arcs: [{step: end, args: {x: {? {k: v}: [1]}}}]}",
                "next.arcs[0].args",
            ),
            (
                "{arcs: [{step: end, extension: {? [a, b]: 1}}]}",
                "next.arcs[0].extension",
            ),
            (
                "{arcs: [{step: end}], extension: {? {k: v}: 1}}",
                "next.extension",
            ),
            (
                "{spec: {mode: exclusive, extension: {? [a]: 1}}, arcs: [{step: end}]}",
                "next.spec.extension",
            ),
            ("[{step: end, set: {? [a, b]: 1}}]", "next[0].set"),
            (
                "[{step: end, extension: {? [a, b]: 1}}]",
                "next[0].extension",
            ),
            (
                "{arcs: [{step: end, args: !custom {x: 1}}]}",
                "next.arcs[0].args",
            ),
            (
                "{arcs: [{step: end, args: {x: !custom y}}]}",
                "next.arcs[0].args",
            ),
            (
                "{arcs: [{step: end}], extension: !custom 1}",
                "next.extension",
            ),
            ("[{step: end, set: !custom x}]", "next[0].set"),
        ];
        for (next, path) in cases {
            let parsed = parse_playbook_with(&with_next(next), &ParseOptions::default())
                .unwrap_or_else(|e| panic!("next: {next}: {e:?}"));
            let paths: Vec<&str> = parsed.warnings.iter().map(|w| w.path.as_str()).collect();
            assert_eq!(paths, vec![format!("workflow[0].{path}")], "next: {next}");
            let pb = parse_playbook(&with_next(next)).unwrap_or_else(|e| panic!("{next}: {e:?}"));
            let step = match pb.workflow[0].next.as_ref().expect("next") {
                NextSpec::Router(r) => r.arcs[0].step.clone(),
                NextSpec::Targets(t) => t[0].step.clone(),
                other => panic!("next: {next} decoded as {other:?}"),
            };
            assert_eq!(step, "end", "next: {next}");
        }
    }

    /// Review r15: the warning walker (what `/api/dsl/validate` reports beside
    /// the parse finding) must not call a hard-rejected key "ignored": a
    /// complex or custom-tagged key directly on a list target, an arc or the
    /// router spec, and every key of a target-shaped map, give no warning.
    /// Non-string scalar keys there, and router-level keys of any shape, still
    /// warn.
    #[test]
    fn hard_rejected_next_keys_get_no_ignored_warning() {
        let next_warnings = |next: &str| -> Vec<String> {
            let yaml = doc(&format!(
                "workflow:\n  - step: start\n    tool: {{ kind: noop }}\n    next: {next}\n  - step: end\n    tool: {{ kind: noop }}\n"
            ));
            let value: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
            playbook_warnings(&value)
                .into_iter()
                .map(|w| w.path)
                .collect()
        };
        for bad in [
            "[{step: end, !custom ext: 1}]",
            "[{step: end, ? [a, b]: 1}]",
            "[{step: end, ? {a: 1}: 1}]",
            "{arcs: [{step: end, !custom ext: 1}]}",
            "{arcs: [{step: end, ? [a, b]: 1}]}",
            "{spec: {mode: exclusive, !custom ext: 1}, arcs: [{step: end}]}",
            "{spec: {mode: exclusive, ? [a, b]: 1}, arcs: [{step: end}]}",
            "{step: end}",
            "{step: end, when: \"{{ true }}\", ext: 1}",
            "{step: end, spec: {mode: exclusive, ext: 1}}",
        ] {
            assert!(parse_playbook(&doc(&format!(
                "workflow:\n  - step: start\n    tool: {{ kind: noop }}\n    next: {bad}\n  - step: end\n    tool: {{ kind: noop }}\n"
            )))
            .is_err());
            assert_eq!(next_warnings(bad), Vec::<String>::new(), "{bad}");
        }
        for (warn, path) in [
            ("[{step: end, 1: x}]", "workflow[0].next[0].1"),
            ("[{step: end, ext: 1}]", "workflow[0].next[0].ext"),
            (
                "{arcs: [{step: end, ext: 1}]}",
                "workflow[0].next.arcs[0].ext",
            ),
            (
                "{arcs: [{step: end}], !custom ext: 1}",
                "workflow[0].next.!custom ext",
            ),
            ("{step: end, arcs: [{step: end}]}", "workflow[0].next.step"),
        ] {
            assert_eq!(next_warnings(warn), vec![path.to_string()], "{warn}");
        }
    }

    /// Review r10, owner decision: a complex (`? [a, b]: 1`) or custom-tagged
    /// (`!custom k: 1`) key placed DIRECTLY on a list target, a router arc or
    /// a router spec is a hard error, same as origin/main (whose untagged
    /// buffer refused both). This is the first of two exceptions to warn-only
    /// unknown keys; the second, complex keys on closed structs outside
    /// `next`, is pinned by
    /// `complex_keys_on_closed_structs_outside_next_are_errors_without_warnings`
    /// (noetl/server#622). Before r10 a custom-tagged key there was accepted, and
    /// `!custom when: x` silently set `when` (see `KeyChecked`). Such keys
    /// inside an unknown or ignored value only warn (test above), and directly
    /// on the router map itself they are skipped like any unknown key (the
    /// router key visitor accepts every key shape), pinned here as the
    /// contrast, with core-tagged and non-string scalar keys.
    #[test]
    fn complex_or_tagged_keys_directly_on_targets_arcs_and_specs_are_errors() {
        for bad in [
            // List target.
            "[{step: end, ? [a, b]: 1}]",
            "[{step: end, ? {k: v}: 1}]",
            "[{step: end, !custom k: 1}]",
            "[{step: end, !custom when: \"{{ true }}\"}]",
            "[{!custom step: end}]",
            // Router arc.
            "{arcs: [{step: end, ? [a, b]: 1}]}",
            "{arcs: [{step: end, ? {k: v}: 1}]}",
            "{arcs: [{step: end, !custom k: 1}]}",
            "{arcs: [{step: end, !custom when: \"{{ true }}\"}]}",
            // Router spec.
            "{spec: {mode: exclusive, ? [a]: 1}, arcs: [{step: end}]}",
            "{spec: {? {k: v}: 1}, arcs: [{step: end}]}",
            "{spec: {mode: exclusive, !custom k: 1}, arcs: [{step: end}]}",
            "{spec: {!custom mode: inclusive}, arcs: [{step: end}]}",
        ] {
            let yaml = with_next(bad);
            match parse_playbook(&yaml) {
                Err(ParseError::Parse(_)) => {}
                other => panic!("next: {bad} must be a parse error, got {other:?}"),
            }
            match parse_playbook_with(&yaml, &ParseOptions::default()) {
                Err(ParseError::Parse(_)) => {}
                other => panic!("next: {bad} must be a parse error (with), got {other:?}"),
            }
            assert!(serde_yaml::from_str::<NextSpec>(bad).is_err(), "{bad}");
        }
        // Contrast: directly on the router map, any key shape is an unknown
        // key and the playbook parses.
        for ok in [
            "{arcs: [{step: end}], ? [a, b]: 1}",
            "{arcs: [{step: end}], !custom k: 1}",
        ] {
            let pb = parse_playbook(&with_next(ok)).unwrap_or_else(|e| panic!("{ok}: {e:?}"));
            assert!(
                matches!(pb.workflow[0].next.as_ref(), Some(NextSpec::Router(r)) if r.arcs.len() == 1),
                "{ok}"
            );
            parse_playbook_with(&with_next(ok), &ParseOptions::default())
                .unwrap_or_else(|e| panic!("{ok} (with): {e:?}"));
        }
        // Contrast: a core-tagged string key is a plain key, and a non-string
        // scalar key is an unknown key (a warning). Neither ever fills a
        // field: origin/main read `1: x` as field #1 (`when`).
        for (ok, path) in [
            ("[{step: end, !!str k: 1}]", "next[0].k"),
            ("[{step: end, 1: x}]", "next[0].1"),
            ("[{step: end, true: x}]", "next[0].true"),
            ("{arcs: [{step: end, 1: x}]}", "next.arcs[0].1"),
            ("{spec: {0: x}, arcs: [{step: end}]}", "next.spec.0"),
        ] {
            let parsed = parse_playbook_with(&with_next(ok), &ParseOptions::default())
                .unwrap_or_else(|e| panic!("{ok}: {e:?}"));
            let paths: Vec<&str> = parsed.warnings.iter().map(|w| w.path.as_str()).collect();
            assert_eq!(paths, vec![format!("workflow[0].{path}")], "{ok}");
            match parsed.playbook.workflow[0].next.as_ref().expect("next") {
                NextSpec::Targets(t) => assert_eq!(t[0].when, None, "{ok}"),
                NextSpec::Router(r) => {
                    assert_eq!(r.arcs[0].when, None, "{ok}");
                    assert_eq!(r.spec.as_ref().and_then(|s| s.mode.clone()), None, "{ok}");
                }
                other => panic!("{ok}: {other:?}"),
            }
        }
    }

    /// noetl/server#622, owner decision: a complex key (`? [a, b]: 1`,
    /// `? {k: v}: 1`, `? !custom [a, b]: 1`) on a closed struct OUTSIDE `next`
    /// stays a hard parse error ("invalid type: ..., expected field
    /// identifier"), the second exception to warn-only unknown keys. The
    /// warning walker must not also call it an ignored `unknown_key`: the
    /// parse error is the only verdict. A custom-tagged scalar key there is
    /// read as its plain name and still only warns, except in `tool.eval`
    /// entries, where it is a hard parse error with no warning either (review
    /// r2, `eval_key_is_hard_error`). YAML, not JSON: JSON cannot spell a
    /// complex key.
    #[test]
    fn complex_keys_on_closed_structs_outside_next_are_errors_without_warnings() {
        const TEMPLATE: &str = "apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: t
@PB@workbook:
  - {name: wb, tool: {kind: noop, eval: [{expr: \"{{ x }}\", do: continue@WEV@}, {else: {do: continue@WEI@}@WEE@}]}@WB@}
workflow:
  - step: start
    spec: {next_mode: exclusive@SS@}
    loop: {in: \"{{ [1] }}\", iterator: i, spec: {mode: sequential, frame: {max_rows: 1@FR@}@LS@}@LP@}
    tool: {kind: noop, eval: [{expr: \"{{ x }}\", do: continue@EV@}, {else: {do: continue@EI@}@EE@}]}
    next: [{step: flat}]
@ST@  - step: flat
    tool: [{name: a, kind: noop, eval: [{expr: \"{{ x }}\", do: continue@FV@}, {else: {do: continue@FI@}@FE@}]}]
    next: [{step: nested}]
  - step: nested
    tool: [{lbl: {kind: noop, eval: [{expr: \"{{ x }}\", do: continue@NV@}, {else: {do: continue@NI@}@NE@}]}}]
    next: [{step: kind_label}]
  - step: kind_label
    tool: [{kind: {kind: noop, eval: [{expr: \"{{ x }}\", do: continue@KV@}, {else: {do: continue@KI@}@KE@}]}}]
    next: [{step: cursor}]
  - step: cursor
    loop: {iterator: r, cursor: {claim: select 1@CU@}, spec: {mode: cursor}}
    tool: {kind: noop}
";
        // (marker, indentation for a block map or None for a flow map, path)
        let sites: &[(&str, Option<&str>, &str)] = &[
            ("@PB@", Some(""), ""),
            ("@ST@", Some("    "), "workflow[0]"),
            ("@SS@", None, "workflow[0].spec"),
            ("@LP@", None, "workflow[0].loop"),
            ("@LS@", None, "workflow[0].loop.spec"),
            ("@FR@", None, "workflow[0].loop.spec.frame"),
            ("@CU@", None, "workflow[4].loop.cursor"),
            ("@WB@", None, "workbook[0]"),
            ("@WEV@", None, "workbook[0].tool.eval[0]"),
            ("@WEE@", None, "workbook[0].tool.eval[1]"),
            ("@WEI@", None, "workbook[0].tool.eval[1].else"),
            ("@EV@", None, "workflow[0].tool.eval[0]"),
            ("@EE@", None, "workflow[0].tool.eval[1]"),
            ("@EI@", None, "workflow[0].tool.eval[1].else"),
            ("@FV@", None, "workflow[1].tool[0].eval[0]"),
            ("@FE@", None, "workflow[1].tool[0].eval[1]"),
            ("@FI@", None, "workflow[1].tool[0].eval[1].else"),
            ("@NV@", None, "workflow[2].tool[0].lbl.eval[0]"),
            ("@NE@", None, "workflow[2].tool[0].lbl.eval[1]"),
            ("@NI@", None, "workflow[2].tool[0].lbl.eval[1].else"),
            ("@KV@", None, "workflow[3].tool[0].kind.eval[0]"),
            ("@KE@", None, "workflow[3].tool[0].kind.eval[1]"),
            ("@KI@", None, "workflow[3].tool[0].kind.eval[1].else"),
        ];
        let render = |at: &str, block: &str, flow: &str| -> String {
            let mut yaml = TEMPLATE.to_string();
            for (marker, indent, _) in sites {
                let with = match (*marker == at, indent) {
                    (false, _) => String::new(),
                    (true, Some(indent)) => {
                        block.lines().map(|l| format!("{indent}{l}\n")).collect()
                    }
                    (true, None) => format!(", {flow}"),
                };
                yaml = yaml.replace(marker, &with);
            }
            yaml
        };
        let warnings_of = |yaml: &str| -> Vec<(&'static str, String)> {
            let value: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
            playbook_warnings(&value)
                .into_iter()
                .map(|w| (w.rule, w.path))
                .collect()
        };

        let base = render("", "", "");
        let base_warnings = parse_playbook_with(&base, &ParseOptions::default())
            .unwrap_or_else(|e| panic!("base document must parse: {e:?}\n{base}"))
            .warnings
            .into_iter()
            .map(|w| (w.rule, w.path))
            .collect::<Vec<_>>();
        assert!(
            base_warnings.iter().all(|(r, _)| *r != RULE_UNKNOWN_KEY),
            "{base_warnings:?}"
        );

        let complex: &[(&str, &str)] = &[
            ("? [a, b]\n: 1", "? [a, b]: 1"),
            ("? {k: v}\n: 1", "? {k: v}: 1"),
            ("? !custom [a, b]\n: 1", "? !custom [a, b]: 1"),
        ];
        for (marker, _, path) in sites {
            for (block, flow) in complex {
                let yaml = render(marker, block, flow);
                for r in [
                    parse_playbook(&yaml),
                    parse_playbook_with(&yaml, &ParseOptions::default()).map(|p| p.playbook),
                ] {
                    match r {
                        Err(ParseError::Parse(_)) => {}
                        other => panic!(
                            "{flow} at '{path}' must be a parse error, got {other:?}\n{yaml}"
                        ),
                    }
                }
                // Only the warnings the clean document has: nothing that
                // calls the complex key ignored.
                assert_eq!(
                    warnings_of(&yaml),
                    base_warnings,
                    "{flow} at '{path}'\n{yaml}"
                );
            }

            // Contrast: a custom-tagged scalar key is read as its plain name,
            // an unknown key that parses and warns. Not inside `tool` (a
            // single tool or a pipeline item), which decodes through serde's
            // untagged buffer: that refuses any custom tag ("untagged and
            // internally tagged enums do not support enum input"), unchanged
            // here and not part of #622. Being a hard error there, it must
            // not also be called ignored (review r2): only the base warnings,
            // for an unknown name and for a known one (`!custom do`).
            let yaml = render(marker, "!custom zz_unknown: 1", "!custom zz_unknown: 1");
            if path.contains(".tool") {
                for tagged in ["!custom zz_unknown: 1", "!custom do: continue"] {
                    let yaml = render(marker, tagged, tagged);
                    for r in [
                        parse_playbook(&yaml),
                        parse_playbook_with(&yaml, &ParseOptions::default()).map(|p| p.playbook),
                    ] {
                        assert!(
                            matches!(r, Err(ParseError::Parse(_))),
                            "{tagged} at '{path}': {r:?}"
                        );
                    }
                    assert_eq!(warnings_of(&yaml), base_warnings, "{tagged} at '{path}'");
                }
                continue;
            }
            let parsed = parse_playbook_with(&yaml, &ParseOptions::default())
                .unwrap_or_else(|e| panic!("tagged scalar key at '{path}': {e:?}\n{yaml}"));
            let want = if path.is_empty() {
                "zz_unknown".to_string()
            } else {
                format!("{path}.zz_unknown")
            };
            let unknown: Vec<(&str, &str, bool)> = parsed
                .warnings
                .iter()
                .filter(|w| w.rule == RULE_UNKNOWN_KEY)
                .map(|w| (w.rule, w.path.as_str(), w.message.contains("is ignored")))
                .collect();
            assert_eq!(
                unknown,
                vec![(RULE_UNKNOWN_KEY, want.as_str(), true)],
                "tagged scalar key at '{path}'"
            );
        }
    }

    /// Review r11: a custom-tagged router key (`!custom spec`, `!custom arcs`)
    /// is not the key `spec`/`arcs`. The decoder skips it as unknown, so the
    /// warning walker reports it as an unknown key (tag kept in the path) and
    /// the finite-value walker leaves it alone (warning only), while the real
    /// `spec`/`arcs` next to it still decide routing.
    #[test]
    fn custom_tagged_router_keys_are_unknown_keys_in_every_walker() {
        let with_next3 = |next: &str| {
            doc(&format!(
                "workflow:\n  - step: start\n    tool: {{ kind: noop }}\n    next: {next}\n  \
                 - step: end\n    tool: {{ kind: noop }}\n  - step: other\n    tool: {{ kind: noop }}\n"
            ))
        };
        // (next, tagged key, decoded spec.mode, decoded arc steps)
        type Case<'a> = (&'a str, &'a str, Option<&'a str>, &'a [&'a str]);
        let cases: &[Case] = &[
            (
                "{!custom spec: {mode: exclusive}, spec: {mode: inclusive}, arcs: [{step: end}, {step: other}]}",
                "!custom spec",
                Some("inclusive"),
                &["end", "other"],
            ),
            (
                "{!custom spec: {mode: inclusive}, arcs: [{step: end}, {step: other}]}",
                "!custom spec",
                None,
                &["end", "other"],
            ),
            (
                "{!custom spec: {mode: .nan}, arcs: [{step: end}]}",
                "!custom spec",
                None,
                &["end"],
            ),
            (
                "{!custom spec: .inf, spec: {mode: inclusive}, arcs: [{step: end}]}",
                "!custom spec",
                Some("inclusive"),
                &["end"],
            ),
            (
                "{!custom arcs: [{step: other}], arcs: [{step: end}]}",
                "!custom arcs",
                None,
                &["end"],
            ),
            (
                "{!custom arcs: [{step: other, when: .nan}], arcs: [{step: end}]}",
                "!custom arcs",
                None,
                &["end"],
            ),
            (
                "{!custom arcs: -.inf, spec: {mode: inclusive}, arcs: [{step: end}]}",
                "!custom arcs",
                Some("inclusive"),
                &["end"],
            ),
        ];
        for (next, key, mode, steps) in cases {
            let yaml = with_next3(next);
            let parsed = parse_playbook_with(&yaml, &ParseOptions::default())
                .unwrap_or_else(|e| panic!("next: {next}: {e:?}"));
            let path = format!("workflow[0].next.{key}");
            let message = format!(
                "Step 'start': unknown key '{path}' is ignored (not part of the {} grammar). \
                 Known keys here: spec, arcs",
                crate::dsl::API_VERSION
            );
            let warnings: Vec<(&str, &str, &str)> = parsed
                .warnings
                .iter()
                .map(|w| (w.rule, w.path.as_str(), w.message.as_str()))
                .collect();
            assert_eq!(
                warnings,
                vec![(RULE_UNKNOWN_KEY, path.as_str(), message.as_str())],
                "next: {next}"
            );
            for pb in [parsed.playbook, parse_playbook(&yaml).unwrap()] {
                let Some(NextSpec::Router(r)) = &pb.workflow[0].next else {
                    panic!("next: {next}: router expected")
                };
                assert_eq!(
                    r.spec.as_ref().and_then(|s| s.mode.as_deref()),
                    *mode,
                    "next: {next}"
                );
                let got: Vec<&str> = r.arcs.iter().map(|a| a.step.as_str()).collect();
                assert_eq!(got, *steps, "next: {next}");
            }
        }
        // Contrast: outside `next`, derived decoders read a custom-tagged
        // key as its plain name, so a step-level `!custom when` is `when`
        // and is not an unknown key.
        let yaml = doc(
            "workflow:\n  - step: start\n    !custom when: \"{{ true }}\"\n    tool: {kind: noop}\n",
        );
        let parsed = parse_playbook_with(&yaml, &ParseOptions::default())
            .unwrap_or_else(|e| panic!("step-level tagged key: {e:?}"));
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        assert_eq!(
            parsed.playbook.workflow[0].when.as_deref(),
            Some("{{ true }}")
        );
        // Contrast: the same non-finite values under the plain keys are
        // retained fields and stay hard errors.
        for bad in [
            "{spec: {mode: .nan}, arcs: [{step: end}]}",
            "{arcs: [{step: other, when: .nan}]}",
        ] {
            match parse_playbook(&with_next3(bad)) {
                Err(ParseError::Parse(m)) => assert!(m.contains("non-finite"), "{bad}: {m}"),
                other => panic!("next: {bad} must be a parse error, got {other:?}"),
            }
        }
    }

    /// Review r12: outside `next`, the decoder reads a custom-tagged key as
    /// its plain name, so every raw-value guard and warning walk must too
    /// (`outer_key`/`field`). Before r12 they used exact `Value::get`, so
    /// `!custom case` slipped past the `case` rejection, `!custom vars` got no
    /// warning, and `!custom next` skipped the finite guard (a `.nan` in
    /// `args` decoded to `null`). origin/main (core 0.2.0) used exact lookups
    /// too and has no finite guard at all.
    #[test]
    fn custom_tagged_outer_keys_are_the_canonical_fields_in_every_walker() {
        let case_err = |yaml: &str| match parse_playbook(yaml) {
            Err(ParseError::Validation(m)) => {
                assert!(
                    m.starts_with("Step 'start': 'case' blocks are not allowed"),
                    "{m}"
                );
                assert!(matches!(
                    parse_playbook_with(yaml, &ParseOptions::default()),
                    Err(ParseError::Validation(_))
                ));
            }
            other => panic!("tagged case must be rejected, got {other:?}\n{yaml}"),
        };
        let nan_err = |yaml: &str| {
            for r in [
                parse_playbook(yaml),
                parse_playbook_with(yaml, &ParseOptions::default()).map(|p| p.playbook),
            ] {
                match r {
                    Err(ParseError::Parse(m)) => assert_eq!(
                        m,
                        "Step 'start': next[0].args.a is a non-finite float (.nan), which a \
                         next field cannot hold. Quote it if a string was meant.",
                        "{yaml}"
                    ),
                    other => panic!("tagged next .nan must be rejected, got {other:?}\n{yaml}"),
                }
            }
        };
        let warnings = |yaml: &str| -> Vec<(&'static str, String)> {
            parse_playbook_with(yaml, &ParseOptions::default())
                .unwrap_or_else(|e| panic!("{e:?}\n{yaml}"))
                .warnings
                .into_iter()
                .map(|w| (w.rule, w.path))
                .collect()
        };
        let end = "  - step: end\n    tool: {kind: noop}\n";

        for wf in ["workflow", "!custom workflow"] {
            // Tagged `case` (and a tagged `step` naming the step in the message).
            for step in ["step", "!custom step"] {
                case_err(&doc(&format!(
                    "{wf}:\n  - {step}: start\n    tool: {{kind: noop}}\n    !custom case:\n      - when: x\n"
                )));
            }
            case_err(&doc(&format!(
                "{wf}:\n  - step: start\n    tool: {{kind: noop}}\n    case: []\n"
            )));

            // Tagged `next`: the finite guard runs, and so does the next walker.
            nan_err(&doc(&format!(
                "{wf}:\n  - step: start\n    tool: {{kind: noop}}\n    !custom next: [{{step: end, args: {{a: .nan}}}}]\n{end}"
            )));
            nan_err(&doc(&format!(
                "{wf}:\n  - step: start\n    tool: {{kind: noop}}\n    next: [{{step: end, args: {{a: .nan}}}}]\n{end}"
            )));
            assert_eq!(
                warnings(&doc(&format!(
                    "{wf}:\n  - step: start\n    tool: {{kind: noop}}\n    !custom next: [{{step: end, ext: 1}}]\n{end}"
                ))),
                vec![(RULE_UNKNOWN_KEY, "workflow[0].next[0].ext".to_string())],
                "{wf}"
            );

            // Tagged step `vars`: ignored_field, not unknown_key.
            assert_eq!(
                warnings(&doc(&format!(
                    "{wf}:\n  - step: start\n    tool: {{kind: noop}}\n    !custom vars: {{a: 1}}\n"
                ))),
                vec![(RULE_IGNORED_FIELD, "workflow[0].vars".to_string())],
                "{wf}"
            );

            // Nested walks below tagged keys: step spec, loop spec/frame.
            assert_eq!(
                warnings(&doc(&format!(
                    "{wf}:\n  - step: start\n    tool: {{kind: noop}}\n    \
                     !custom spec: {{!custom timeout: 1, bogus: 2}}\n    \
                     !custom loop:\n      in: \"{{{{ x }}}}\"\n      iterator: i\n      \
                     !custom spec: {{!custom max_in_flight: 2, !custom frame: {{!custom lease_seconds: 3}}}}\n"
                ))),
                vec![
                    (RULE_UNKNOWN_KEY, "workflow[0].spec.bogus".to_string()),
                    (RULE_IGNORED_FIELD, "workflow[0].spec.timeout".to_string()),
                    (
                        RULE_IGNORED_FIELD,
                        "workflow[0].loop.spec.max_in_flight".to_string()
                    ),
                    (
                        RULE_IGNORED_FIELD,
                        "workflow[0].loop.spec.frame.lease_seconds".to_string()
                    ),
                ],
                "{wf}"
            );
        }

        // Top-level tagged `vars` and a tagged workbook `sink`.
        assert_eq!(
            warnings(&doc(
                "!custom vars: {a: 1}\n!custom workbook:\n  - name: w\n    tool: {kind: noop}\n    \
                 !custom sink: {kind: noop}\nworkflow:\n  - step: start\n    tool: {kind: noop}\n"
            )),
            vec![
                (RULE_IGNORED_FIELD, "vars".to_string()),
                (RULE_IGNORED_FIELD, "workbook[0].sink".to_string()),
            ]
        );

        // The decoder agrees: a tagged `workflow`/`next` is the real field.
        let pb = parse_playbook(&doc(&format!(
            "!custom workflow:\n  - step: start\n    tool: {{kind: noop}}\n    !custom next: [end]\n{end}"
        )))
        .unwrap();
        assert_eq!(pb.workflow.len(), 2);
        assert!(matches!(&pb.workflow[0].next, Some(NextSpec::List(n)) if n == &["end"]));
    }

    /// Review r8: a duplicate router `spec`/`arcs` (or a duplicate field in an
    /// arc, target or router spec) is rejected on the direct decode paths, as
    /// the derived untagged decoder on origin/main did; the
    /// `serde_json::Value` buffer had kept the last one silently. Duplicate
    /// unknown keys stay accepted (main ignored them too).
    #[test]
    fn duplicate_router_members_are_rejected_on_direct_paths() {
        let no_match = "did not match any variant of untagged enum NextSpec";
        for bad in [
            r#"{"arcs":[],"arcs":[{"step":"end"}]}"#,
            r#"{"arcs":[{"step":"end"}],"arcs":[]}"#,
            r#"{"spec":{"mode":"exclusive"},"spec":{"mode":"inclusive"},"arcs":[{"step":"end"}]}"#,
            r#"{"spec":null,"spec":{"mode":"inclusive"},"arcs":[{"step":"end"}]}"#,
            r#"{"spec":{"mode":"exclusive","mode":"inclusive"},"arcs":[{"step":"end"}]}"#,
            r#"{"arcs":[{"step":"end","step":"other"}]}"#,
            r#"{"arcs":[{"step":"end","when":"a","when":"b"}]}"#,
            r#"[{"step":"end","step":"other"}]"#,
        ] {
            let err = serde_json::from_str::<NextSpec>(bad)
                .map(|n| format!("{n:?}"))
                .expect_err(bad);
            assert!(err.to_string().contains(no_match), "{bad}: {err}");
        }
        for bad in [
            "{arcs: [], arcs: [{step: end}]}",
            "{spec: {mode: exclusive}, spec: {mode: inclusive}, arcs: [{step: end}]}",
        ] {
            assert!(serde_yaml::from_str::<NextSpec>(bad).is_err(), "{bad}");
            let pb = with_next(bad);
            assert!(serde_yaml::from_str::<Playbook>(&pb).is_err(), "{bad}");
            assert!(parse_playbook(&pb).is_err(), "{bad}");
        }
        // Duplicate unknown keys are skipped, as before.
        let n: NextSpec =
            serde_json::from_str(r#"{"arcs":[{"step":"end"}],"ext":1,"ext":[2]}"#).unwrap();
        assert!(matches!(n, NextSpec::Router(r) if r.arcs.len() == 1));
        // The router still round-trips through JSON (the server re-reads
        // stored playbooks).
        let n: NextSpec = serde_json::from_str(
            r#"{"spec":{"mode":"inclusive"},"arcs":[{"step":"end","set":{"x":1}}]}"#,
        )
        .unwrap();
        let back: NextSpec = serde_json::from_value(serde_json::to_value(&n).unwrap()).unwrap();
        assert!(matches!(back, NextSpec::Router(r)
            if r.arcs[0].step == "end"
                && r.spec.as_ref().and_then(|s| s.mode.as_deref()) == Some("inclusive")));
    }

    /// Review r3: one `$schema` policy. A top-level `$schema` is known, so
    /// neither approved URL (nor any other value) warns; elsewhere it is still
    /// an unknown key.
    #[test]
    fn top_level_schema_key_is_known() {
        for url in [
            "https://noetl.io/schema/playbook.schema.json",
            "https://noetl.ai/schema/v2/playbook.schema.json",
            "./local/playbook.schema.json",
        ] {
            let yaml = format!(
                "$schema: {url}\n{}",
                doc("workflow:\n  - step: start\n    tool: { kind: noop }\n")
            );
            let parsed = parse_playbook_with(&yaml, &ParseOptions::default()).expect("parses");
            assert!(parsed.warnings.is_empty(), "{url}: {:#?}", parsed.warnings);
        }
        let nested = doc("workflow:\n  - step: start\n    $schema: x\n    tool: { kind: noop }\n");
        let parsed = parse_playbook_with(&nested, &ParseOptions::default()).expect("parses");
        let paths: Vec<&str> = parsed.warnings.iter().map(|w| w.path.as_str()).collect();
        assert_eq!(paths, vec!["workflow[0].$schema"]);
    }

    #[test]
    fn unknown_keys_warn_but_do_not_fail() {
        let yaml = doc(r#"descripton: typo at top
workflow:
  - step: start
    tool: { kind: noop }
    retries: 3
    loop:
      in: "{{ [1] }}"
      iterator: i
      spec: { mode: sequential, concurrency: 2 }
    next:
      arcs:
        - step: start
          condition: "{{ true }}"
"#);
        let parsed = parse_playbook_with(&yaml, &ParseOptions::default()).expect("parses");
        let paths: Vec<&str> = parsed.warnings.iter().map(|w| w.path.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "descripton",
                "workflow[0].retries",
                "workflow[0].loop.spec.concurrency",
                "workflow[0].next.arcs[0].condition",
            ]
        );
        assert!(parsed.warnings.iter().all(|w| w.rule == RULE_UNKNOWN_KEY));
        assert_eq!(parsed.warnings[0].step, None);
        assert_eq!(parsed.warnings[1].step.as_deref(), Some("start"));
        assert!(parsed.warnings[1].message.contains("Known keys here:"));
    }

    #[test]
    fn ignored_fields_warn_with_the_replacement() {
        let yaml = doc(r#"workflow:
  - step: start
    tool: { kind: noop }
    vars:
      total: "{{ result.total }}"
    next:
      arcs:
        - step: second
          args: { x: 1 }
  - step: second
    tool: { kind: noop }
    next:
      - step: third
        set: { y: 2 }
  - step: third
    tool: { kind: noop }
"#);
        let parsed = parse_playbook_with(&yaml, &ParseOptions::default()).expect("parses");
        let got: Vec<(&str, &str)> = parsed
            .warnings
            .iter()
            .map(|w| (w.rule, w.path.as_str()))
            .collect();
        assert_eq!(
            got,
            vec![
                (RULE_IGNORED_FIELD, "workflow[0].vars"),
                (RULE_IGNORED_FIELD, "workflow[0].next.arcs[0].args"),
                (RULE_IGNORED_FIELD, "workflow[1].next[0].set"),
            ]
        );
        assert!(parsed.warnings[0].message.contains("set:"));

        // The warnings describe what the typed model really does: list-form
        // `set` decodes as a legacy target with no place for it.
        let second = parsed.playbook.get_step("second").unwrap();
        assert!(matches!(second.next, Some(NextSpec::Targets(_))));
    }

    /// noetl/server#623: one `mixed_template_guard` playbook per guard
    /// location, with `guard` placed at step `when`, router-arc `when` or list
    /// `next[].when`.
    fn mixed_guard_doc(location: &str, guard: &str) -> String {
        let g = serde_json::to_string(guard).unwrap();
        doc(&match location {
            "step" => format!(
                "workflow:\n  - step: start\n    tool: {{ kind: noop }}\n    next: [ end ]\n  \
                 - step: end\n    when: {g}\n    tool: {{ kind: noop }}\n"
            ),
            "arc" => format!(
                "workflow:\n  - step: start\n    tool: {{ kind: noop }}\n    next:\n      arcs:\n        \
                 - step: end\n          when: {g}\n  - step: end\n    tool: {{ kind: noop }}\n"
            ),
            "list" => format!(
                "workflow:\n  - step: start\n    tool: {{ kind: noop }}\n    next:\n      \
                 - step: end\n        when: {g}\n  - step: end\n    tool: {{ kind: noop }}\n"
            ),
            other => panic!("unknown location {other}"),
        })
    }

    fn mixed_guard_warnings(yaml: &str) -> Vec<ParseWarning> {
        let parsed = parse_playbook_with(yaml, &ParseOptions::default())
            .unwrap_or_else(|e| panic!("warnings never fail a parse: {e}\n{yaml}"));
        parsed
            .warnings
            .into_iter()
            .filter(|w| w.rule == RULE_MIXED_TEMPLATE_GUARD)
            .collect()
    }

    /// The raw-YAML warning walk alone (no validation), only for guards the
    /// parser rejects. `is_valid_jinja_expression` accepts any guard that
    /// contains `{{` (or no `{` at all), so of the guards here only a `{{`-less
    /// block guard such as `"{% if a %}true{% endif %}"` is rejected (at step,
    /// arc and list level alike). Every guard the parser accepts goes through
    /// [`mixed_guard_warnings`] (the full parse), so what reaches
    /// `ParsedPlaybook.warnings` stays pinned.
    fn walk_mixed_guard_warnings(yaml: &str) -> Vec<ParseWarning> {
        let v: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
        playbook_warnings(&v)
            .into_iter()
            .filter(|w| w.rule == RULE_MIXED_TEMPLATE_GUARD)
            .collect()
    }

    #[test]
    fn mixed_template_guards_warn_once_with_step_and_path() {
        for guard in ["{{ a }} and x", "prefix {{ false }}", "{{ a }} == 'false'"] {
            for (location, step, path) in [
                ("step", "end", "workflow[1].when"),
                ("arc", "start", "workflow[0].next.arcs[0].when"),
                ("list", "start", "workflow[0].next[0].when"),
            ] {
                let yaml = mixed_guard_doc(location, guard);
                let w = mixed_guard_warnings(&yaml);
                assert_eq!(w.len(), 1, "{guard:?} at {location}: {w:?}");
                assert_eq!(w[0].rule, "mixed_template_guard");
                assert_eq!(w[0].step.as_deref(), Some(step), "{guard:?} at {location}");
                assert_eq!(w[0].path, path, "{guard:?} at {location}");
                assert!(
                    w[0].message.contains(&format!("{guard:?}"))
                        && w[0].message.contains("{{ a == 'false' }}"),
                    "the message quotes the guard and the fix: {}",
                    w[0].message
                );
                // The only finding: nothing else in these documents warns.
                let all = parse_playbook_with(&yaml, &ParseOptions::default())
                    .unwrap()
                    .warnings;
                assert_eq!(all, w, "{guard:?} at {location}");
                // The execute path neither walks nor refuses (runtime unchanged).
                assert!(parse_playbook(&yaml).is_ok(), "{guard:?} at {location}");
            }
        }
    }

    #[test]
    fn whole_expression_and_bare_guards_do_not_warn() {
        for guard in [
            "{{ x == 'y' }}",
            "n > 5",
            "{{ a }}",
            // Quoted delimiters inside one expression are not a second token.
            "{{ x == '{{' }}",
            // No syntactic tag: the runtime wraps it in `{{ }}`.
            "x == '{{'",
            // Unterminated or malformed after a valid tag: the runtime errors
            // instead.
            "{{ a }} == {{ b",
            "{{ a }} {# x",
            "{{ ) }} == 'x'",
        ] {
            for location in ["step", "arc", "list"] {
                // Accepted by the parser: the full parse carries no warning.
                let w = mixed_guard_warnings(&mixed_guard_doc(location, guard));
                assert!(w.is_empty(), "{guard:?} at {location}: {w:?}");
            }
        }
        // A whole block computes the guard's text. Rejected by the parser
        // (no `{{`), so only the raw walk can be checked.
        for location in ["step", "arc", "list"] {
            let yaml = mixed_guard_doc(location, "{% if a %}true{% endif %}");
            assert!(parse_playbook_with(&yaml, &ParseOptions::default()).is_err());
            let w = walk_mixed_guard_warnings(&yaml);
            assert!(w.is_empty(), "whole block at {location}: {w:?}");
        }
        // A non-string `when:` is the decoder's business, not this rule's.
        for location in ["step", "arc", "list"] {
            let yaml = mixed_guard_doc(location, "PLACEHOLDER")
                .replace("\"PLACEHOLDER\"", "true");
            assert!(yaml.contains("when: true"), "{yaml}");
            let v: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
            let w: Vec<_> = playbook_warnings(&v)
                .into_iter()
                .filter(|w| w.rule == RULE_MIXED_TEMPLATE_GUARD)
                .collect();
            assert!(w.is_empty(), "when: true at {location}: {w:?}");
        }
    }

    /// Detector edge cases reach `ParsedPlaybook.warnings` through the full
    /// parse: text after the first syntactic `}}` warns, and so do two tokens
    /// (noetl/server#623 review).
    #[test]
    fn text_after_the_first_closing_delimiter_warns() {
        for guard in ["{{ a }} == 'x' }}", "{{ a }} {{ b }}"] {
            for location in ["step", "arc", "list"] {
                let w = mixed_guard_warnings(&mixed_guard_doc(location, guard));
                assert_eq!(w.len(), 1, "{guard:?} at {location}: {w:?}");
            }
        }
    }

    /// Deliberate scope limit (noetl/server#623 review r3): guards containing
    /// `{% %}` blocks are not analyzed, so the parser accepts them (they
    /// contain `{{`) and does not warn, even when they render truthy text.
    #[test]
    fn guards_with_blocks_are_not_warned_out_of_scope() {
        for guard in [
            "{{ a }}{% if b %}x{% endif %}",
            "{% if b %}{{ a }} == 'x'{% endif %}",
            "{% set v = a %}{{ v }} == 'false'",
            "{{ a }} == 'x'{% if b %}{% endif %}",
        ] {
            for location in ["step", "arc", "list"] {
                let w = mixed_guard_warnings(&mixed_guard_doc(location, guard));
                assert!(w.is_empty(), "{guard:?} at {location} (out of scope): {w:?}");
            }
        }
    }

    #[test]
    fn mixed_template_guard_walk_is_skipped_without_warnings() {
        let yaml = mixed_guard_doc("step", "{{ a }} == 'false'");
        let parsed = parse_playbook_with(&yaml, &ParseOptions::default().without_warnings())
            .expect("parses");
        assert!(parsed.warnings.is_empty());
    }

    #[test]
    fn warnings_are_available_for_documents_that_fail() {
        let v: serde_yaml::Value =
            serde_yaml::from_str("apiVersion: noetl.io/v2\nbogus: 1\nworkflow: []\n").unwrap();
        let w = playbook_warnings(&v);
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].path, "bogus");
        assert!(playbook_warnings(&serde_yaml::Value::Null).is_empty());
    }

    #[test]
    fn unknown_eval_keys_warn_everywhere_a_tool_can_appear() {
        let yaml = doc(r#"workbook:
  - name: wb
    tool:
      kind: noop
      eval:
        - exrp: "{{ true }}"
          do: continue
workflow:
  - step: start
    tool:
      kind: noop
      eval:
        - expr: "{{ outcome.status == 'error' }}"
          exrp: "{{ typo }}"
          do: retry
          attempts: 3
          backoff: linear
          delay: 1
          set_vars: { a: 1 }
          target: second
        - else:
            do: continue
            set: { b: 2 }
          extra: 1
    next: second
  - step: second
    tool:
      - name: flat
        kind: noop
        eval:
          - do: continue
            when: "{{ x }}"
      - nested:
          kind: noop
          eval:
            - else: { do: break, sett: 1 }
"#);
        let parsed = parse_playbook_with(&yaml, &ParseOptions::default()).expect("parses");
        let of = |rule: &str| -> Vec<&ParseWarning> {
            parsed.warnings.iter().filter(|w| w.rule == rule).collect()
        };
        let unknown = of(RULE_UNKNOWN_KEY);
        let paths: Vec<&str> = unknown.iter().map(|w| w.path.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "workbook[0].tool.eval[0].exrp",
                "workflow[0].tool.eval[0].exrp",
                "workflow[0].tool.eval[1].extra",
                "workflow[0].tool.eval[1].else.set",
                "workflow[1].tool[0].eval[0].when",
                "workflow[1].tool[1].nested.eval[0].else.sett",
            ]
        );
        assert_eq!(unknown[0].step, None);
        assert_eq!(unknown[1].step.as_deref(), Some("start"));
        assert!(unknown[1].message.contains("expr, do, attempts"));

        // No runtime evaluates `eval`: one ignored_field per eval block.
        let ignored: Vec<&str> = of(RULE_IGNORED_FIELD)
            .iter()
            .map(|w| w.path.as_str())
            .collect();
        assert_eq!(
            ignored,
            vec![
                "workbook[0].tool.eval",
                "workflow[0].tool.eval",
                "workflow[1].tool[0].eval",
                "workflow[1].tool[1].nested.eval",
            ]
        );
    }

    #[test]
    fn unread_fields_warn_without_changing_the_parse() {
        let yaml = doc(r#"vars: { region: us }
workbook:
  - name: wb
    tool: { kind: noop }
    sink: { kind: postgres }
workflow:
  - step: start
    spec: { next_mode: inclusive, timeout: 30s, on_error: continue }
    loop:
      in: "{{ [1, 2] }}"
      iterator: i
      spec: { mode: parallel, max_in_flight: 5 }
    tool: { kind: noop }
    next: cursor
  - step: cursor
    loop:
      iterator: row
      cursor: { claim: "select 1" }
      spec:
        mode: cursor
        frame:
          max_rows: 10
          row_concurrency: 2
          max_seconds: 5
          max_bytes: 100
          lease_seconds: 60
          heartbeat_seconds: 10
          process: row
    tool: { kind: noop }
"#);
        let parsed = parse_playbook_with(&yaml, &ParseOptions::default()).expect("parses");
        let got: Vec<(&str, &str)> = parsed
            .warnings
            .iter()
            .map(|w| (w.rule, w.path.as_str()))
            .collect();
        let ig = RULE_IGNORED_FIELD;
        assert_eq!(
            got,
            vec![
                (ig, "vars"),
                (ig, "workbook[0].sink"),
                (ig, "workflow[0].spec.timeout"),
                (ig, "workflow[0].spec.on_error"),
                (ig, "workflow[0].loop.spec.max_in_flight"),
                (ig, "workflow[1].loop.spec.frame.max_seconds"),
                (ig, "workflow[1].loop.spec.frame.max_bytes"),
                (ig, "workflow[1].loop.spec.frame.lease_seconds"),
                (ig, "workflow[1].loop.spec.frame.heartbeat_seconds"),
                (ig, "workflow[1].loop.spec.frame.process"),
            ],
            "next_mode, loop mode, max_rows and row_concurrency have readers"
        );
        let mif = &parsed.warnings[4];
        assert_eq!(mif.step.as_deref(), Some("start"));
        assert!(
            mif.message
                .starts_with("Step 'start': 'loop.spec.max_in_flight' is parsed but ignored"),
            "{}",
            mif.message
        );
        // Still in the grammar: the typed model keeps the values.
        let start = parsed.playbook.get_step("start").unwrap();
        let spec = start.r#loop.as_ref().unwrap().spec.as_ref().unwrap();
        assert_eq!(spec.max_in_flight, Some(5.into()));
        assert_eq!(start.spec.as_ref().unwrap().timeout.as_deref(), Some("30s"));
    }

    /// noetl/server#617: every numeric loop/frame field, with `value` in each.
    fn numeric_loop_fields(value: &str) -> String {
        doc(&format!(
            r#"workflow:
  - step: start
    loop:
      iterator: row
      cursor: {{ claim: "select 1" }}
      spec:
        mode: cursor
        max_in_flight: {value}
        frame:
          max_rows: {value}
          max_seconds: {value}
          max_bytes: {value}
          lease_seconds: {value}
          heartbeat_seconds: {value}
          row_concurrency: {value}
    tool: {{ kind: noop }}
"#
        ))
    }

    fn loop_spec_json(yaml: &str) -> serde_json::Value {
        let parsed = parse_playbook_with(yaml, &ParseOptions::default()).expect("parses");
        let step = parsed.playbook.get_step("start").unwrap();
        serde_json::to_value(step.r#loop.as_ref().unwrap().spec.as_ref().unwrap()).unwrap()
    }

    /// Literals parse and serialise exactly as the plain number fields did:
    /// integers stay integers, the float fields stay floats.
    #[test]
    fn numeric_loop_fields_accept_literals_unchanged() {
        assert_eq!(
            loop_spec_json(&numeric_loop_fields("3")),
            serde_json::json!({
                "mode": "cursor",
                "max_in_flight": 3,
                "frame": {
                    "max_rows": 3, "max_seconds": 3.0, "max_bytes": 3,
                    "lease_seconds": 3.0, "heartbeat_seconds": 3.0,
                    "row_concurrency": 3, "process": null
                }
            })
        );
        let yaml = numeric_loop_fields("2");
        let parsed = parse_playbook_with(&yaml, &ParseOptions::default()).unwrap();
        let spec = parsed
            .playbook
            .get_step("start")
            .unwrap()
            .r#loop
            .clone()
            .unwrap();
        let frame = spec.spec.unwrap().frame.unwrap();
        assert_eq!(frame.max_rows.unwrap().literal(), Some(2));
        assert_eq!(frame.lease_seconds.unwrap().literal(), Some(2.0));
        // A float for a float field is still a float.
        let yaml = numeric_loop_fields("1").replace("lease_seconds: 1\n", "lease_seconds: 1.5\n");
        let v = loop_spec_json(&yaml);
        assert_eq!(v["frame"]["lease_seconds"], serde_json::json!(1.5));
    }

    /// Templates parse into every numeric field, round-trip as written, and
    /// keep the same ignored-field warnings as literals.
    #[test]
    fn numeric_loop_fields_accept_templates() {
        let t = r#""{{ workload.n }}""#;
        let yaml = numeric_loop_fields(t);
        let v = loop_spec_json(&yaml);
        let tmpl = serde_json::json!("{{ workload.n }}");
        assert_eq!(v["max_in_flight"], tmpl);
        for f in [
            "max_rows",
            "max_seconds",
            "max_bytes",
            "lease_seconds",
            "heartbeat_seconds",
            "row_concurrency",
        ] {
            assert_eq!(v["frame"][f], tmpl, "{f}");
        }
        let warn = |y: &str| -> Vec<String> {
            parse_playbook_with(y, &ParseOptions::default())
                .unwrap()
                .warnings
                .into_iter()
                .map(|w| w.path)
                .collect()
        };
        assert_eq!(warn(&yaml), warn(&numeric_loop_fields("3")));
        // A block statement is a template too.
        let v = loop_spec_json(&numeric_loop_fields(
            r#""{% if workload.big %}10{% else %}1{% endif %}""#,
        ));
        assert_eq!(
            v["frame"]["max_rows"],
            serde_json::json!("{% if workload.big %}10{% else %}1{% endif %}")
        );
    }

    /// Anything else is still a parse error: a non-template string, a
    /// non-scalar, an out-of-range or fractional literal for an integer field.
    #[test]
    fn numeric_loop_fields_reject_invalid_values() {
        let base = numeric_loop_fields("1");
        for (field, bad, expect) in [
            (
                "max_in_flight",
                "\"abc\"",
                "expected a number or a template string",
            ),
            (
                "max_rows",
                "\"5\"",
                "expected a number or a template string",
            ),
            (
                "lease_seconds",
                "true",
                "expected a number or a template string",
            ),
            (
                "row_concurrency",
                "[1]",
                "expected a number or a template string",
            ),
            ("max_in_flight", "5000000000", "expected i32"),
            ("row_concurrency", "1.5", "invalid type: floating point"),
            ("max_bytes", "1.5", "invalid type: floating point"),
        ] {
            let yaml = base.replace(&format!("{field}: 1\n"), &format!("{field}: {bad}\n"));
            assert_ne!(yaml, base, "{field} substituted");
            let Err(err) = parse_playbook_with(&yaml, &ParseOptions::default()) else {
                panic!("{field}: {bad} must be rejected");
            };
            assert!(
                matches!(err, ParseError::Parse(_)) && err.message().contains(expect),
                "{field}: {bad} -> {err}"
            );
        }
    }

    /// Review r2: the server's execute path (`parse_playbook`, run on every
    /// uncached drive) must not pay for warnings it throws away.
    #[test]
    fn parse_playbook_never_walks_for_warnings() {
        let noisy = doc(r#"bogus: 1
vars: { a: 1 }
workflow:
  - step: start
    tool: { kind: noop, eval: [ { exrp: x, do: continue } ] }
    vars: { b: 2 }
"#);
        let before = walks();
        parse_playbook(&noisy).expect("parses");
        assert!(parse_playbook("a: [unclosed").is_err());
        assert!(parse_playbook(&doc("workflow:\n  - step: start\n")).is_err());
        assert_eq!(walks(), before, "parse_playbook walked for warnings");

        let quiet = parse_playbook_with(&noisy, &ParseOptions::default().without_warnings())
            .expect("parses");
        assert!(quiet.warnings.is_empty());
        assert_eq!(walks(), before, "without_warnings() walked for warnings");

        let loud = parse_playbook_with(&noisy, &ParseOptions::default()).expect("parses");
        assert!(!loud.warnings.is_empty());
        assert_eq!(walks(), before + 1, "the default walks exactly once");
    }

    /// Review r2: a nested pipeline task may be labeled `kind`; serde decodes it
    /// as `Nested`, so its eval must be walked as nested.
    #[test]
    fn nested_task_labeled_kind_is_walked_as_nested() {
        let yaml = doc(r#"workflow:
  - step: start
    tool:
      - kind:
          kind: noop
          eval:
            - exrp: "{{ true }}"
              do: continue
"#);
        let parsed = parse_playbook_with(&yaml, &ParseOptions::default()).expect("parses");
        let start = parsed.playbook.get_step("start").unwrap();
        match &start.tool {
            ToolDefinition::Pipeline(items) => {
                assert!(matches!(&items[0], PipelineItem::Nested(m) if m.contains_key("kind")))
            }
            other => panic!("expected a pipeline, got {other:?}"),
        }
        let got: Vec<(&str, &str)> = parsed
            .warnings
            .iter()
            .map(|w| (w.rule, w.path.as_str()))
            .collect();
        assert_eq!(
            got,
            vec![
                (RULE_IGNORED_FIELD, "workflow[0].tool[0].kind.eval"),
                (RULE_UNKNOWN_KEY, "workflow[0].tool[0].kind.eval[0].exrp"),
            ]
        );
    }

    /// A document that uses every accepted shape for every closed struct: a
    /// single tool, a workbook task tool, a flat pipeline item, a nested one, a
    /// nested one labeled `kind`; both `next` forms; step and cursor loops.
    fn all_shapes() -> serde_json::Value {
        let eval = || {
            serde_json::json!([
                { "expr": "{{ x }}", "do": "continue" },
                { "else": { "do": "continue" } }
            ])
        };
        serde_json::json!({
            "apiVersion": "noetl.io/v2",
            "kind": "Playbook",
            "metadata": { "name": "t" },
            "workbook": [ { "name": "wb", "tool": { "kind": "noop", "eval": eval() } } ],
            "workflow": [
                {
                    "step": "start",
                    "spec": { "next_mode": "exclusive" },
                    "loop": {
                        "in": "{{ [1] }}",
                        "iterator": "i",
                        "spec": { "mode": "sequential", "frame": { "max_rows": 1 } }
                    },
                    "tool": { "kind": "noop", "eval": eval() },
                    "next": { "spec": { "mode": "exclusive" }, "arcs": [ { "step": "flat" } ] }
                },
                {
                    "step": "flat",
                    "tool": [ { "name": "a", "kind": "noop", "eval": eval() } ],
                    "next": [ { "step": "nested" } ]
                },
                {
                    "step": "nested",
                    "tool": [ { "lbl": { "kind": "noop", "eval": eval() } } ],
                    "next": [ { "step": "kind_label" } ]
                },
                {
                    "step": "kind_label",
                    "tool": [ { "kind": { "kind": "noop", "eval": eval() } } ],
                    "next": "cursor"
                },
                {
                    "step": "cursor",
                    "loop": {
                        "iterator": "r",
                        "cursor": { "claim": "select 1" },
                        "spec": { "mode": "cursor" }
                    },
                    "tool": { "kind": "noop" }
                }
            ]
        })
    }

    /// Traversal coverage, not just key-list freshness: for every closed struct
    /// at every place it can appear, inject an unknown key into an otherwise
    /// clean, valid document and require exactly one `unknown_key` warning at
    /// that path. Every `KEY_TABLE` entry must have at least one location here,
    /// so a struct added to the table (which the schema test forces) also needs
    /// a walk that reaches it.
    #[test]
    fn every_closed_struct_location_reports_unknown_keys() {
        let mut cases: Vec<(&str, String, String)> = vec![
            ("Playbook", "".into(), "".into()),
            ("Step", "/workflow/0".into(), "workflow[0]".into()),
            (
                "StepSpec",
                "/workflow/0/spec".into(),
                "workflow[0].spec".into(),
            ),
            ("Loop", "/workflow/0/loop".into(), "workflow[0].loop".into()),
            (
                "LoopSpec",
                "/workflow/0/loop/spec".into(),
                "workflow[0].loop.spec".into(),
            ),
            (
                "FrameSpec",
                "/workflow/0/loop/spec/frame".into(),
                "workflow[0].loop.spec.frame".into(),
            ),
            (
                "CursorClaim",
                "/workflow/4/loop/cursor".into(),
                "workflow[4].loop.cursor".into(),
            ),
            (
                "NextRouter",
                "/workflow/0/next".into(),
                "workflow[0].next".into(),
            ),
            (
                "NextRouterSpec",
                "/workflow/0/next/spec".into(),
                "workflow[0].next.spec".into(),
            ),
            (
                "NextArc",
                "/workflow/0/next/arcs/0".into(),
                "workflow[0].next.arcs[0]".into(),
            ),
            (
                "CanonicalNextTarget",
                "/workflow/1/next/0".into(),
                "workflow[1].next[0]".into(),
            ),
            (
                "CanonicalNextTarget",
                "/workflow/2/next/0".into(),
                "workflow[2].next[0]".into(),
            ),
            ("WorkbookTask", "/workbook/0".into(), "workbook[0]".into()),
        ];
        let tool_sites = [
            ("/workbook/0/tool", "workbook[0].tool"),
            ("/workflow/0/tool", "workflow[0].tool"),
            ("/workflow/1/tool/0", "workflow[1].tool[0]"),
            ("/workflow/2/tool/0/lbl", "workflow[2].tool[0].lbl"),
            ("/workflow/3/tool/0/kind", "workflow[3].tool[0].kind"),
        ];
        for (ptr, path) in tool_sites {
            cases.push((
                "EvalCondition",
                format!("{ptr}/eval/0"),
                format!("{path}.eval[0]"),
            ));
            cases.push((
                "EvalEntry::{else}",
                format!("{ptr}/eval/1"),
                format!("{path}.eval[1]"),
            ));
            cases.push((
                "EvalElse",
                format!("{ptr}/eval/1/else"),
                format!("{path}.eval[1].else"),
            ));
        }

        let unknown_paths = |v: &serde_json::Value| -> Vec<String> {
            let yaml = serde_json::to_string(v).unwrap();
            let parsed = parse_playbook_with(&yaml, &ParseOptions::default())
                .unwrap_or_else(|e| panic!("every shape must be accepted: {e}\n{yaml}"));
            parsed
                .warnings
                .into_iter()
                .filter(|w| w.rule == RULE_UNKNOWN_KEY)
                .map(|w| w.path)
                .collect()
        };
        assert!(
            unknown_paths(&all_shapes()).is_empty(),
            "base document is clean"
        );

        for (name, ptr, path) in &cases {
            let mut v = all_shapes();
            v.pointer_mut(ptr)
                .and_then(|o| o.as_object_mut())
                .unwrap_or_else(|| panic!("{name}: no object at {ptr}"))
                .insert("zz_unknown".into(), serde_json::json!(1));
            let want = if path.is_empty() {
                "zz_unknown".to_string()
            } else {
                format!("{path}.zz_unknown")
            };
            assert_eq!(unknown_paths(&v), vec![want], "{name} at {ptr}");
        }

        let covered: HashSet<&str> = cases.iter().map(|(n, _, _)| *n).collect();
        for (name, _) in KEY_TABLE {
            assert!(
                covered.contains(name),
                "{name} has a key list but no traversal case"
            );
        }
    }

    const MCP_DOC: &str =
        "workflow:\n  - step: start\n    tool:\n      kind: mcp\n      endpoint: http://x\n";

    fn parses_mcp(opts: &ParseOptions) -> bool {
        parse_playbook_with(&doc(MCP_DOC), opts).is_ok()
    }

    /// Each direction is checked with an outer scope whose gates differ from the
    /// override, and the follow-up parse uses NO override, so a leaked override
    /// changes its outcome and cannot be masked.
    #[test]
    fn gate_override_does_not_outlive_a_successful_parse() {
        let none = ParseOptions::default();
        {
            let _outer = GateScope::enter(ToolKindGates::OFF);
            assert!(!parses_mcp(&none), "outer OFF scope refuses mcp");
            assert!(parses_mcp(&none.with_gates(ToolKindGates::ALL_ON)));
            assert!(!parses_mcp(&none), "ALL_ON override leaked");
            assert_eq!(crate::playbook::effective_gates(), ToolKindGates::OFF);
        }
        {
            let _outer = GateScope::enter(ToolKindGates::ALL_ON);
            assert!(parses_mcp(&none), "outer ALL_ON scope admits mcp");
            assert!(!parses_mcp(&none.with_gates(ToolKindGates::OFF)));
            assert!(parses_mcp(&none), "OFF override leaked");
            assert_eq!(crate::playbook::effective_gates(), ToolKindGates::ALL_ON);
        }
        assert_eq!(
            crate::playbook::effective_gates(),
            ToolKindGates::current(),
            "no override left once every scope is gone"
        );
    }

    #[test]
    fn gate_override_does_not_outlive_a_failed_parse() {
        let none = ParseOptions::default();
        // Fails after the tool decoded (second step has no `tool:`), i.e. while
        // the override was active.
        let failing = doc(&format!("{MCP_DOC}  - step: other\n"));
        {
            let _outer = GateScope::enter(ToolKindGates::OFF);
            let err =
                parse_playbook_with(&failing, &none.with_gates(ToolKindGates::ALL_ON)).unwrap_err();
            assert!(matches!(err, ParseError::Parse(_)), "{err:?}");
            assert!(
                !parses_mcp(&none),
                "ALL_ON override leaked past a failed parse"
            );
            assert_eq!(crate::playbook::effective_gates(), ToolKindGates::OFF);
        }
        {
            let _outer = GateScope::enter(ToolKindGates::ALL_ON);
            assert!(parse_playbook_with(&failing, &none.with_gates(ToolKindGates::OFF)).is_err());
            assert!(parses_mcp(&none), "OFF override leaked past a failed parse");
        }
        assert_eq!(crate::playbook::effective_gates(), ToolKindGates::current());
    }

    #[test]
    fn gate_scope_is_restored_when_the_scope_unwinds() {
        let _outer = GateScope::enter(ToolKindGates::OFF);
        let unwound = std::panic::catch_unwind(|| {
            let _inner = GateScope::enter(ToolKindGates::ALL_ON);
            assert_eq!(crate::playbook::effective_gates(), ToolKindGates::ALL_ON);
            panic!("boom inside the scope");
        });
        assert!(unwound.is_err());
        assert_eq!(crate::playbook::effective_gates(), ToolKindGates::OFF);
        assert!(!parses_mcp(&ParseOptions::default()));
    }

    /// Every closed object type in the schema (properties, no
    /// `additionalProperties: true`), including object variants inlined in a
    /// `$def`'s `anyOf`/`oneOf`, must have a hand-written key list here, and each
    /// list must equal the property set schemars derives from the same struct.
    ///
    /// The enumeration comes from the schema, not from this table: a new closed
    /// struct fails the test until the walk in `playbook_warnings` covers it, and
    /// a new field cannot start producing false "unknown key" warnings.
    #[cfg(feature = "json-schema")]
    #[test]
    fn known_key_lists_match_the_schema() {
        use std::collections::BTreeMap;

        let schema = crate::dsl::playbook_schema(ToolKindGates::ALL_ON);
        let sorted_keys = |v: &serde_json::Value| -> Vec<String> {
            let mut k: Vec<String> = v["properties"]
                .as_object()
                .map(|o| o.keys().cloned().collect())
                .unwrap_or_default();
            k.sort();
            k
        };
        let sorted = |l: &[&str]| {
            let mut v: Vec<String> = l.iter().map(|s| s.to_string()).collect();
            v.sort();
            v
        };
        let is_closed = |v: &serde_json::Value| {
            v.get("properties").is_some()
                && v.get("additionalProperties") != Some(&serde_json::Value::Bool(true))
        };

        // Every closed object in the schema, by name. Inline variants are named
        // `<Def>::{<their keys>}` (e.g. EvalEntry's `- else: {...}` wrapper).
        let mut closed: BTreeMap<String, Vec<String>> = BTreeMap::new();
        assert!(is_closed(&schema), "Playbook root must be closed");
        closed.insert("Playbook".into(), sorted_keys(&schema));
        for (name, def) in schema["$defs"].as_object().expect("$defs") {
            if is_closed(def) {
                closed.insert(name.clone(), sorted_keys(def));
            }
            for alt in ["anyOf", "oneOf"] {
                for variant in def
                    .get(alt)
                    .and_then(|v| v.as_array())
                    .into_iter()
                    .flatten()
                {
                    if is_closed(variant) {
                        let keys = sorted_keys(variant);
                        closed.insert(format!("{name}::{{{}}}", keys.join(",")), keys);
                    }
                }
            }
        }

        let table: BTreeMap<String, Vec<String>> = KEY_TABLE
            .iter()
            .map(|(n, l)| (n.to_string(), sorted(l)))
            .collect();

        assert_eq!(
            closed.keys().collect::<Vec<_>>(),
            table.keys().collect::<Vec<_>>(),
            "every closed schema object needs a key list (and a walk in playbook_warnings)"
        );
        for (name, keys) in &closed {
            assert_eq!(keys, &table[name], "{name}");
        }
    }

    /// The same two-step playbook as `with_next`, as JSON text.
    fn json_with_next(next: &str) -> String {
        format!(
            r#"{{"apiVersion":"noetl.io/v2","kind":"Playbook","metadata":{{"name":"test"}},"workflow":[{{"step":"start","tool":{{"kind":"noop"}},"next":{next}}},{{"step":"end","tool":{{"kind":"noop"}}}}]}}"#
        )
    }

    /// Duplicate retained `next` keys, as JSON (also valid YAML flow syntax).
    const DUPLICATE_NEXT_KEYS: &[&str] = &[
        r#"{"arcs":[],"arcs":[{"step":"end"}]}"#,
        r#"{"arcs":[{"step":"end","when":"a","when":"b"}]}"#,
        r#"{"arcs":[{"step":"end","set":{"x":1},"set":{"y":2}}]}"#,
        r#"{"arcs":[{"step":"end","set":{"x":1,"x":2}}]}"#,
        r#"{"spec":{"mode":"exclusive"},"spec":{"mode":"inclusive"},"arcs":[{"step":"end"}]}"#,
        r#"{"spec":{"mode":"exclusive","mode":"inclusive"},"arcs":[{"step":"end"}]}"#,
        r#"[{"step":"end","args":{"x":1,"x":2}}]"#,
        r#"[{"step":"end","when":"a","when":"b"}]"#,
    ];

    /// noetl/server#619: the YAML path (`parse_playbook`, now also used for
    /// credential playbooks) and the JSON path (`check_json_duplicate_keys`
    /// before `serde_json`, the plug-in ABI) both reject a duplicate retained
    /// key in `next`, including a key repeated inside an `args`/`set` map,
    /// which a plain `serde_json` decode keeps the last of.
    #[test]
    fn duplicate_next_keys_are_rejected_on_yaml_and_json_paths() {
        for bad in DUPLICATE_NEXT_KEYS {
            assert!(parse_playbook(&with_next(bad)).is_err(), "yaml: {bad}");
            assert!(
                parse_playbook_with(&with_next(bad), &ParseOptions::default()).is_err(),
                "yaml (with warnings): {bad}"
            );
            let json = json_with_next(bad);
            let err = check_json_duplicate_keys(json.as_bytes()).expect_err(bad);
            assert!(err.message().contains("duplicate key"), "{bad}: {err}");
        }
        // Why the JSON check is needed: serde_json alone keeps the last copy
        // of a key repeated inside a retained map.
        let json = json_with_next(r#"{"arcs":[{"step":"end","set":{"x":1,"x":2}}]}"#);
        let pb: Playbook = serde_json::from_str(&json).unwrap();
        let Some(NextSpec::Router(r)) = &pb.workflow[0].next else {
            panic!("router")
        };
        assert_eq!(r.arcs[0].set_vars.as_ref().unwrap()["x"], 2);
        // The error names the key and where it is.
        let err = check_json_duplicate_keys(json.as_bytes()).unwrap_err();
        assert!(err.message().contains("duplicate key `x`"), "{err}");
        assert!(err.message().contains("line 1 column"), "{err}");
        // Escaped spellings of the same key are the same key to serde_json.
        let escaped = format!(r#"{{"a":1,"{}u0061":2}}"#, '\\');
        assert!(escaped.contains("\\u0061"), "{escaped}");
        assert!(check_json_duplicate_keys(escaped.as_bytes()).is_err());
    }

    /// Duplicate keys anywhere in the document, unknown ones included, are
    /// refused by both paths (the YAML pre-pass already refused them).
    #[test]
    fn duplicate_unknown_keys_are_rejected_on_yaml_and_json_paths() {
        for bad in [
            r#"{"arcs":[{"step":"end"}],"ext":1,"ext":[2]}"#,
            r#"[{"step":"end","ext":1,"ext":2}]"#,
        ] {
            assert!(parse_playbook(&with_next(bad)).is_err(), "yaml: {bad}");
            assert!(
                check_json_duplicate_keys(json_with_next(bad).as_bytes()).is_err(),
                "{bad}"
            );
        }
    }

    /// noetl/server#619: non-finite floats in retained `next` fields are
    /// refused on both paths. YAML spells them `.nan`/`.inf`; JSON has no such
    /// literal and refuses an out-of-range number, so the JSON decode and the
    /// duplicate-key check both fail.
    #[test]
    fn non_finite_next_floats_are_rejected_on_yaml_and_json_paths() {
        for bad in [
            "{arcs: [{step: end, when: .nan}]}",
            "{arcs: [{step: end, set: {x: .inf}}]}",
            "{spec: {mode: -.inf}, arcs: [{step: end}]}",
            "[{step: end, args: {x: .NaN}}]",
        ] {
            assert!(parse_playbook(&with_next(bad)).is_err(), "yaml: {bad}");
        }
        for bad in [
            r#"{"arcs":[{"step":"end","set":{"x":NaN}}]}"#,
            r#"{"arcs":[{"step":"end","set":{"x":1e999}}]}"#,
            r#"{"arcs":[{"step":"end","set":{"x":-1e999}}]}"#,
            r#"{"arcs":[{"step":"end","when":Infinity}]}"#,
            r#"[{"step":"end","args":{"x":1e400}}]"#,
            r#"{"spec":{"mode":1e999},"arcs":[{"step":"end"}]}"#,
        ] {
            let json = json_with_next(bad);
            assert!(serde_json::from_str::<Playbook>(&json).is_err(), "{bad}");
            assert!(check_json_duplicate_keys(json.as_bytes()).is_err(), "{bad}");
        }
    }

    /// Valid input is unchanged by the JSON check: unknown keys still only
    /// warn (YAML) or are skipped (JSON), key spelling is kept, and a parsed
    /// playbook round-trips through JSON.
    #[test]
    fn json_duplicate_check_accepts_valid_playbooks_unchanged() {
        let next = r#"{"spec":{"mode":"inclusive"},"ext":1,"arcs":[{"step":"end","when":"{{ true }}","other":2,"set":{"True":"a","~":"b","0x1":"c"}}]}"#;
        let parsed = parse_playbook_with(&with_next(next), &ParseOptions::default())
            .expect("unknown keys only warn");
        let rules: Vec<&str> = parsed.warnings.iter().map(|w| w.rule).collect();
        assert_eq!(
            rules,
            vec![RULE_UNKNOWN_KEY, RULE_UNKNOWN_KEY],
            "{:?}",
            parsed.warnings
        );

        let json = json_with_next(next);
        check_json_duplicate_keys(json.as_bytes()).expect("no duplicates");
        let pb: Playbook = serde_json::from_str(&json).unwrap();
        let Some(NextSpec::Router(r)) = &pb.workflow[0].next else {
            panic!("router")
        };
        let mut keys: Vec<&str> = r.arcs[0]
            .set_vars
            .as_ref()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort();
        assert_eq!(keys, vec!["0x1", "True", "~"]);

        // A playbook the canonical parser accepted, serialised as the host
        // does for the plug-in, passes the check and decodes to the same value.
        let bytes = serde_json::to_vec(&parsed.playbook).unwrap();
        check_json_duplicate_keys(&bytes).expect("serialised playbook has no duplicates");
        let back: Playbook = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            serde_json::to_value(&back).unwrap(),
            serde_json::to_value(&parsed.playbook).unwrap()
        );

        // Malformed JSON is still an error, not a pass.
        assert!(check_json_duplicate_keys(b"{\"a\":").is_err());
        assert!(check_json_duplicate_keys(b"{} trailing").is_err());
    }
}
