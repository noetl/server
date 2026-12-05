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
//! 3. Collects **warnings** for keys the grammar does not know and for fields it
//!    parses but ignores (step `vars`, router-arc `args`, list-form `next[].set`).
//!    Warnings never fail a parse.
//! 4. Deserialises into [`Playbook`] under the effective tool-kind gates.
//! 5. Resolves `tool.kind: workbook` references into inline tool specs.
//! 6. Runs [`validate_playbook`] (apiVersion, kind, `start` step, unique names,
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
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ParseOptions {
    /// Tool-kind gates for this parse. `None` = the process-wide gates
    /// ([`ToolKindGates::current`]), which is what the server uses.
    pub gates: Option<ToolKindGates>,
}

impl ParseOptions {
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
    /// Stable rule id: [`RULE_UNKNOWN_KEY`] or [`RULE_IGNORED_FIELD`].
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

/// A successfully parsed playbook plus its warnings.
#[derive(Debug, Clone)]
pub struct ParsedPlaybook {
    pub playbook: Playbook,
    pub warnings: Vec<ParseWarning>,
}

/// Parse and validate a playbook under the process-wide gates, discarding
/// warnings. This is exactly what the server runs at execute time.
pub fn parse_playbook(yaml_content: &str) -> ParseResult<Playbook> {
    parse_playbook_with(yaml_content, &ParseOptions::default()).map(|p| p.playbook)
}

/// Parse and validate a playbook with explicit options, returning warnings.
pub fn parse_playbook_with(yaml_content: &str, opts: &ParseOptions) -> ParseResult<ParsedPlaybook> {
    let value: serde_yaml::Value =
        serde_yaml::from_str(yaml_content).map_err(|e| ParseError::Parse(e.to_string()))?;

    validate_no_case_blocks(&value)?;
    let warnings = playbook_warnings(&value);

    // Deserialise from the text (not the Value) so serde errors keep their
    // line/column, exactly as before the move.
    let mut playbook: Playbook = {
        let _scope = opts.gates.map(GateScope::enter);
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

/// Reject step-level `case:` blocks.
fn validate_no_case_blocks(value: &serde_yaml::Value) -> ParseResult<()> {
    if let Some(workflow) = value.get("workflow").and_then(|w| w.as_sequence()) {
        for (idx, step) in workflow.iter().enumerate() {
            if step.get("case").is_some() {
                let fallback = format!("workflow[{}]", idx);
                let step_name = step
                    .get("step")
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

/// Warnings for a playbook document: keys the grammar does not define, and
/// fields it parses but the engine ignores. Never fails; works on any YAML
/// value (a document that will not parse still gets its warnings).
pub fn playbook_warnings(value: &serde_yaml::Value) -> Vec<ParseWarning> {
    let mut w = Warnings::default();
    let Some(root) = value.as_mapping() else {
        return w.0;
    };
    w.unknown_keys(root, PLAYBOOK_KEYS, "", None);

    if let Some(tasks) = value.get("workbook").and_then(|v| v.as_sequence()) {
        for (i, task) in tasks.iter().enumerate() {
            if let Some(m) = task.as_mapping() {
                w.unknown_keys(m, WORKBOOK_TASK_KEYS, &format!("workbook[{i}]"), None);
            }
        }
    }

    if let Some(steps) = value.get("workflow").and_then(|v| v.as_sequence()) {
        for (i, step) in steps.iter().enumerate() {
            let Some(m) = step.as_mapping() else { continue };
            let path = format!("workflow[{i}]");
            let name = step
                .get("step")
                .and_then(|s| s.as_str())
                .map(str::to_string);
            let label = name.clone().unwrap_or_else(|| path.clone());
            // `case` is a hard error (validate_no_case_blocks), not an unknown key.
            w.unknown_keys_except(m, STEP_KEYS, &["case"], &path, name.as_deref());

            if step.get("vars").is_some() {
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
            if let Some(spec) = step.get("spec").and_then(|v| v.as_mapping()) {
                w.unknown_keys(
                    spec,
                    STEP_SPEC_KEYS,
                    &format!("{path}.spec"),
                    name.as_deref(),
                );
            }
            if let Some(lp) = step.get("loop").and_then(|v| v.as_mapping()) {
                let lpath = format!("{path}.loop");
                w.unknown_keys(lp, LOOP_KEYS, &lpath, name.as_deref());
                if let Some(c) = step["loop"].get("cursor").and_then(|v| v.as_mapping()) {
                    w.unknown_keys(c, CURSOR_KEYS, &format!("{lpath}.cursor"), name.as_deref());
                }
                if let Some(s) = step["loop"].get("spec") {
                    if let Some(sm) = s.as_mapping() {
                        w.unknown_keys(
                            sm,
                            LOOP_SPEC_KEYS,
                            &format!("{lpath}.spec"),
                            name.as_deref(),
                        );
                    }
                    if let Some(f) = s.get("frame").and_then(|v| v.as_mapping()) {
                        w.unknown_keys(
                            f,
                            FRAME_KEYS,
                            &format!("{lpath}.spec.frame"),
                            name.as_deref(),
                        );
                    }
                }
            }
            if let Some(next) = step.get("next") {
                w.next_warnings(next, &format!("{path}.next"), name.as_deref(), &label);
            }
        }
    }
    w.0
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
        for key in m.keys() {
            let k = match key.as_str() {
                Some(s) => s.to_string(),
                None => serde_yaml::to_string(key)
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default(),
            };
            if known.contains(&k.as_str()) || skip.contains(&k.as_str()) {
                continue;
            }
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
                self.unknown_keys(m, ROUTER_KEYS, path, step);
                if let Some(s) = next.get("spec").and_then(|v| v.as_mapping()) {
                    self.unknown_keys(s, ROUTER_SPEC_KEYS, &format!("{path}.spec"), step);
                }
                if let Some(arcs) = next.get("arcs").and_then(|v| v.as_sequence()) {
                    for (j, arc) in arcs.iter().enumerate() {
                        let Some(am) = arc.as_mapping() else { continue };
                        let apath = format!("{path}.arcs[{j}]");
                        self.unknown_keys_except(am, ARC_KEYS, &["args"], &apath, step);
                        if arc.get("args").is_some() {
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
                    self.unknown_keys_except(im, TARGET_KEYS, &["set"], &ipath, step);
                    if item.get("set").is_some() {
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

#[cfg(test)]
mod tests {
    use super::*;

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
    spec: { next_mode: exclusive, timeout: 30s }
    loop:
      in: "{{ workload.items }}"
      iterator: item
      spec: { mode: parallel, max_in_flight: 5 }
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
    fn gate_override_is_scoped_to_the_call() {
        let yaml = doc(
            "workflow:\n  - step: start\n    tool:\n      kind: mcp\n      endpoint: http://x\n",
        );
        let off = ParseOptions::default().with_gates(ToolKindGates::OFF);
        let err = parse_playbook_with(&yaml, &off).unwrap_err();
        assert!(matches!(err, ParseError::Parse(_)), "{err:?}");

        let on = ParseOptions::default().with_gates(ToolKindGates::ALL_ON);
        let parsed = parse_playbook_with(&yaml, &on).expect("open gate admits mcp");
        match &parsed.playbook.workflow[0].tool {
            ToolDefinition::Single(spec) => assert_eq!(spec.kind, ToolKind::Mcp),
            other => panic!("{other:?}"),
        }

        // The scope ended with the call: the same thread is back on OFF.
        assert!(parse_playbook_with(&yaml, &off).is_err());
    }

    #[test]
    fn gate_scope_restores_after_a_failed_parse() {
        let bad = doc("workflow:\n  - step: start\n");
        let _ = parse_playbook_with(
            &bad,
            &ParseOptions::default().with_gates(ToolKindGates::ALL_ON),
        );
        let mcp = doc("workflow:\n  - step: start\n    tool: { kind: mcp }\n");
        assert!(parse_playbook_with(
            &mcp,
            &ParseOptions::default().with_gates(ToolKindGates::OFF)
        )
        .is_err());
    }

    /// Every hand-written key list equals the property set schemars derives from
    /// the same struct, so a field added to the model cannot start producing
    /// false "unknown key" warnings.
    #[cfg(feature = "json-schema")]
    #[test]
    fn known_key_lists_match_the_schema() {
        let schema = crate::dsl::playbook_schema(ToolKindGates::ALL_ON);
        let props = |v: &serde_json::Value| -> Vec<String> {
            let mut k: Vec<String> = v["properties"]
                .as_object()
                .unwrap_or_else(|| panic!("no properties in {v}"))
                .keys()
                .cloned()
                .collect();
            k.sort();
            k
        };
        let sorted = |l: &[&str]| {
            let mut v: Vec<String> = l.iter().map(|s| s.to_string()).collect();
            v.sort();
            v
        };
        assert_eq!(props(&schema), sorted(PLAYBOOK_KEYS), "Playbook");
        for (def, list) in [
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
        ] {
            assert_eq!(props(&schema["$defs"][def]), sorted(list), "{def}");
        }
    }
}
