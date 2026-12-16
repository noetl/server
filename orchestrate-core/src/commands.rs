//! Command generation for workers.
//!
//! Generates command payloads that workers pick up and execute.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::error::CoreResult;
use crate::playbook::{CursorClaim, Step, ToolCall, ToolDefinition, ToolSpec};
use crate::template::{TemplateOptions, TemplateRenderer};

/// Command to be executed by a worker.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Command {
    /// Unique command ID (event_id).
    pub command_id: i64,
    /// Execution ID this command belongs to.
    pub execution_id: i64,
    /// Catalog ID for the playbook.
    pub catalog_id: i64,
    /// Parent event ID that triggered this command.
    pub parent_event_id: i64,
    /// Step name.
    pub step_name: String,
    /// Tool specification.
    pub tool: ToolCommand,
    /// Rendered context for the command.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<HashMap<String, serde_json::Value>>,
    /// Additional metadata.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
    /// Iterator metadata if this is part of a loop.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub iterator: Option<IteratorMetadata>,
}

/// Tool command specification.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCommand {
    /// Tool kind.
    pub kind: String,
    /// Tool configuration/arguments.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config: Option<serde_json::Value>,
    /// Timeout in seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout: Option<i64>,
}

/// Iterator metadata for loop iterations.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IteratorMetadata {
    /// Parent execution ID for the loop.
    pub parent_execution_id: i64,
    /// Iterator step name.
    pub iterator_step: String,
    /// Current iteration index.
    pub index: usize,
    /// Total number of iterations.
    pub total: usize,
    /// Current iteration item.
    pub item: serde_json::Value,
    /// Variable name for the item.
    pub item_var: String,
}

/// Builder for creating commands.
pub struct CommandBuilder {
    renderer: TemplateRenderer,
    /// When true, the persisted (worker-bound) command context is narrowed to
    /// the minimal working-item slice the step statically references — the
    /// atomic-working-item context contract (RFC noetl/ai-meta#115 Phase 5 /
    /// tenet 6).  Default false: the full accumulated context ships, exactly as
    /// before.  Narrowing is conservative — see [`crate::input_binding`].
    atomic_item_context: bool,
}

impl Default for CommandBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl CommandBuilder {
    /// Create a new command builder (full-context dispatch; default behavior).
    pub fn new() -> Self {
        Self {
            renderer: TemplateRenderer::new(),
            atomic_item_context: false,
        }
    }

    /// Create a command builder that narrows each command's worker-bound context
    /// to the minimal working-item slice (RFC noetl/ai-meta#115 Phase 5).
    /// `enabled = false` is identical to [`Self::new`].
    pub fn with_atomic_item_context(enabled: bool) -> Self {
        Self::with_options(enabled, TemplateOptions::default())
    }

    /// Like [`Self::with_atomic_item_context`], with explicit template options
    /// for the tool-config render (noetl/server#623: `strict_types` types only
    /// exact-token leaves). `with_options(false, TemplateOptions::default())` is
    /// identical to [`Self::new`].
    pub fn with_options(atomic_item_context: bool, template: TemplateOptions) -> Self {
        Self {
            renderer: TemplateRenderer::with_options(template),
            atomic_item_context,
        }
    }

    /// Build a command from a step definition.
    #[allow(clippy::too_many_arguments)]
    pub fn build_command(
        &self,
        command_id: i64,
        execution_id: i64,
        catalog_id: i64,
        parent_event_id: i64,
        step: &Step,
        context: &HashMap<String, serde_json::Value>,
        metadata: Option<&serde_json::Value>,
    ) -> CoreResult<Command> {
        // Build a render context that includes `ctx` and `workload` namespace
        // aliases pointing at the flat dispatch context, mirroring Python's
        // `context["ctx"] = state.variables` + `context["workload"] = state.variables`
        // (commands.py:915-916).  Use entry().or_insert_with() so we don't
        // clobber existing bindings — in particular, execute.rs:453 already
        // inserts `workload` as the structured YAML workload block, which must
        // take precedence over the flat-dict alias for
        // `{{ workload.session_token }}` style templates.
        // The `ctx`/`workload` shims are namespace ALIASES — each one deep-copies
        // the *entire* context.  They're needed only transiently for template
        // rendering, so build them into a throwaway `render_ctx` here but DO NOT
        // persist them on the Command: persisting doubled (and with `steps`,
        // tripled) every step output in the durable `command.issued` payload — a
        // 1.7MB drain output ballooned to 5MB across the ctx/steps/flat copies,
        // re-written every cursor frame (noetl/ai-meta#103).  The worker rebuilds
        // the shims from the flat context at render time
        // (`executor::command` — `ctx`/`workload` namespace).
        let mut render_ctx = context.clone();
        let ctx_value = serde_json::to_value(context).unwrap_or(serde_json::Value::Null);
        render_ctx
            .entry("ctx".to_string())
            .or_insert_with(|| ctx_value.clone());
        render_ctx
            .entry("workload".to_string())
            .or_insert_with(|| ctx_value);

        // Build tool command using the shimmed render context so that
        // {{ ctx.foo }} and {{ workload.foo }} templates resolve correctly.
        // NOTE: server-side rendering always runs against the FULL context — the
        // narrowing below only trims the *persisted* context the worker receives.
        let tool_command = self.build_tool_from_definition(&step.tool, &render_ctx, false)?;

        // Atomic-working-item context (RFC noetl/ai-meta#115 Phase 5 / tenet 6):
        // when enabled, hand the worker only the minimal slice of base-context
        // keys this step statically references — not the whole accumulated
        // context.  Scoped to plain (non-loop) steps; loop bodies dispatch via
        // `build_iteration_command` (their fan-out coordinate handling stays on
        // the full-context path for now).  `project_context` returns `None` for
        // any step it can't statically bound, so we fall back to the full
        // context — narrowing never drops a key the worker might read.
        let out_context = if self.atomic_item_context && step.r#loop.is_none() {
            crate::input_binding::project_context(step, context).unwrap_or_else(|| context.clone())
        } else {
            context.clone()
        };

        Ok(Command {
            command_id,
            execution_id,
            catalog_id,
            parent_event_id,
            step_name: step.step.clone(),
            tool: tool_command,
            // FLAT context (no ctx/workload self-copies) — the worker re-shims.
            context: Some(out_context),
            metadata: metadata.cloned(),
            iterator: None,
        })
    }

    /// Build a command for a loop iteration.
    #[allow(clippy::too_many_arguments)]
    pub fn build_iteration_command(
        &self,
        command_id: i64,
        execution_id: i64,
        catalog_id: i64,
        parent_event_id: i64,
        step: &Step,
        context: &HashMap<String, serde_json::Value>,
        iterator: IteratorMetadata,
    ) -> CoreResult<Command> {
        // Build context with iterator variables.
        // Insert both at the top level (so `{{ num }}` works) AND
        // under an `iter` namespace map (so `{{ iter.num }}` works).
        // Playbooks use both conventions; the `iter.` prefix is the
        // documented DSL shape for v10 loop steps.
        let mut iter_context = context.clone();
        iter_context.insert(iterator.item_var.clone(), iterator.item.clone());
        iter_context.insert("_index".to_string(), serde_json::json!(iterator.index));
        iter_context.insert("_total".to_string(), serde_json::json!(iterator.total));

        // Build the `iter` namespace map so `{{ iter.<var> }}`,
        // `{{ iter._index }}`, `{{ iter._total }}` all resolve.
        let mut iter_ns = serde_json::Map::new();
        iter_ns.insert(iterator.item_var.clone(), iterator.item.clone());
        iter_ns.insert("_index".to_string(), serde_json::json!(iterator.index));
        iter_ns.insert("_total".to_string(), serde_json::json!(iterator.total));
        iter_context.insert("iter".to_string(), serde_json::Value::Object(iter_ns));

        // Add `ctx` + `workload` namespace shims AFTER the iterator-var
        // insertions so the iterator value is also visible through
        // {{ ctx.<item_var> }}.  Same idempotency guard as build_command —
        // don't clobber any pre-existing binding.
        let mut render_ctx = iter_context.clone();
        let ctx_value = serde_json::to_value(&iter_context).unwrap_or(serde_json::Value::Null);
        render_ctx
            .entry("ctx".to_string())
            .or_insert_with(|| ctx_value.clone());
        render_ctx
            .entry("workload".to_string())
            .or_insert_with(|| ctx_value);

        // Build tool command from definition with iterator context (plus shims)
        let mut tool_command = self.build_tool_from_definition(&step.tool, &render_ctx, true)?;

        // Phase D R3b-2: also inject the iteration variables into
        // the tool's `args` map.  The worker's Python tool exposes
        // `args` keys as Python globals via `globals().update(args)`
        // — without this, a `step.loop` over `items: [1,2,3]` with
        // a Python tool referencing `item` / `_index` / `_total`
        // raises `NameError: name 'item' is not defined` on the
        // worker side.  Other tool kinds (shell, http, duckdb)
        // also benefit from getting the iter vars in `args` for the
        // same Jinja-rendering reason — keys with templates like
        // `{{ item }}` rendered earlier resolve correctly, but raw
        // references in tool-specific runtimes (Python globals,
        // shell `$item`, etc.) need the literal binding.  Safe for
        // tools without an `args` convention — the field just goes
        // unused.
        //
        // Except `rhai`: the worker's rhai tool deserializes its config
        // as `RhaiConfig { args: HashMap<String, String> }`, so a number
        // (`_index`, `_total`, a numeric item) or any non-string item in
        // `args` makes every looped rhai step fail with `Invalid rhai
        // config: invalid type: integer `0`, expected a string`. Rhai does
        // not need the injection: the worker (and the compiled module,
        // plugins/playbook-wasm) already puts every `Command.context`
        // variable into the rhai scope as a typed value, and the item,
        // `_index`, `_total` and `iter.*` are in that context above (as
        // native JSON, so `_index` is an integer in the script). So for
        // rhai the authored `args` are left exactly as written, and no
        // empty `args` object is created when none was authored.
        let inject_iter_args = tool_command.kind != "rhai";
        if let Some(serde_json::Value::Object(cfg)) =
            tool_command.config.as_mut().filter(|_| inject_iter_args)
        {
            let args_entry = cfg
                .entry("args".to_string())
                .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
            if let serde_json::Value::Object(args) = args_entry {
                args.insert(iterator.item_var.clone(), iterator.item.clone());
                args.insert("_index".to_string(), serde_json::json!(iterator.index));
                args.insert("_total".to_string(), serde_json::json!(iterator.total));
            }
        }

        // Persist the FLAT iteration context (iter vars but no ctx/workload
        // self-copies) — the worker rebuilds the shims at render time.  Same
        // payload-bloat rationale as build_command (noetl/ai-meta#103).
        Ok(Command {
            command_id,
            execution_id,
            catalog_id,
            parent_event_id,
            step_name: step.step.clone(),
            tool: tool_command,
            context: Some(iter_context),
            metadata: None,
            iterator: Some(iterator),
        })
    }

    /// Build the claim command for one frame of a `mode: cursor` loop
    /// (noetl/ai-meta#100).  Runs the `loop.cursor.claim` SQL as a normal
    /// tool command (default `postgres`); its `RETURNING` rows are the frame
    /// the orchestrator fans the step body over.  `__frame_max_rows` is
    /// injected so the claim's `LIMIT {{ __frame_max_rows }}` resolves.  The
    /// command carries `metadata.cursor = {phase: "claim", frame}` so the
    /// orchestrator can recognise the completion and continue the loop.
    #[allow(clippy::too_many_arguments)]
    pub fn build_cursor_claim_command(
        &self,
        execution_id: i64,
        catalog_id: i64,
        step: &Step,
        cursor: &CursorClaim,
        context: &HashMap<String, serde_json::Value>,
        frame_index: i64,
        max_rows: i64,
    ) -> CoreResult<Command> {
        // Inject __frame_max_rows + ctx/workload shims into the render context
        // so the claim SQL's templates resolve (execution_id, ctx.*, workload.*,
        // __frame_max_rows).
        let mut render_ctx = context.clone();
        render_ctx.insert("__frame_max_rows".to_string(), serde_json::json!(max_rows));
        let ctx_value = serde_json::to_value(&render_ctx).unwrap_or(serde_json::Value::Null);
        render_ctx
            .entry("ctx".to_string())
            .or_insert_with(|| ctx_value.clone());
        render_ctx
            .entry("workload".to_string())
            .or_insert_with(|| ctx_value);

        let claim_sql = self.renderer.render(&cursor.claim, &render_ctx)?;

        let mut config = serde_json::Map::new();
        config.insert("command".to_string(), serde_json::Value::String(claim_sql));
        if let Some(auth) = &cursor.auth {
            config.insert("auth".to_string(), serde_json::Value::String(auth.clone()));
        }
        let tool_command = ToolCommand {
            kind: cursor.kind.clone(),
            config: Some(serde_json::Value::Object(config)),
            timeout: None,
        };

        let metadata = serde_json::json!({
            "cursor": { "phase": "claim", "step": step.step, "frame": frame_index }
        });

        Ok(Command {
            command_id: 0,
            execution_id,
            catalog_id,
            parent_event_id: 0,
            step_name: step.step.clone(),
            tool: tool_command,
            context: Some(render_ctx),
            metadata: Some(metadata),
            iterator: None,
        })
    }

    /// Build a tool command from a tool definition (single or pipeline).
    /// `for_iteration`: built by [`Self::build_iteration_command`], which
    /// injects the iteration variables into `args` afterwards.
    fn build_tool_from_definition(
        &self,
        tool: &ToolDefinition,
        context: &HashMap<String, serde_json::Value>,
        for_iteration: bool,
    ) -> CoreResult<ToolCommand> {
        match tool {
            ToolDefinition::Single(spec) => self.build_tool_command(spec, context, for_iteration),
            ToolDefinition::Pipeline(tasks) => {
                // For pipelines, create a task_sequence tool command.
                // Render server-resolvable templates (credential
                // aliases, execution_id, step variables, etc.) now,
                // but preserve `set:` and `input:` blocks verbatim —
                // they contain runtime-only expressions (`{{ output }}`,
                // context vars from prior items' `set:`) that the
                // worker's task_sequence tool evaluates per-item.
                let pipeline_config = serde_json::to_value(tasks).ok();
                let config = if let Some(cfg) = pipeline_config {
                    Some(render_pipeline_config(&self.renderer, &cfg, context)?)
                } else {
                    None
                };

                Ok(ToolCommand {
                    kind: "task_sequence".to_string(),
                    config,
                    timeout: None,
                })
            }
        }
    }

    /// Build a tool command from a single tool spec. `for_iteration`: see
    /// [`Self::build_tool_from_definition`].
    fn build_tool_command(
        &self,
        tool: &ToolSpec,
        context: &HashMap<String, serde_json::Value>,
        for_iteration: bool,
    ) -> CoreResult<ToolCommand> {
        // Get kind as string
        let kind = tool.kind.to_string();

        // Build config from tool spec using ToolCall
        let tool_call = ToolCall::from_spec(tool);
        let config_value = serde_json::to_value(&tool_call.config).ok();

        // Render any templates in the config.  `keychain.*` references are
        // DEFERRED (left verbatim) so the secret is resolved transiently at
        // user-worker dispatch time instead of being rendered into — and
        // persisted on — this command (noetl/ai-meta#151).
        //
        // Templates that read a path missing (or landing on a summary stub)
        // under an externalised result reference (a `noetl://` `_ref`/`_uri`
        // locator that is the step's own result and that the worker can
        // hydrate through a matching `steps.<root>` entry) are deferred too
        // (noetl/server#595): the server only holds the bounded
        // reference summary, so `{{ search.offers | default({}) }}` would
        // collapse to `{}`. Left verbatim, the worker's
        // `resolve_context_references` hydrates the referenced steps named in
        // the template text of `command.input`, and the noetl-tools tools then
        // render `config.config` against the hydrated ctx (http.rs:467,
        // python.rs:825, playbook.rs:137, ...). Every other template renders
        // exactly as before.
        //
        // Reference deferral applies only to the kinds in
        // `kind_defers_reference_paths`: tools whose noetl-tools `execute`
        // renders the WHOLE `config.config` first (`parse_config` ->
        // `render_value`) and that the worker does not inspect before that
        // render. Every other kind (wasm: no template pass at all; mcp /
        // agent: catalog `server` and `tools` read pre-render; task_sequence,
        // rhai, container, transfer, nats, ...) keeps keychain-only deferral,
        // i.e. eager rendering exactly as before.
        //
        // Within an allowlisted kind it applies only to tool-specific fields.
        // `ENVELOPE_KEYS` are read before any tool rendering: `kind`,
        // `timeout`, `retry`, `auth` are typed `ToolConfig` fields
        // (registry.rs; a deferred `timeout: Option<u64>` would fail), the
        // worker takes `on_provider_error` out and reads `sink` (a bool) off
        // the unrendered config (worker_command.rs). They keep keychain-only
        // deferral. So does a top-level entry whose KEY is a template: its
        // rendered name is unknown until rendered (it may become `timeout`).
        // Object keys are never reference-deferred (the tools engine never
        // renders keys).
        //
        // Known limits (see `render_value_deferring_keychain_and_references`):
        // `{{ ctx.search.offers }}` / `workload.` / `steps.` aliases still
        // render eagerly (the worker's `accessor_paths` ignores `.`-prefixed
        // names: follow-up); templates applying any filter without verified
        // worker parity (`REFERENCE_PARITY_FILTERS`), or a `{% filter %}`
        // block, render eagerly; a deferred string is typed by the noetl-tools
        // engine on the worker, not by `render_leaf` / `strict_types`; only an
        // object whose `_ref`/`_uri` is a `noetl://` string counts as a
        // reference container. In an iteration command a whole-string `args`
        // renders eagerly so loop variables can still be injected into it.
        // End to end this needs the worker fixes (`path_satisfiable` using
        // `object_has_locator`; keep the sole task label after hydration).
        const ENVELOPE_KEYS: [&str; 6] = [
            "kind",
            "timeout",
            "retry",
            "auth",
            "sink",
            "on_provider_error",
        ];
        let config = match config_value {
            // `ToolCall::config` is a map, so an allowlisted kind always lands
            // here; the arm below is the non-allowlisted path.
            Some(serde_json::Value::Object(map)) if kind_defers_reference_paths(&tool.kind) => {
                let mut out = serde_json::Map::new();
                for (k, v) in map {
                    // Render each entry as a one-key object so its key goes
                    // through the same (keychain-only) key handling as before.
                    // In an ITERATION command a whole-string `args` (or its
                    // serde alias `input`, should it reach the config) stays
                    // eager too: `build_iteration_command` injects `item` /
                    // `_index` / `_total` only into an `args` OBJECT, so a
                    // deferred `args: "{{ search }}"` would lose them (R3b-2).
                    // A plain step has no injection, so its whole-string
                    // `args` stays deferrable, as do leaves inside an `args`
                    // object.
                    let whole_string_args =
                        for_iteration && matches!(k.as_str(), "args" | "input") && v.is_string();
                    let keychain_only = ENVELOPE_KEYS.contains(&k.as_str())
                        || whole_string_args
                        || crate::template::contains_template_syntax(&k);
                    let entry = serde_json::Value::Object(std::iter::once((k, v)).collect());
                    let rendered = if keychain_only {
                        self.renderer
                            .render_value_deferring_keychain(&entry, context)?
                    } else {
                        self.renderer
                            .render_value_deferring_keychain_and_references(&entry, context)?
                    };
                    if let serde_json::Value::Object(m) = rendered {
                        out.extend(m);
                    }
                }
                Some(serde_json::Value::Object(out))
            }
            Some(cfg) => Some(
                self.renderer
                    .render_value_deferring_keychain(&cfg, context)?,
            ),
            None => None,
        };

        Ok(ToolCommand {
            kind,
            config,
            timeout: None,
        })
    }

    /// Build a command for a playbook call (nested execution).
    #[allow(clippy::too_many_arguments)]
    pub fn build_playbook_call(
        &self,
        command_id: i64,
        execution_id: i64,
        catalog_id: i64,
        parent_event_id: i64,
        step_name: &str,
        playbook_path: &str,
        playbook_version: Option<&str>,
        args: Option<&serde_json::Value>,
        context: &HashMap<String, serde_json::Value>,
    ) -> Command {
        let config = serde_json::json!({
            "path": playbook_path,
            "version": playbook_version.unwrap_or("latest"),
            "args": args.cloned().unwrap_or(serde_json::Value::Null),
        });

        Command {
            command_id,
            execution_id,
            catalog_id,
            parent_event_id,
            step_name: step_name.to_string(),
            tool: ToolCommand {
                kind: "playbook".to_string(),
                config: Some(config),
                timeout: None,
            },
            context: Some(context.clone()),
            metadata: None,
            iterator: None,
        }
    }

    /// Build a noop command (for steps without tools).
    pub fn build_noop_command(
        &self,
        command_id: i64,
        execution_id: i64,
        catalog_id: i64,
        parent_event_id: i64,
        step_name: &str,
        context: &HashMap<String, serde_json::Value>,
    ) -> Command {
        Command {
            command_id,
            execution_id,
            catalog_id,
            parent_event_id,
            step_name: step_name.to_string(),
            tool: ToolCommand {
                kind: "noop".to_string(),
                config: None,
                timeout: None,
            },
            context: Some(context.clone()),
            metadata: None,
            iterator: None,
        }
    }
}

/// Render a pipeline (task_sequence) config, preserving `set:` and
/// `input:`/`args:` blocks that the worker's task_sequence tool
/// evaluates at runtime.
///
/// The pipeline config is an array of single-key objects:
/// `[{"label": {"kind": ..., "set": {...}, "args": {...}, ...}}, ...]`
///
/// For each item the function:
/// 1. Extracts `set` and `args` from the inner spec (these contain
///    runtime-only templates like `{{ output }}` and inter-item
///    context vars).
/// 2. Renders everything else (credential aliases, execution_id,
///    step variables — all resolvable at command-build time).
/// 3. Restores `set` verbatim and `args` as `input` (the key name
///    the worker's task_sequence reads; serde serialized `input:`
///    from YAML as `args` because that's ToolSpec's field name).
fn render_pipeline_config(
    renderer: &TemplateRenderer,
    config: &serde_json::Value,
    context: &HashMap<String, serde_json::Value>,
) -> CoreResult<serde_json::Value> {
    let arr = match config.as_array() {
        Some(a) => a,
        None => return renderer.render_value(config, context),
    };

    let mut result = Vec::with_capacity(arr.len());
    for item in arr {
        let obj = match item.as_object() {
            Some(o) => o,
            None => {
                result.push(renderer.render_value(item, context)?);
                continue;
            }
        };

        let mut rendered_item = serde_json::Map::new();
        for (label, spec) in obj {
            let spec_obj = match spec.as_object() {
                Some(o) => o,
                None => {
                    rendered_item.insert(label.clone(), renderer.render_value(spec, context)?);
                    continue;
                }
            };

            // Stash runtime-only keys before rendering.
            // These contain template expressions that reference
            // `output` (tool result data) or pipeline-internal
            // variables set by previous steps' `set:` blocks,
            // which don't exist at server-side render time —
            // they're only available worker-side after tool
            // execution.
            let set_block = spec_obj.get("set").cloned();
            let args_block = spec_obj.get("args").cloned();
            let spec_block = spec_obj.get("spec").cloned();
            let command_block = spec_obj.get("command").cloned();

            // Build a spec without runtime-only keys.  `spec`
            // carries `policy.rules[].then.set` whose templates
            // (e.g. `{{ output.data.counter }}`) must be
            // evaluated worker-side, not server-side.
            // `command` is also deferred because pipeline steps
            // can reference variables set by previous steps'
            // `set:` blocks (e.g. `{{ iter.processed_item.item_name }}`
            // in a postgres command after a python step that sets it).
            let filtered: serde_json::Map<String, serde_json::Value> = spec_obj
                .iter()
                .filter(|(k, _)| {
                    k.as_str() != "set"
                        && k.as_str() != "args"
                        && k.as_str() != "spec"
                        && k.as_str() != "command"
                })
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();

            // noetl/ai-meta#124: render the non-deferred fields, but DEFER
            // (preserve verbatim) any template that references a value
            // unresolved at command-build time — e.g. `url`/`params` that
            // reference `{{ iter.* }}` or a sibling sub-task's result, which a
            // PRIOR sub-task's `set:` block only produces at worker runtime.
            // Rendering those now (Chainable) collapses them to empty before
            // task_sequence's per-sub-task binding runs; the worker re-renders
            // the deferred templates against the running context.
            let rendered = renderer
                .render_value_deferring_unresolved(&serde_json::Value::Object(filtered), context)?;
            let mut rendered_spec = match rendered {
                serde_json::Value::Object(m) => m,
                other => {
                    rendered_item.insert(label.clone(), other);
                    continue;
                }
            };

            // Restore `set:` verbatim — evaluated post-execution
            // by task_sequence with `output` in scope.
            if let Some(set) = set_block {
                rendered_spec.insert("set".to_string(), set);
            }

            // Restore `args` as `input` — the key the worker's
            // task_sequence reads.  ToolSpec serializes the
            // `#[serde(alias = "input")]` field as `args`; we
            // rename it back so forward-only resolution works.
            if let Some(args) = args_block {
                rendered_spec.insert("input".to_string(), args);
            }

            // Restore `spec` verbatim — policy rules inside it
            // contain `{{ output.data.* }}` templates resolved
            // by the worker's task_sequence after execution.
            if let Some(spec) = spec_block {
                rendered_spec.insert("spec".to_string(), spec);
            }

            // Restore `command` verbatim — pipeline steps may
            // reference variables set by previous steps' `set:`
            // blocks (e.g. `{{ iter.processed_item.item_name }}`).
            // The worker's task_sequence renders these after each
            // step completes and the `set:` variables are applied.
            if let Some(cmd) = command_block {
                rendered_spec.insert("command".to_string(), cmd);
            }

            rendered_item.insert(label.clone(), serde_json::Value::Object(rendered_spec));
        }
        result.push(serde_json::Value::Object(rendered_item));
    }
    Ok(serde_json::Value::Array(result))
}

/// Tool kinds whose single-tool config may carry reference-deferred templates
/// (noetl/server#595). Verified against noetl-tools 6.4.2 and the worker's
/// dispatch path: each of these tools' `execute` starts with `parse_config`,
/// which renders the whole `config.config` (`render_value`) before reading any
/// field (`ducklake` delegates to `duckdb`), and the worker reads nothing from
/// their config before that render except the `ENVELOPE_KEYS` fields kept
/// eager in `build_tool_command`. Any other kind keeps keychain-only
/// deferral (eager rendering as before).
///
/// Conservative scope: rhai, container, transfer, nats, artifact, noop and
/// subscription can be added in a follow-up once each is verified the same way.
fn kind_defers_reference_paths(kind: &crate::playbook::ToolKind) -> bool {
    use crate::playbook::ToolKind;
    matches!(
        kind,
        ToolKind::Http
            | ToolKind::Python
            | ToolKind::Playbook
            | ToolKind::Postgres
            | ToolKind::Duckdb
            | ToolKind::Ducklake
            | ToolKind::Shell
            | ToolKind::Script
            | ToolKind::Snowflake
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playbook::ToolKind;

    #[test]
    fn test_command_serialization() {
        let mut context = HashMap::new();
        context.insert("key".to_string(), serde_json::json!("value"));

        let command = Command {
            command_id: 12345,
            execution_id: 67890,
            catalog_id: 11111,
            parent_event_id: 22222,
            step_name: "test_step".to_string(),
            tool: ToolCommand {
                kind: "http".to_string(),
                config: Some(serde_json::json!({
                    "url": "https://example.com",
                    "method": "GET"
                })),
                timeout: Some(30),
            },
            context: Some(context),
            metadata: None,
            iterator: None,
        };

        let json = serde_json::to_string(&command).unwrap();
        assert!(json.contains("test_step"));
        assert!(json.contains("http"));
        assert!(json.contains("example.com"));
    }

    #[test]
    fn test_build_command() {
        let builder = CommandBuilder::new();
        let step = Step {
            step: "test_step".to_string(),
            desc: None,
            spec: None,
            when: None,
            args: None,
            vars: None,
            set_vars: None,
            r#loop: None,
            tool: ToolDefinition::Single(Box::new(ToolSpec {
                kind: ToolKind::Http,
                auth: None,
                libs: None,
                args: None,
                code: None,
                url: Some("https://{{ host }}/api".to_string()),
                method: Some("GET".to_string()),
                query: None,
                command: None,
                connection: None,
                params: None,
                headers: None,
                eval: None,
                output_select: None,
                extra: HashMap::new(),
            })),
            next: None,
        };

        let mut context = HashMap::new();
        context.insert("host".to_string(), serde_json::json!("example.com"));

        let command = builder
            .build_command(1, 2, 3, 4, &step, &context, None)
            .unwrap();

        assert_eq!(command.step_name, "test_step");
        assert_eq!(command.tool.kind, "http");

        // Check that template was rendered
        let config = command.tool.config.unwrap();
        assert_eq!(
            config.get("url").and_then(|v| v.as_str()),
            Some("https://example.com/api")
        );
    }

    #[test]
    fn test_build_iteration_command() {
        let builder = CommandBuilder::new();
        let step = Step {
            step: "process_item".to_string(),
            desc: None,
            spec: None,
            when: None,
            args: None,
            vars: None,
            set_vars: None,
            r#loop: None,
            tool: ToolDefinition::Single(Box::new(ToolSpec {
                kind: ToolKind::Python,
                auth: None,
                libs: None,
                args: None,
                code: Some("return {'item': '{{ item }}'}".to_string()),
                url: None,
                method: None,
                query: None,
                command: None,
                connection: None,
                params: None,
                headers: None,
                eval: None,
                output_select: None,
                extra: HashMap::new(),
            })),
            next: None,
        };

        let context = HashMap::new();
        let iterator = IteratorMetadata {
            parent_execution_id: 100,
            iterator_step: "loop_step".to_string(),
            index: 2,
            total: 5,
            item: serde_json::json!("test_value"),
            item_var: "item".to_string(),
        };

        let command = builder
            .build_iteration_command(1, 2, 3, 4, &step, &context, iterator)
            .unwrap();

        assert!(command.iterator.is_some());
        let iter = command.iterator.as_ref().unwrap();
        assert_eq!(iter.index, 2);
        assert_eq!(iter.total, 5);

        // Phase D R3b-2: tool.config.args must carry the iteration
        // variables so the worker's Python tool sees them as globals.
        let tool_cfg = command.tool.config.as_ref().expect("tool config present");
        let args = tool_cfg.get("args").expect("args injected");
        assert_eq!(args.get("item"), Some(&serde_json::json!("test_value")));
        assert_eq!(args.get("_index"), Some(&serde_json::json!(2)));
        assert_eq!(args.get("_total"), Some(&serde_json::json!(5)));
    }

    /// A looped `rhai` step, with or without authored `args`.
    fn make_rhai_loop_step(args: Option<serde_json::Value>) -> Step {
        Step {
            step: "greet".to_string(),
            desc: None,
            spec: None,
            when: None,
            args: None,
            vars: None,
            set_vars: None,
            r#loop: None,
            tool: ToolDefinition::Single(Box::new(ToolSpec {
                kind: ToolKind::Rhai,
                auth: None,
                libs: None,
                args,
                code: Some("#{ item: item, index: _index }".to_string()),
                url: None,
                method: None,
                query: None,
                command: None,
                connection: None,
                params: None,
                headers: None,
                eval: None,
                output_select: None,
                extra: HashMap::new(),
            })),
            next: None,
        }
    }

    fn rhai_iterator(item: serde_json::Value) -> IteratorMetadata {
        IteratorMetadata {
            parent_execution_id: 100,
            iterator_step: "greet".to_string(),
            index: 1,
            total: 3,
            item,
            item_var: "item".to_string(),
        }
    }

    /// The worker's rhai tool reads `args` as `HashMap<String, String>`, so a
    /// looped rhai command must not get the iterator item, `_index` or
    /// `_total` injected into `config.args` (numbers there fail the worker's
    /// config parse). The authored args stay exactly as written.
    #[test]
    fn test_build_iteration_command_rhai_leaves_authored_args_untouched() {
        let builder = CommandBuilder::new();
        let step = make_rhai_loop_step(Some(serde_json::json!({"greeting": "hello"})));
        let command = builder
            .build_iteration_command(
                1,
                2,
                3,
                4,
                &step,
                &HashMap::new(),
                rhai_iterator(serde_json::json!("Weed")),
            )
            .unwrap();

        assert_eq!(command.tool.kind, "rhai");
        let cfg = command.tool.config.as_ref().expect("tool config present");
        assert_eq!(
            cfg.get("args"),
            Some(&serde_json::json!({"greeting": "hello"})),
            "authored rhai args must not gain item/_index/_total"
        );
        let args = cfg["args"].as_object().unwrap();
        for k in ["item", "_index", "_total"] {
            assert!(!args.contains_key(k), "rhai args must not carry {k}");
        }
    }

    /// No authored args on a looped rhai step: no `args` key is created.
    #[test]
    fn test_build_iteration_command_rhai_creates_no_args() {
        let builder = CommandBuilder::new();
        let step = make_rhai_loop_step(None);
        let command = builder
            .build_iteration_command(
                1,
                2,
                3,
                4,
                &step,
                &HashMap::new(),
                rhai_iterator(serde_json::json!(7)),
            )
            .unwrap();
        let cfg = command.tool.config.as_ref().expect("tool config present");
        assert!(
            cfg.get("args").is_none(),
            "no args object may be created for rhai: {cfg}"
        );
        assert!(cfg.get("code").is_some());
    }

    /// The rhai scope gets the iteration variables from `Command.context`:
    /// flat and under `iter`, as native JSON (an integer `_index`, the item
    /// with its own type), for every item type.
    #[test]
    fn test_build_iteration_command_rhai_context_keeps_typed_values() {
        let builder = CommandBuilder::new();
        let items = [
            serde_json::json!(42),
            serde_json::json!(2.5),
            serde_json::json!("Dunsmuir"),
            serde_json::json!({"city": "Weed", "elev": 3466}),
            serde_json::json!([1, "two", null]),
            serde_json::json!(true),
            serde_json::Value::Null,
        ];
        for item in items {
            for args in [None, Some(serde_json::json!({"greeting": "hello"}))] {
                let step = make_rhai_loop_step(args.clone());
                let command = builder
                    .build_iteration_command(
                        1,
                        2,
                        3,
                        4,
                        &step,
                        &HashMap::new(),
                        rhai_iterator(item.clone()),
                    )
                    .unwrap();
                let cfg = command.tool.config.as_ref().unwrap();
                assert_eq!(cfg.get("args"), args.as_ref(), "item {item}");

                let ctx = command.context.as_ref().expect("iteration context");
                assert_eq!(ctx.get("item"), Some(&item), "item {item}");
                assert_eq!(ctx.get("_index"), Some(&serde_json::json!(1)));
                assert!(ctx["_index"].is_i64(), "_index stays an integer");
                assert_eq!(ctx.get("_total"), Some(&serde_json::json!(3)));
                assert!(ctx["_total"].is_i64(), "_total stays an integer");
                assert_eq!(
                    ctx.get("iter"),
                    Some(&serde_json::json!({"item": item, "_index": 1, "_total": 3})),
                    "item {item}"
                );
                assert_eq!(command.iterator.as_ref().unwrap().index, 1);
            }
        }
    }

    #[test]
    fn test_build_noop_command() {
        let builder = CommandBuilder::new();
        let mut context = HashMap::new();
        context.insert("key".to_string(), serde_json::json!("value"));

        let command = builder.build_noop_command(1, 2, 3, 4, "noop_step", &context);

        assert_eq!(command.tool.kind, "noop");
        assert!(command.tool.config.is_none());
    }

    #[test]
    fn test_build_pipeline_command() {
        let builder = CommandBuilder::new();

        // Create a pipeline with multiple tasks
        let mut fetch_task = HashMap::new();
        fetch_task.insert(
            "fetch".to_string(),
            ToolSpec {
                kind: ToolKind::Http,
                auth: None,
                libs: None,
                args: None,
                code: None,
                url: Some("https://api.example.com".to_string()),
                method: Some("GET".to_string()),
                query: None,
                command: None,
                connection: None,
                params: None,
                headers: None,
                eval: None,
                output_select: None,
                extra: HashMap::new(),
            },
        );

        let mut transform_task = HashMap::new();
        transform_task.insert(
            "transform".to_string(),
            ToolSpec {
                kind: ToolKind::Python,
                auth: None,
                libs: None,
                args: None,
                code: Some("result = {'processed': True}".to_string()),
                url: None,
                method: None,
                query: None,
                command: None,
                connection: None,
                params: None,
                headers: None,
                eval: None,
                output_select: None,
                extra: HashMap::new(),
            },
        );

        let step = Step {
            step: "pipeline_step".to_string(),
            desc: None,
            spec: None,
            when: None,
            args: None,
            vars: None,
            set_vars: None,
            r#loop: None,
            tool: ToolDefinition::Pipeline(vec![
                crate::playbook::PipelineItem::Nested(fetch_task),
                crate::playbook::PipelineItem::Nested(transform_task),
            ]),
            next: None,
        };

        let context = HashMap::new();

        let command = builder
            .build_command(1, 2, 3, 4, &step, &context, None)
            .unwrap();

        assert_eq!(command.step_name, "pipeline_step");
        assert_eq!(command.tool.kind, "task_sequence");
        assert!(command.tool.config.is_some());
    }

    /// noetl/ai-meta#124: in a distributed `task_sequence`, a later sub-task's
    /// templates that reference a value a PRIOR sub-task produces at runtime —
    /// a forward `set:`, a policy-rule `set:`, or a sibling result — must be
    /// preserved VERBATIM by the server's command build so the worker's
    /// task_sequence renders them per-sub-task against the running context.
    /// Before the fix they were rendered against the step-entry context at
    /// build time and collapsed to empty (Chainable undefined), so
    /// `fetch_batch`'s `{{ iter.data_type }}` URL segment vanished → 404 → 0
    /// rows.  Resolvable fields (`{{ api_url }}`) still render now.
    #[test]
    fn test_pipeline_defers_forward_policy_and_sibling_bindings() {
        let renderer = TemplateRenderer::new();

        // Step-entry context: `api_url` is resolvable now; `iter` exists as the
        // loop namespace but carries NO `fwd_dt`/`pol_dt` yet (a prior sub-task
        // `set:`s them at runtime), and the sibling label `t1` is absent.
        let mut context = HashMap::new();
        context.insert("api_url".to_string(), serde_json::json!("http://api.test"));
        context.insert("iter".to_string(), serde_json::json!({ "slot": 1 }));

        let config = serde_json::json!([
            {
                "t1": {
                    "kind": "postgres",
                    "command": "SELECT 1",
                    "set": { "iter.fwd_dt": "{{ output.data.dt }}" },
                    "spec": { "policy": { "rules": [
                        { "else": { "then": { "do": "continue",
                            "set": { "iter.pol_dt": "{{ output.data.dt }}" } } } }
                    ] } }
                }
            },
            {
                "t2": {
                    "kind": "http",
                    "method": "GET",
                    "url": "{{ api_url }}/v1/{{ iter.fwd_dt }}",
                    "params": {
                        "fwd": "{{ iter.fwd_dt }}",
                        "pol": "{{ iter.pol_dt }}",
                        "sib": "{{ t1.dt }}",
                        "sibd": "{{ t1.data.dt }}",
                        "resolvable": "{{ api_url }}"
                    }
                }
            }
        ]);

        let out = render_pipeline_config(&renderer, &config, &context).unwrap();
        let arr = out.as_array().unwrap();

        // t1 keeps `set` + `spec` verbatim (runtime-only, restored as-is).
        let t1 = &arr[0]["t1"];
        assert_eq!(
            t1["set"]["iter.fwd_dt"],
            serde_json::json!("{{ output.data.dt }}")
        );
        assert!(t1["spec"]["policy"]["rules"].is_array());

        let t2 = &arr[1]["t2"];

        // The mixed url references an unresolved path → the WHOLE string is
        // deferred verbatim so the worker resolves both `api_url` and the
        // runtime ref.  (Pre-resolving `api_url` server-side buys nothing.)
        assert_eq!(
            t2["url"],
            serde_json::json!("{{ api_url }}/v1/{{ iter.fwd_dt }}"),
            "mixed url with a runtime ref must defer verbatim"
        );

        // FWD / POL / SIB / SIBD all preserved verbatim (non-empty for the
        // worker to render); the resolvable-only field renders now.
        let p = &t2["params"];
        assert_eq!(p["fwd"], serde_json::json!("{{ iter.fwd_dt }}"));
        assert_eq!(p["pol"], serde_json::json!("{{ iter.pol_dt }}"));
        assert_eq!(p["sib"], serde_json::json!("{{ t1.dt }}"));
        assert_eq!(p["sibd"], serde_json::json!("{{ t1.data.dt }}"));
        assert_eq!(
            p["resolvable"],
            serde_json::json!("http://api.test"),
            "a fully-resolvable field must still render at build time"
        );
    }

    // ---- ctx / workload namespace shim tests (noetl/ai-meta#74) ----

    fn make_http_step_with_url(url: &str) -> Step {
        Step {
            step: "test_step".to_string(),
            desc: None,
            spec: None,
            when: None,
            args: None,
            vars: None,
            set_vars: None,
            r#loop: None,
            tool: ToolDefinition::Single(Box::new(ToolSpec {
                kind: ToolKind::Http,
                auth: None,
                libs: None,
                args: None,
                code: None,
                url: Some(url.to_string()),
                method: Some("GET".to_string()),
                query: None,
                command: None,
                connection: None,
                params: None,
                headers: None,
                eval: None,
                output_select: None,
                extra: HashMap::new(),
            })),
            next: None,
        }
    }

    /// `{{ ctx.foo }}` resolves to the flat dispatch context value for `foo`.
    #[test]
    fn test_build_command_exposes_ctx_namespace() {
        let builder = CommandBuilder::new();
        let step = make_http_step_with_url("https://example.com/{{ ctx.foo }}");

        let mut context = HashMap::new();
        context.insert("foo".to_string(), serde_json::json!(42));

        let command = builder
            .build_command(1, 2, 3, 4, &step, &context, None)
            .unwrap();

        let config = command.tool.config.unwrap();
        assert_eq!(
            config.get("url").and_then(|v| v.as_str()),
            Some("https://example.com/42"),
            "{{ ctx.foo }} should resolve to 42 via the ctx namespace shim"
        );
        // The server-side render resolved `{{ ctx.foo }}` transiently (asserted
        // above).  The PERSISTED context is now FLAT — it carries the bare vars
        // but NOT the `ctx`/`workload` self-copies (noetl/ai-meta#103: persisting
        // them doubled/tripled the command payload).  The worker rebuilds the
        // shims at render time for its own pipeline `input:` templates.
        let persisted = command.context.unwrap();
        assert!(
            persisted.contains_key("foo"),
            "persisted context keeps the flat dispatch vars"
        );
        assert!(
            !persisted.contains_key("ctx"),
            "persisted context must NOT carry the ctx self-copy — that was the 5MB bloat"
        );
    }

    /// `{{ workload.foo }}` resolves to the flat dispatch context value for `foo`
    /// when no structured workload block was pre-populated.
    #[test]
    fn test_build_command_exposes_workload_namespace() {
        let builder = CommandBuilder::new();
        let step = make_http_step_with_url("https://example.com/{{ workload.foo }}");

        let mut context = HashMap::new();
        context.insert("foo".to_string(), serde_json::json!(42));

        let command = builder
            .build_command(1, 2, 3, 4, &step, &context, None)
            .unwrap();

        let config = command.tool.config.unwrap();
        assert_eq!(
            config.get("url").and_then(|v| v.as_str()),
            Some("https://example.com/42"),
            "{{ workload.foo }} should resolve to 42 via the workload namespace shim"
        );
    }

    /// When the incoming context already has `workload` (the structured YAML
    /// workload block, inserted by execute.rs:453), the shim must NOT clobber it.
    #[test]
    fn test_build_command_preserves_existing_workload() {
        let builder = CommandBuilder::new();
        let step = make_http_step_with_url("https://example.com/{{ workload.session_token }}");

        let mut context = HashMap::new();
        // Simulate what execute.rs:453 does: insert the structured workload object.
        context.insert(
            "workload".to_string(),
            serde_json::json!({ "session_token": "abc123" }),
        );
        context.insert("foo".to_string(), serde_json::json!(99));

        let command = builder
            .build_command(1, 2, 3, 4, &step, &context, None)
            .unwrap();

        let config = command.tool.config.unwrap();
        assert_eq!(
            config.get("url").and_then(|v| v.as_str()),
            Some("https://example.com/abc123"),
            "existing workload.session_token must survive — shim must not clobber"
        );
    }

    /// Flat top-level keys are still accessible alongside `{{ ctx.foo }}`.
    #[test]
    fn test_build_command_preserves_flat_top_level_keys() {
        let builder = CommandBuilder::new();
        // Template uses both a flat key and a ctx-namespaced key.
        let step = make_http_step_with_url("https://{{ host }}/{{ ctx.path }}");

        let mut context = HashMap::new();
        context.insert("host".to_string(), serde_json::json!("example.com"));
        context.insert("path".to_string(), serde_json::json!("api/v1"));

        let command = builder
            .build_command(1, 2, 3, 4, &step, &context, None)
            .unwrap();

        let config = command.tool.config.unwrap();
        assert_eq!(
            config.get("url").and_then(|v| v.as_str()),
            Some("https://example.com/api/v1"),
            "flat top-level key {{ host }} and ctx-namespaced {{ ctx.path }} must both resolve"
        );
    }

    /// In a loop iteration, the iterator variable is visible through
    /// `{{ ctx.<item_var> }}` because the shim is applied AFTER the
    /// iterator insertions.
    #[test]
    fn test_build_iteration_command_ctx_includes_iterator_var() {
        let builder = CommandBuilder::new();
        let step = make_http_step_with_url("https://example.com/{{ ctx.num }}");

        let context = HashMap::new();
        let iterator = IteratorMetadata {
            parent_execution_id: 100,
            iterator_step: "loop_step".to_string(),
            index: 0,
            total: 3,
            item: serde_json::json!(42),
            item_var: "num".to_string(),
        };

        let command = builder
            .build_iteration_command(1, 2, 3, 4, &step, &context, iterator)
            .unwrap();

        let config = command.tool.config.unwrap();
        assert_eq!(
            config.get("url").and_then(|v| v.as_str()),
            Some("https://example.com/42"),
            "{{ ctx.num }} must resolve to 42 via the ctx shim in an iteration command"
        );
        // The server-side render resolved `{{ ctx.num }}` transiently (above).
        // The persisted iter_context is FLAT — the iterator var is present so the
        // worker can rebuild the shim + resolve, but the `ctx` self-copy is gone
        // (noetl/ai-meta#103 payload dedup).
        let persisted = command.context.unwrap();
        assert!(
            persisted.contains_key("num"),
            "persisted iter_context keeps the iterator var"
        );
        assert!(
            !persisted.contains_key("ctx"),
            "persisted iter_context must NOT carry the ctx self-copy"
        );
    }

    // ---- reference-backed template deferral (noetl/server#595) ----

    const DEFERRED_PAYLOAD: &str = "{{ search.offers | default({}) }}";

    /// Context with `search` as the bounded reference summary the server holds
    /// for an externalised LIST-STEP (task_sequence, single `offers` label)
    /// result. It stands for a >300KB child result (e.g. 1.3MB) that the
    /// worker's 100KB inline budget pushed into the result tier: only `status`,
    /// a summarised `data` and the locators are here, not `offers` itself.
    fn reference_summary_context() -> HashMap<String, serde_json::Value> {
        let mut context = HashMap::new();
        context.insert(
            "search".to_string(),
            serde_json::json!({
                "status": "success",
                "data": {"offers": {"content": {"_len": 300000}}},
                "_ref": "noetl://execution/1/result/search/9",
                "_store": "db",
                "_uri": "noetl://default/default/results/1/search/0/0/1"
            }),
        );
        context.insert(
            "steps".to_string(),
            serde_json::json!({
                "search": {"context": {"result": {"reference": {
                    "ref": "noetl://execution/1/result/search/9"
                }}}}
            }),
        );
        context
    }

    fn step_with_args(kind: ToolKind, url: &str, args: serde_json::Value) -> Step {
        let mut step = make_http_step_with_url(url);
        if let ToolDefinition::Single(spec) = &mut step.tool {
            spec.kind = kind;
            spec.args = Some(args);
        }
        step
    }

    fn built_config(
        step: &Step,
        context: &HashMap<String, serde_json::Value>,
    ) -> serde_json::Value {
        CommandBuilder::new()
            .build_command(1, 2, 3, 4, step, context, None)
            .unwrap()
            .tool
            .config
            .expect("tool config present")
    }

    /// (a) A path missing under a reference summary is deferred verbatim, so
    /// the worker hydrates `search` and renders the real `offers` (on main
    /// this rendered `{}`).
    #[test]
    fn single_tool_defers_path_missing_under_reference_summary() {
        let step = step_with_args(
            ToolKind::Http,
            "https://x/offers",
            serde_json::json!({"payload": DEFERRED_PAYLOAD}),
        );
        let cfg = built_config(&step, &reference_summary_context());
        assert_eq!(cfg["args"]["payload"], serde_json::json!(DEFERRED_PAYLOAD));
        assert_eq!(cfg["url"], serde_json::json!("https://x/offers"));
    }

    /// (b) Paths that resolve on the reference summary still render eagerly.
    #[test]
    fn single_tool_renders_resolvable_reference_paths_eagerly() {
        let step = step_with_args(
            ToolKind::Http,
            "https://x/{{ search._uri }}",
            serde_json::json!({"r": "{{ search._ref }}", "s": "{{ search.status }}"}),
        );
        let cfg = built_config(&step, &reference_summary_context());
        assert_eq!(
            cfg["args"]["r"],
            serde_json::json!("noetl://execution/1/result/search/9")
        );
        assert_eq!(cfg["args"]["s"], serde_json::json!("success"));
        assert_eq!(
            cfg["url"],
            serde_json::json!("https://x/noetl://default/default/results/1/search/0/0/1")
        );
    }

    /// (c) Unresolved paths under a non-reference root (or no root at all)
    /// keep today's eager rendering.
    #[test]
    fn single_tool_non_reference_unresolved_renders_as_before() {
        let mut context = reference_summary_context();
        context.insert("plain".to_string(), serde_json::json!({"a": 1}));
        let step = step_with_args(
            ToolKind::Http,
            "https://x/",
            serde_json::json!({
                "fb": "{{ nothere.x | default('fallback') }}",
                "obj": "{{ plain.missing | default({}) }}"
            }),
        );
        let cfg = built_config(&step, &context);
        assert_eq!(cfg["args"]["fb"], serde_json::json!("fallback"));
        assert_eq!(cfg["args"]["obj"], serde_json::json!({}));
    }

    /// (d) `keychain.*` is still deferred, also next to a reference path, and
    /// a keychain value present in the render context never leaks into the
    /// command.
    #[test]
    fn single_tool_keychain_still_deferred_with_reference_paths() {
        let only_keychain = "Bearer {{ keychain.api.token }}";
        let mixed = "{{ keychain.api.token }}:{{ search.offers }}";
        let mut context = reference_summary_context();
        context.insert(
            "keychain".to_string(),
            serde_json::json!({"api": {"token": "s3cr3t"}}),
        );
        let step = step_with_args(
            ToolKind::Http,
            "https://x/",
            serde_json::json!({"auth": only_keychain, "mixed": mixed}),
        );
        let command = CommandBuilder::new()
            .build_command(1, 2, 3, 4, &step, &context, None)
            .unwrap();
        let cfg = command.tool.config.as_ref().expect("tool config present");
        assert_eq!(cfg["args"]["auth"], serde_json::json!(only_keychain));
        assert_eq!(cfg["args"]["mixed"], serde_json::json!(mixed));
        let tool_json = serde_json::to_string(&command.tool).unwrap();
        assert!(!tool_json.contains("s3cr3t"), "secret leaked: {tool_json}");
    }

    /// Envelope fields noetl-tools deserialises before tool rendering keep
    /// eager rendering (keychain-only deferral), even under a reference root.
    #[test]
    fn single_tool_envelope_fields_stay_eager() {
        let mut step = step_with_args(
            ToolKind::Http,
            "https://x/",
            serde_json::json!({"payload": DEFERRED_PAYLOAD}),
        );
        let auth = serde_json::json!({"type": "bearer", "token": "{{ keychain.api.token }}"});
        if let ToolDefinition::Single(spec) = &mut step.tool {
            spec.auth = Some(auth.clone());
            spec.extra.insert(
                "timeout".to_string(),
                serde_json::json!("{{ search.missing | default(30) }}"),
            );
        }
        let cfg = built_config(&step, &reference_summary_context());
        assert_eq!(cfg["timeout"], serde_json::json!(30));
        assert_eq!(cfg["auth"], auth);
        // Tool-specific fields are still deferred.
        assert_eq!(cfg["args"]["payload"], serde_json::json!(DEFERRED_PAYLOAD));
    }

    /// Mixed and exact deferred leaves come back whole through the builder,
    /// also with strict typing.
    #[test]
    fn single_tool_mixed_deferred_string_is_verbatim() {
        let step = step_with_args(
            ToolKind::Http,
            "https://x/",
            serde_json::json!({
                "mixed": "prefix {{ search.offers }}",
                "exact": "{{ search.offers }}"
            }),
        );
        let context = reference_summary_context();
        for builder in [
            CommandBuilder::new(),
            CommandBuilder::with_options(false, TemplateOptions::default().with_strict_types(true)),
        ] {
            let command = builder
                .build_command(1, 2, 3, 4, &step, &context, None)
                .unwrap();
            let args = &command.tool.config.as_ref().unwrap()["args"];
            assert_eq!(
                args["mixed"],
                serde_json::json!("prefix {{ search.offers }}")
            );
            assert_eq!(args["exact"], serde_json::json!("{{ search.offers }}"));
        }
    }

    /// Pinned current behaviour: the `ctx.` alias is not recognised as a
    /// reference path and still renders eagerly. The worker's
    /// `accessor_paths` ignores `.`-prefixed step names, so deferring it would
    /// fetch nothing (worker follow-up).
    #[test]
    fn single_tool_ctx_alias_still_renders_eagerly() {
        let step = step_with_args(
            ToolKind::Http,
            "https://x/",
            serde_json::json!({"payload": "{{ ctx.search.offers | default({}) }}"}),
        );
        let cfg = built_config(&step, &reference_summary_context());
        assert_eq!(cfg["args"]["payload"], serde_json::json!({}));
    }

    /// Atomic item context keeps `steps.<root>` for a reference-backed root so
    /// the worker can hydrate it, and nothing else from `steps`. The renderer
    /// gates deferral on the FULL context (with `steps`); projection happens
    /// afterwards, so the payload is still deferred.
    #[test]
    fn atomic_item_context_keeps_steps_locator_for_reference_root() {
        let mut context = reference_summary_context();
        if let Some(serde_json::Value::Object(steps)) = context.get_mut("steps") {
            steps.insert("other".to_string(), serde_json::json!({"context": {}}));
        }
        context.insert("unrelated".to_string(), serde_json::json!({"x": 1}));
        let step = step_with_args(
            ToolKind::Http,
            "https://x/",
            serde_json::json!({"payload": DEFERRED_PAYLOAD}),
        );
        let command = CommandBuilder::with_atomic_item_context(true)
            .build_command(1, 2, 3, 4, &step, &context, None)
            .unwrap();
        assert_eq!(
            command.tool.config.as_ref().unwrap()["args"]["payload"],
            serde_json::json!(DEFERRED_PAYLOAD),
            "atomic mode must still defer the reference path"
        );
        let out = command.context.expect("context present");
        assert!(out.contains_key("search"));
        assert!(!out.contains_key("unrelated"));
        assert_eq!(
            out["steps"]["search"], context["steps"]["search"],
            "steps.search locator must be retained"
        );
        assert!(out["steps"].get("other").is_none());
    }

    /// (e) A looped single tool defers the same payload and still gets its
    /// iteration variables injected into `args`.
    #[test]
    fn iteration_command_defers_reference_path_and_injects_args() {
        let step = step_with_args(
            ToolKind::Python,
            "https://x/",
            serde_json::json!({"payload": DEFERRED_PAYLOAD}),
        );
        let iterator = IteratorMetadata {
            parent_execution_id: 100,
            iterator_step: "loop_step".to_string(),
            index: 1,
            total: 3,
            item: serde_json::json!("it"),
            item_var: "item".to_string(),
        };
        let command = CommandBuilder::new()
            .build_iteration_command(1, 2, 3, 4, &step, &reference_summary_context(), iterator)
            .unwrap();
        let args = &command.tool.config.as_ref().unwrap()["args"];
        assert_eq!(args["payload"], serde_json::json!(DEFERRED_PAYLOAD));
        assert_eq!(args["item"], serde_json::json!("it"));
        assert_eq!(args["_index"], serde_json::json!(1));
        assert_eq!(args["_total"], serde_json::json!(3));
    }

    /// (f) Only allowlisted kinds (the tool renders the whole config first and
    /// the worker does not inspect it before) get reference deferral. `wasm`
    /// (no template pass), `mcp` / `agent` (fields read pre-render),
    /// `task_sequence`, `rhai` and the other kinds keep eager (keychain-only
    /// deferral) rendering: the payload becomes `{}` as before #595.
    #[test]
    fn non_allowlisted_kinds_keep_eager_rendering_of_reference_paths() {
        let context = reference_summary_context();
        for kind in [
            ToolKind::Wasm,
            ToolKind::Mcp,
            ToolKind::Agent,
            ToolKind::TaskSequence,
            ToolKind::Rhai,
            ToolKind::Container,
            ToolKind::Transfer,
            ToolKind::Nats,
            ToolKind::Noop,
        ] {
            let step = step_with_args(
                kind.clone(),
                "https://x/",
                serde_json::json!({"payload": DEFERRED_PAYLOAD}),
            );
            let cfg = built_config(&step, &context);
            assert_eq!(cfg["args"]["payload"], serde_json::json!({}), "{kind}");
        }
        for kind in [
            ToolKind::Http,
            ToolKind::Python,
            ToolKind::Playbook,
            ToolKind::Postgres,
            ToolKind::Duckdb,
            ToolKind::Ducklake,
            ToolKind::Shell,
            ToolKind::Script,
            ToolKind::Snowflake,
        ] {
            let step = step_with_args(
                kind.clone(),
                "https://x/",
                serde_json::json!({"payload": DEFERRED_PAYLOAD}),
            );
            let cfg = built_config(&step, &context);
            assert_eq!(
                cfg["args"]["payload"],
                serde_json::json!(DEFERRED_PAYLOAD),
                "{kind}"
            );
        }
    }

    /// `sink` and `on_provider_error` are read by the worker off the
    /// unrendered config, so they render eagerly even under a reference root.
    #[test]
    fn worker_pre_render_fields_stay_eager() {
        let mut step = step_with_args(
            ToolKind::Http,
            "https://x/",
            serde_json::json!({"payload": DEFERRED_PAYLOAD}),
        );
        if let ToolDefinition::Single(spec) = &mut step.tool {
            spec.extra.insert(
                "sink".to_string(),
                serde_json::json!("{{ search.missing | default(true) }}"),
            );
            spec.extra.insert(
                "on_provider_error".to_string(),
                serde_json::json!("{{ search.policy | default('continue') }}"),
            );
        }
        let cfg = built_config(&step, &reference_summary_context());
        assert_eq!(cfg["sink"], serde_json::json!(true));
        assert_eq!(cfg["on_provider_error"], serde_json::json!("continue"));
        assert_eq!(cfg["args"]["payload"], serde_json::json!(DEFERRED_PAYLOAD));
    }

    /// A templated top-level key renders its whole entry with the
    /// keychain-only renderer: here the key becomes `timeout`, and its
    /// reference-backed value must be a number, not a deferred string.
    #[test]
    fn templated_top_level_key_renders_eagerly() {
        let mut context = reference_summary_context();
        context.insert("field".to_string(), serde_json::json!("timeout"));
        let mut step = step_with_args(
            ToolKind::Http,
            "https://x/",
            serde_json::json!({"payload": DEFERRED_PAYLOAD}),
        );
        if let ToolDefinition::Single(spec) = &mut step.tool {
            spec.extra.insert(
                "{{ field }}".to_string(),
                serde_json::json!("{{ search.missing | default(30) }}"),
            );
        }
        for builder in [
            CommandBuilder::new(),
            CommandBuilder::with_options(false, TemplateOptions::default().with_strict_types(true)),
        ] {
            let cfg = builder
                .build_command(1, 2, 3, 4, &step, &context, None)
                .unwrap()
                .tool
                .config
                .unwrap();
            assert_eq!(cfg["timeout"], serde_json::json!(30));
            assert_eq!(cfg["args"]["payload"], serde_json::json!(DEFERRED_PAYLOAD));
        }
    }

    /// Builder-level parity: with no reference roots in the context, a
    /// templated top-level key and strict typing, the per-key split builds
    /// exactly what the old whole-config keychain-only render built.
    #[test]
    fn build_tool_command_matches_keychain_renderer_without_references() {
        let mut context = HashMap::new();
        context.insert(
            "plain".to_string(),
            serde_json::json!({"a": 1, "zip": "02134", "name": "x"}),
        );
        context.insert("field".to_string(), serde_json::json!("dyn"));
        let mut step = step_with_args(
            ToolKind::Http,
            "https://x/{{ plain.name }}",
            serde_json::json!({
                "a": "{{ plain.a }}",
                "zip": "{{ plain.zip }}",
                "m": "{{ plain.missing | default({}) }}",
                "mixed": "id-{{ plain.a }}",
                "kc": "{{ keychain.api.token }}"
            }),
        );
        if let ToolDefinition::Single(spec) = &mut step.tool {
            spec.extra.insert(
                "{{ field }}".to_string(),
                serde_json::json!("{{ plain.a }}"),
            );
            spec.extra
                .insert("timeout".to_string(), serde_json::json!("{{ plain.a }}"));
        }
        let ToolDefinition::Single(spec) = &step.tool else {
            unreachable!()
        };
        for builder in [
            CommandBuilder::new(),
            CommandBuilder::with_options(false, TemplateOptions::default().with_strict_types(true)),
        ] {
            let built = builder
                .build_tool_command(spec, &context, false)
                .unwrap()
                .config
                .unwrap();
            let old = builder
                .renderer
                .render_value_deferring_keychain(
                    &serde_json::to_value(ToolCall::from_spec(spec).config).unwrap(),
                    &context,
                )
                .unwrap();
            assert_eq!(built, old);
            assert!(built.get("dyn").is_some());
        }
    }

    /// A locator one level below the root (`{status, data: {_ref, _uri}}`) is
    /// recognised: the payload is deferred, `status` renders eagerly, and the
    /// atomic context keeps the `steps.search` reference entry.
    #[test]
    fn single_tool_defers_path_under_nested_locator() {
        let mut context = HashMap::new();
        context.insert(
            "search".to_string(),
            serde_json::json!({
                "status": "success",
                "data": {
                    "_ref": "noetl://execution/1/result/search/9",
                    "_uri": "noetl://default/default/results/1/search/0/0/1"
                }
            }),
        );
        context.insert(
            "steps".to_string(),
            serde_json::json!({
                "search": {"context": {"result": {"reference": {
                    "ref": "noetl://execution/1/result/search/9"
                }}}}
            }),
        );
        let payload = "{{ search.data.offers | default({}) }}";
        let step = step_with_args(
            ToolKind::Http,
            "https://x/",
            serde_json::json!({"payload": payload, "s": "{{ search.status }}"}),
        );
        let command = CommandBuilder::with_atomic_item_context(true)
            .build_command(1, 2, 3, 4, &step, &context, None)
            .unwrap();
        let args = &command.tool.config.as_ref().unwrap()["args"];
        assert_eq!(args["payload"], serde_json::json!(payload));
        assert_eq!(args["s"], serde_json::json!("success"));
        let out = command.context.expect("context present");
        assert_eq!(out["steps"]["search"], context["steps"]["search"]);
    }

    /// `steps.<root>` is retained only when the root carries a locator AND the
    /// steps entry carries a reference the worker can fetch.
    #[test]
    fn atomic_item_context_skips_steps_without_reference() {
        let step = step_with_args(
            ToolKind::Http,
            "https://x/",
            serde_json::json!({"payload": "{{ search.status }}"}),
        );
        let builder = CommandBuilder::with_atomic_item_context(true);

        // Root without a locator: no `steps`.
        let mut plain = HashMap::new();
        plain.insert("search".to_string(), serde_json::json!({"status": "ok"}));
        plain.insert(
            "steps".to_string(),
            serde_json::json!({"search": {"context": {"result": {"reference": {"ref": "r"}}}}}),
        );
        let out = builder
            .build_command(1, 2, 3, 4, &step, &plain, None)
            .unwrap()
            .context
            .unwrap();
        assert!(out.contains_key("search"));
        assert!(
            !out.contains_key("steps"),
            "steps must not be added: {out:?}"
        );

        // Root with a `noetl://` locator but a steps entry with no reference:
        // no `steps`.
        let mut no_ref = HashMap::new();
        no_ref.insert(
            "search".to_string(),
            serde_json::json!({"status": "ok", "_ref": "noetl://execution/1/result/search/9"}),
        );
        no_ref.insert(
            "steps".to_string(),
            serde_json::json!({"search": {"context": {"result": {"status": "ok"}}}}),
        );
        let out = builder
            .build_command(1, 2, 3, 4, &step, &no_ref, None)
            .unwrap()
            .context
            .unwrap();
        assert!(
            !out.contains_key("steps"),
            "steps must not be added: {out:?}"
        );

        // Root with a non-`noetl://` `_ref` (an ordinary field, not a
        // locator), even next to a steps entry carrying a reference: no `steps`.
        let mut not_locator = HashMap::new();
        not_locator.insert(
            "search".to_string(),
            serde_json::json!({"status": "ok", "_ref": "just-a-field"}),
        );
        not_locator.insert(
            "steps".to_string(),
            serde_json::json!({"search": {"context": {"result": {"reference": {"ref": "r"}}}}}),
        );
        let out = builder
            .build_command(1, 2, 3, 4, &step, &not_locator, None)
            .unwrap()
            .context
            .unwrap();
        assert!(
            !out.contains_key("steps"),
            "steps must not be added: {out:?}"
        );
    }

    /// Atomic item context keeps `steps.<root>` for a locator two levels below
    /// the root, where the renderer defers a path under it.
    #[test]
    fn atomic_item_context_keeps_steps_for_deep_locator() {
        let mut context = HashMap::new();
        context.insert(
            "search".to_string(),
            serde_json::json!({
                "status": "success",
                "data": {"offers": {
                    "_ref": "noetl://execution/1/result/search/9",
                    "_uri": "noetl://default/default/results/1/search/0/0/1"
                }}
            }),
        );
        context.insert(
            "steps".to_string(),
            serde_json::json!({
                "search": {"context": {"result": {"reference": {
                    "ref": "noetl://execution/1/result/search/9"
                }}}},
                "other": {"context": {}}
            }),
        );
        let payload = "{{ search.data.offers.payload | default({}) }}";
        let step = step_with_args(
            ToolKind::Http,
            "https://x/",
            serde_json::json!({"payload": payload}),
        );
        let command = CommandBuilder::with_atomic_item_context(true)
            .build_command(1, 2, 3, 4, &step, &context, None)
            .unwrap();
        let args = &command.tool.config.as_ref().unwrap()["args"];
        assert_eq!(args["payload"], serde_json::json!(payload));
        let out = command.context.expect("context present");
        assert_eq!(out["steps"]["search"], context["steps"]["search"]);
        assert!(out["steps"].get("other").is_none());
    }

    /// A looped step whose WHOLE `args` is a string template renders it
    /// eagerly (keychain-only), as on main, so the iteration variables are
    /// still injected into the resulting object.
    #[test]
    fn iteration_command_string_args_stay_eager_and_get_iter_vars() {
        let iterator = || IteratorMetadata {
            parent_execution_id: 100,
            iterator_step: "loop_step".to_string(),
            index: 1,
            total: 3,
            item: serde_json::json!("it"),
            item_var: "item".to_string(),
        };
        for kind in [ToolKind::Python, ToolKind::Http] {
            for args in [DEFERRED_PAYLOAD, "{{ search }}"] {
                let step = step_with_args(kind.clone(), "https://x/", serde_json::json!(args));
                let command = CommandBuilder::new()
                    .build_iteration_command(
                        1,
                        2,
                        3,
                        4,
                        &step,
                        &reference_summary_context(),
                        iterator(),
                    )
                    .unwrap();
                let out = &command.tool.config.as_ref().unwrap()["args"];
                let obj = out.as_object().expect("args rendered to an object");
                assert_eq!(obj["item"], serde_json::json!("it"), "{kind} {args}");
                assert_eq!(obj["_index"], serde_json::json!(1));
                assert_eq!(obj["_total"], serde_json::json!(3));
            }
        }
    }

    /// The whole-string `args` eager rule is scoped to iteration commands: a
    /// plain step (no iteration variables to inject) defers it, in default
    /// and strict mode, also under atomic item context.
    #[test]
    fn plain_step_whole_string_args_defers() {
        let context = reference_summary_context();
        for args in [DEFERRED_PAYLOAD, "{{ search }}"] {
            let step = step_with_args(ToolKind::Python, "https://x/", serde_json::json!(args));
            for builder in [
                CommandBuilder::new(),
                CommandBuilder::with_atomic_item_context(true),
                CommandBuilder::with_options(
                    false,
                    TemplateOptions::default().with_strict_types(true),
                ),
            ] {
                let cfg = builder
                    .build_command(1, 2, 3, 4, &step, &context, None)
                    .unwrap()
                    .tool
                    .config
                    .unwrap();
                assert_eq!(cfg["args"], serde_json::json!(args), "{args}");
            }
        }
        // Without a hydratable `steps.search`, the plain step renders it
        // exactly like the keychain-only renderer (main): `{}`.
        let mut no_steps = context.clone();
        no_steps.remove("steps");
        let step = step_with_args(
            ToolKind::Python,
            "https://x/",
            serde_json::json!(DEFERRED_PAYLOAD),
        );
        let old = CommandBuilder::new()
            .renderer
            .render_value_deferring_keychain(&serde_json::json!(DEFERRED_PAYLOAD), &no_steps)
            .unwrap();
        assert_eq!(built_config(&step, &no_steps)["args"], old);
        assert_eq!(old, serde_json::json!({}));
    }

    /// A loop item that is a child-result reference has no `steps.item`, so
    /// the worker can never hydrate it: the iteration command renders exactly
    /// like `render_value_deferring_keychain` over the same render context
    /// (default and strict), e.g. `default('5')` stays the number 5.
    #[test]
    fn iteration_item_reference_without_steps_entry_renders_eagerly() {
        let item = serde_json::json!({
            "_ref": "noetl://execution/7/result/child/1",
            "_uri": "noetl://default/default/results/7/child/0/0/1",
            "data": {"rows": [{"id": 1}]}
        });
        let args = serde_json::json!({
            "n": "{{ item.n | default('5') }}",
            "whole": "{{ item }}",
            "rows": "{{ item.data.rows }}",
            "mixed": "{{ item.n | default('5') }}-{{ _index }}"
        });
        let step = step_with_args(ToolKind::Python, "https://x/", args.clone());
        // The steps map exists (with a hydratable `search`) but has no `item`.
        let context = reference_summary_context();
        for builder in [
            CommandBuilder::new(),
            CommandBuilder::with_options(false, TemplateOptions::default().with_strict_types(true)),
        ] {
            let command = builder
                .build_iteration_command(
                    1,
                    2,
                    3,
                    4,
                    &step,
                    &context,
                    IteratorMetadata {
                        parent_execution_id: 100,
                        iterator_step: "loop_step".to_string(),
                        index: 1,
                        total: 3,
                        item: item.clone(),
                        item_var: "item".to_string(),
                    },
                )
                .unwrap();
            let built = &command.tool.config.as_ref().unwrap()["args"];
            let mut render_ctx = command.context.clone().unwrap();
            let ctx_value = serde_json::to_value(&render_ctx).unwrap();
            render_ctx.insert("ctx".to_string(), ctx_value.clone());
            render_ctx.insert("workload".to_string(), ctx_value);
            let old = builder
                .renderer
                .render_value_deferring_keychain(&args, &render_ctx)
                .unwrap();
            for k in ["n", "whole", "rows", "mixed"] {
                assert_eq!(built[k], old[k], "{k}");
            }
            assert_eq!(built["n"], serde_json::json!(5));
            assert_eq!(built["mixed"], serde_json::json!("5-1"));
        }
    }

    /// noetl/server#595 P2-1: a child locator EMBEDDED in an inline, complete
    /// step result (`steps.fan` has no `reference` block; its only `_ref` is
    /// the child's) is not `fan`'s own result. Through the builder everything
    /// renders exactly like `render_value_deferring_keychain`, and atomic mode
    /// does not retain `steps.fan`.
    #[test]
    fn embedded_child_locator_renders_eagerly_through_builder() {
        let child = serde_json::json!({
            "_ref": "noetl://execution/7/result/child/1",
            "_uri": "noetl://default/default/results/7/child/0/0/1"
        });
        let mut context = HashMap::new();
        context.insert(
            "fan".to_string(),
            serde_json::json!({"data": {"count": 3, "report": child.clone()}}),
        );
        context.insert(
            "steps".to_string(),
            serde_json::json!({"fan": {"context": {"result": {"context": {"data": {
                "count": 3, "report": child
            }}}}}}),
        );
        let args = serde_json::json!({
            "b": "{{ fan.data }}",
            "m": "{{ fan.data.count }}/{{ fan.data.report.title | default('') }}"
        });
        let step = step_with_args(ToolKind::Http, "https://x/", args.clone());
        for builder in [
            CommandBuilder::with_atomic_item_context(true),
            CommandBuilder::with_options(true, TemplateOptions::default().with_strict_types(true)),
        ] {
            let command = builder
                .build_command(1, 2, 3, 4, &step, &context, None)
                .unwrap();
            let built = &command.tool.config.as_ref().unwrap()["args"];
            let old = builder
                .renderer
                .render_value_deferring_keychain(&args, &context)
                .unwrap();
            assert_eq!(built, &old);
            assert_eq!(built["m"], serde_json::json!("3/"));
            assert_eq!(built["b"]["count"], serde_json::json!(3));
            let out = command.context.expect("context present");
            assert!(out.contains_key("fan"));
            assert!(
                !out.contains_key("steps"),
                "steps.fan must not be retained: {out:?}"
            );
        }
    }

    /// A mismatched `steps.<root>` candidate: the payload renders eagerly and
    /// atomic mode does not retain the entry.
    #[test]
    fn mismatched_steps_candidate_renders_eagerly_through_builder() {
        let mut context = reference_summary_context();
        context.insert(
            "steps".to_string(),
            serde_json::json!({"search": {"context": {"result": {"reference": {
                "ref": "noetl://execution/1/result/other/8"
            }}}}}),
        );
        let step = step_with_args(
            ToolKind::Http,
            "https://x/",
            serde_json::json!({"payload": DEFERRED_PAYLOAD}),
        );
        let command = CommandBuilder::with_atomic_item_context(true)
            .build_command(1, 2, 3, 4, &step, &context, None)
            .unwrap();
        assert_eq!(
            command.tool.config.as_ref().unwrap()["args"]["payload"],
            serde_json::json!({})
        );
        assert!(!command.context.unwrap().contains_key("steps"));
    }

    /// The exact context the server builds for a kept reference: the event's
    /// `context.result.context.data` is `with_ref_accessors(extracted)`
    /// (events.rs), `extract_user_data` does not flatten it (`_ref` is a
    /// string), and `build_context` binds `search` as
    /// `{offers: <summary>, _ref, _store, _uri, data: <same object>}`. Here
    /// `search.offers` EXISTS (a summarised object holding `_len`), so the
    /// payload defers through `contains_summary_bulk`, not a missing segment.
    #[test]
    fn real_server_summary_shape_defers_through_summary_bulk() {
        let legacy = "noetl://execution/1/result/search/9";
        let canonical = "noetl://default/default/results/1/search/0/0/1";
        let extracted = serde_json::json!({"offers": {"content": {"_len": 300000}}});
        let mut data = extracted.clone();
        for (k, v) in [("_ref", legacy), ("_store", "db"), ("_uri", canonical)] {
            data[k] = serde_json::json!(v);
        }
        let mut state = crate::state::WorkflowState::new(1, 1);
        let mut info = crate::state::StepInfo::new("search");
        info.result = Some(serde_json::json!({
            "status": "COMPLETED",
            "context": {"result": {
                "status": "success",
                "reference": {"ref": legacy, "store": "db", "uri": canonical,
                    "extracted": extracted},
                "context": {"data": data}
            }}
        }));
        state.steps.insert("search".to_string(), info);
        let context: HashMap<String, serde_json::Value> = state
            .build_context()
            .as_object()
            .expect("context map")
            .clone()
            .into_iter()
            .collect();
        let mut expected = data.clone();
        expected["data"] = data.clone();
        assert_eq!(context["search"], expected, "the real flat binding");
        let step = step_with_args(
            ToolKind::Http,
            "https://x/",
            serde_json::json!({"payload": DEFERRED_PAYLOAD, "s": "{{ search._ref }}"}),
        );
        let cfg = built_config(&step, &context);
        assert_eq!(cfg["args"]["payload"], serde_json::json!(DEFERRED_PAYLOAD));
        assert_eq!(cfg["args"]["s"], serde_json::json!(legacy));
    }

    /// A CMS-style object with a non-`noetl://` `_ref` is not a reference
    /// container: the builder renders paths under it eagerly, as on main.
    #[test]
    fn single_tool_cms_reference_object_renders_eagerly() {
        let mut context = HashMap::new();
        context.insert(
            "doc".to_string(),
            serde_json::json!({"_type": "reference", "_ref": "abc"}),
        );
        let step = step_with_args(
            ToolKind::Http,
            "https://x/",
            serde_json::json!({"payload": "{{ doc.body | default({}) }}", "d": "{{ doc }}"}),
        );
        let cfg = built_config(&step, &context);
        assert_eq!(cfg["args"]["payload"], serde_json::json!({}));
        assert_eq!(
            cfg["args"]["d"],
            serde_json::json!({"_type": "reference", "_ref": "abc"})
        );
    }
}
