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
        // noetl/server#595: reference deferral only for a plain step without
        // atomic-item context (whose projected context could drop the
        // `steps.<root>` entry the worker hydrates through).
        let defer_references = !self.atomic_item_context;
        let tool_command =
            self.build_tool_from_definition(&step.tool, &render_ctx, defer_references)?;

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
        // Iterations never reference-defer (noetl/server#595): rendered as before.
        let mut tool_command = self.build_tool_from_definition(&step.tool, &render_ctx, false)?;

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
    /// `defer_references`: see [`Self::build_tool_command`].
    fn build_tool_from_definition(
        &self,
        tool: &ToolDefinition,
        context: &HashMap<String, serde_json::Value>,
        defer_references: bool,
    ) -> CoreResult<ToolCommand> {
        match tool {
            ToolDefinition::Single(spec) => {
                self.build_tool_command(spec, context, defer_references)
            }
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

    /// Build a tool command from a single tool spec. `defer_references`
    /// enables the noetl/server#595 reference deferral (plain, non-atomic,
    /// non-iteration commands only).
    fn build_tool_command(
        &self,
        tool: &ToolSpec,
        context: &HashMap<String, serde_json::Value>,
        defer_references: bool,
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
        // noetl/server#595: for the kinds in `kind_defers_reference_paths`,
        // a leaf that is exactly `{{ step.path }}` (optionally
        // `| default({})` / `| default([])`) reading a payload the server only
        // holds as a reference summary is deferred too
        // (`template::reference_deferrable`), so the worker hydrates the step
        // and renders the real value instead of `{}`. `ENVELOPE_KEYS` (read
        // before any tool render; `timeout` is typed), a templated top-level
        // key and every object key keep keychain-only rendering.
        //
        // Known limits (render as before): atomic-item-context and iteration
        // commands, other kinds (incl. `playbook`), `ctx.`/`workload.`/
        // `steps.` aliases, other filters, mixed strings, brackets, `{% %}`,
        // a bare root, and server-side `set:` / `when:` / loop `in:`. End to
        // end this needs the worker fixes (`path_satisfiable` using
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
            Some(serde_json::Value::Object(map))
                if defer_references && kind_defers_reference_paths(&tool.kind) =>
            {
                let mut out = serde_json::Map::new();
                for (k, v) in map {
                    let keychain_only = ENVELOPE_KEYS.contains(&k.as_str())
                        || crate::template::contains_template_syntax(&k);
                    // A one-key object, so the key is rendered exactly as before.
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
/// (noetl/server#595): their noetl-tools `execute` renders the whole
/// `config.config` (`parse_config` -> `render_value`) before reading any
/// field, and the worker reads nothing else from it first except the
/// `ENVELOPE_KEYS`. `playbook` is excluded: a deferred, hydrated payload would
/// flow into a child workload unverified. Every other kind renders as before.
fn kind_defers_reference_paths(kind: &crate::playbook::ToolKind) -> bool {
    use crate::playbook::ToolKind;
    matches!(
        kind,
        ToolKind::Http
            | ToolKind::Python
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

    /// noetl/server#595: reference-backed template deferral.
    mod reference_deferral {
        use super::*;
        use serde_json::{json, Value};

        const L: &str = "noetl://execution/1/result/search/9";
        const C: &str = "noetl://default/default/results/1/search/0/0/1";
        const PAYLOAD: &str = "{{ search.offers | default({}) }}";

        type Ctx = HashMap<String, Value>;

        /// `search` as the bounded reference summary the server holds for an
        /// externalised result: `offers` itself is not on the root.
        fn summary_ctx() -> Ctx {
            let mut c = Ctx::new();
            c.insert(
                "search".into(),
                json!({
                    "status": "success",
                    "data": {"offers": {"content": {"_len": 300000}}, "rows": [1, 2]},
                    "_ref": L, "_store": "db", "_uri": C
                }),
            );
            c.insert(
                "steps".into(),
                json!({"search": {"context": {"result": {"reference": {"ref": L, "uri": C}}}}}),
            );
            c
        }

        fn step(kind: ToolKind, args: Value) -> Step {
            let mut step = make_http_step_with_url("https://x/{{ search.status }}");
            if let ToolDefinition::Single(spec) = &mut step.tool {
                spec.kind = kind;
                spec.args = Some(args);
            }
            step
        }

        fn spec(step: &Step) -> &ToolSpec {
            match &step.tool {
                ToolDefinition::Single(spec) => spec,
                _ => unreachable!(),
            }
        }

        fn built_with(b: &CommandBuilder, step: &Step, c: &Ctx) -> String {
            let r = b.build_command(1, 2, 3, 4, step, c, None);
            format!("{:?}", r.map(|cmd| cmd.tool.config))
        }

        fn built(step: &Step, c: &Ctx) -> Value {
            CommandBuilder::new()
                .build_command(1, 2, 3, 4, step, c, None)
                .unwrap()
                .tool
                .config
                .unwrap()
        }

        /// The config exactly as origin/main renders it: keychain-only
        /// deferral over the shimmed render context.
        fn main_value(opts: TemplateOptions, step: &Step, c: &Ctx) -> CoreResult<Value> {
            let mut rc = c.clone();
            let shim = serde_json::to_value(c).unwrap();
            rc.entry("ctx".into()).or_insert_with(|| shim.clone());
            rc.entry("workload".into()).or_insert_with(|| shim);
            let cfg = serde_json::to_value(&ToolCall::from_spec(spec(step)).config).unwrap();
            TemplateRenderer::with_options(opts).render_value_deferring_keychain(&cfg, &rc)
        }

        fn main_config(opts: TemplateOptions, step: &Step, c: &Ctx) -> String {
            format!("{:?}", main_value(opts, step, c).map(Some))
        }

        /// `c` plus steps named `output` and `item` shaped like `search`.
        fn with_injected_names(c: Ctx) -> Ctx {
            with_search_copies(c, &["output", "item"])
        }

        /// `c` plus reference-backed steps `names` shaped like `search`.
        fn with_search_copies(mut c: Ctx, names: &[&str]) -> Ctx {
            let search = c["search"].clone();
            let entry = c["steps"]["search"].clone();
            for &name in names {
                c.insert(name.into(), search.clone());
                c.get_mut("steps").unwrap()[name] = entry.clone();
            }
            c
        }

        fn assert_parity(step: &Step, c: &Ctx) {
            for opts in [
                TemplateOptions::default(),
                TemplateOptions::default().with_strict_types(true),
            ] {
                let b = CommandBuilder::with_options(false, opts);
                assert_eq!(built_with(&b, step, c), main_config(opts, step, c));
            }
        }

        fn args_parity(c: &Ctx, templates: &[&str]) {
            for t in templates {
                assert_parity(&step(ToolKind::Http, json!({ "t": t })), c);
            }
        }

        /// The exact context `WorkflowState::build_context` builds for a kept
        /// reference: `search.offers` EXISTS as a summary holding `_len`.
        #[test]
        fn real_server_summary_shape_defers_through_summary_bulk() {
            let extracted = json!({"offers": {"content": {"_len": 300000}}});
            let mut data = extracted.clone();
            for (k, v) in [("_ref", L), ("_store", "db"), ("_uri", C)] {
                data[k] = json!(v);
            }
            let mut state = crate::state::WorkflowState::new(1, 1);
            let mut info = crate::state::StepInfo::new("search");
            info.result = Some(json!({
                "status": "COMPLETED",
                "context": {"result": {
                    "status": "success",
                    "reference": {"ref": L, "store": "db", "uri": C, "extracted": extracted},
                    "context": {"data": data}
                }}
            }));
            state.steps.insert("search".to_string(), info);
            let c: Ctx = state
                .build_context()
                .as_object()
                .expect("context map")
                .clone()
                .into_iter()
                .collect();
            let mut expected = data.clone();
            expected["data"] = data.clone();
            assert_eq!(c["search"], expected, "the real flat binding");
            let s = step(
                ToolKind::Http,
                json!({"p": PAYLOAD, "r": "{{ search._ref }}"}),
            );
            let cfg = built(&s, &c);
            assert_eq!(cfg["args"]["p"], json!(PAYLOAD));
            assert_eq!(cfg["args"]["r"], json!(L));
        }

        /// (a) Missing path, landed nested `_len`, walk into an array: deferred.
        ///
        /// The missing-path cases (`search.offers` is not on the summary) only
        /// take effect end to end once the worker's `path_satisfiable` uses
        /// `object_has_locator`; until then the worker may render them against
        /// the unhydrated summary.
        #[test]
        fn defers_missing_and_summarised_paths() {
            let deferred = [
                PAYLOAD,
                "{{ search.offers }}",
                "{{search.offers|default( [ ] )}}",
                "{{ search.data.offers | default({}) }}",
                "{{ search.data.offers.content }}",
                "{{ search.data.rows }}",
                "{{ search.data.rows.first }}",
            ];
            let args: serde_json::Map<String, Value> = deferred
                .iter()
                .enumerate()
                .map(|(i, t)| (i.to_string(), json!(t)))
                .collect();
            let cfg = built(&step(ToolKind::Http, Value::Object(args)), &summary_ctx());
            for (i, t) in deferred.iter().enumerate() {
                assert_eq!(cfg["args"][i.to_string()], json!(t), "{t}");
            }
            assert_eq!(cfg["url"], json!("https://x/success"));
        }

        /// Scalars on the summary and walks past a scalar render as on main.
        #[test]
        fn scalar_paths_stay_eager() {
            let cfg = built(
                &step(
                    ToolKind::Http,
                    json!({"r": "{{ search._ref }}", "s": "{{ search.status }}"}),
                ),
                &summary_ctx(),
            );
            assert_eq!(cfg["args"]["r"], json!(L));
            assert_eq!(cfg["args"]["s"], json!("success"));
            args_parity(
                &summary_ctx(),
                &[
                    "{{ search._uri }}",
                    "{{ search._store }}",
                    "{{ search.status.x | default({}) }}",
                    "{{ search._ref.x }}",
                ],
            );
        }

        /// No qualifying reference root: the whole config renders exactly as
        /// main, in default and strict mode.
        #[test]
        fn non_reference_contexts_match_main() {
            let mut c = Ctx::new();
            c.insert("plain".into(), json!({"a": 1, "rows": [1, 2], "n": null}));
            c.insert("stub".into(), json!({"x": {"_len": 3}}));
            c.insert(
                "steps".into(),
                json!({"plain": {"status": "ok"}, "stub": {}}),
            );
            args_parity(
                &c,
                &[
                    "{{ plain.missing | default({}) }}",
                    "{{ plain.rows }}",
                    "{{ plain.a }}",
                    "{{ plain.n.x }}",
                    "{{ nothere.x | default([]) }}",
                    "{{ stub.x }}",
                    "{{ stub.y | default({}) }}",
                    "02134",
                    "id-{{ plain.a }}",
                ],
            );
        }

        /// `keychain.*` stays deferred, also next to a reference path, and a
        /// keychain value in the render context never reaches the command.
        #[test]
        fn keychain_still_deferred_without_leak() {
            let mut c = summary_ctx();
            c.insert("keychain".into(), json!({"api": {"token": "s3cr3t"}}));
            let only = "Bearer {{ keychain.api.token }}";
            let mixed = "{{ keychain.api.token }}:{{ search.offers }}";
            let s = step(
                ToolKind::Http,
                json!({"a": only, "m": mixed, "k": "{{ keychain.api.token }}", "p": PAYLOAD}),
            );
            let cmd = CommandBuilder::new()
                .build_command(1, 2, 3, 4, &s, &c, None)
                .unwrap();
            let args = &cmd.tool.config.as_ref().unwrap()["args"];
            assert_eq!(args["a"], json!(only));
            assert_eq!(args["m"], json!(mixed));
            assert_eq!(args["k"], json!("{{ keychain.api.token }}"));
            assert_eq!(args["p"], json!(PAYLOAD));
            let text = serde_json::to_string(&cmd.tool).unwrap();
            assert!(!text.contains("s3cr3t"), "secret leaked: {text}");
        }

        /// Envelope fields, templated top-level keys and object keys keep
        /// keychain-only rendering; tool-specific values still defer.
        #[test]
        fn envelope_fields_and_keys_stay_eager() {
            let mut s = step(
                ToolKind::Http,
                json!({"p": PAYLOAD, "{{ search.status }}": PAYLOAD}),
            );
            if let ToolDefinition::Single(spec) = &mut s.tool {
                spec.auth = Some(json!({"token": "{{ search.offers }}"}));
                spec.extra.insert(
                    "timeout".into(),
                    json!("{{ search.missing | default(30) }}"),
                );
                for k in ["retry", "sink", "on_provider_error"] {
                    spec.extra.insert(k.into(), json!("{{ search.offers }}"));
                }
                spec.extra
                    .insert("{{ search.status }}".into(), json!(PAYLOAD));
            }
            let cfg = built(&s, &summary_ctx());
            let main = main_value(TemplateOptions::default(), &s, &summary_ctx()).unwrap();
            assert_eq!(cfg["timeout"], json!(30));
            for k in ["auth", "retry", "sink", "on_provider_error", "success"] {
                assert!(cfg.get(k).is_some(), "{k} present");
                assert_ne!(cfg[k], json!("{{ search.offers }}"), "{k} not deferred");
                assert_eq!(cfg[k], main[k], "{k} rendered as main");
            }
            assert_eq!(cfg["success"], json!({}), "templated top-level key");
            assert_eq!(
                cfg["args"]["success"],
                json!(PAYLOAD),
                "object key rendered"
            );
            assert_eq!(cfg["args"]["p"], json!(PAYLOAD));
        }

        fn with_search(search: Value, reference: Value) -> Ctx {
            let mut c = Ctx::new();
            c.insert("search".into(), search);
            c.insert(
                "steps".into(),
                json!({"search": {"context": {"result": {"reference": reference}}}}),
            );
            c
        }

        fn defers(c: &Ctx) -> bool {
            built(&step(ToolKind::Http, json!({"p": PAYLOAD})), c)["args"]["p"] == json!(PAYLOAD)
        }

        /// Explicit legacy `ref` and explicit canonical `uri` both qualify,
        /// on the root or on `root.data`; `/reference` mirrors the worker.
        #[test]
        fn explicit_ref_and_uri_matches_defer() {
            let x = json!({"_len": 1});
            assert!(defers(&with_search(
                json!({"_ref": L, "x": x}),
                json!({"ref": L})
            )));
            assert!(defers(&with_search(
                json!({"_ref": C, "_uri": C, "x": x}),
                json!({"ref": L, "uri": C})
            )));
            assert!(defers(&with_search(
                json!({"data": {"_ref": L, "_uri": C}, "status": "ok"}),
                json!({"ref": L, "uri": C})
            )));
            let mut c = with_search(json!({"_ref": L}), json!(null));
            c.insert("steps".into(), json!({"search": {"reference": {"ref": L}}}));
            assert!(defers(&c));
        }

        /// Every other locator shape renders exactly as main.
        #[test]
        fn unqualified_roots_match_main() {
            let ok = json!({"ref": L, "uri": C});
            let mut no_steps = summary_ctx();
            no_steps.remove("steps");
            let mut shape2 = summary_ctx();
            shape2.insert("steps".into(), json!({"search": {"_ref": L, "_uri": C}}));
            let mut no_ref = summary_ctx();
            no_ref.insert(
                "steps".into(),
                json!({"search": {"context": {"result": {"reference": {"uri": C}}},
                                  "reference": {"ref": L}}}),
            );
            let mut cms = Ctx::new();
            cms.insert(
                "search".into(),
                json!({"_type": "reference", "_ref": "abc"}),
            );
            cms.insert(
                "steps".into(),
                json!({"search": {"reference": {"ref": "abc", "uri": "abc"}}}),
            );
            for c in [
                no_steps,
                shape2,
                no_ref,
                cms,
                // Mismatched locator on the root.
                with_search(
                    json!({"_ref": "noetl://execution/1/result/other/1"}),
                    ok.clone(),
                ),
                // One of two locators unknown.
                with_search(json!({"_ref": L, "_uri": "noetl://x"}), json!({"ref": L})),
                // `ref` without `uri`, canonical-only root.
                with_search(json!({"_ref": C, "_uri": C}), json!({"ref": L})),
                // `ref` without `uri`, nested child `{_ref: C, _uri: C}`.
                with_search(
                    json!({"status": "ok", "data": {"report": {"_ref": C, "_uri": C}}}),
                    json!({"ref": L}),
                ),
                // Embedded child locator of an inline result.
                with_search(
                    json!({"status": "ok", "data": {"child": {"_ref": L, "_uri": C}}}),
                    ok.clone(),
                ),
                // Non-string `ref`.
                with_search(json!({"_ref": L}), json!({"ref": 1})),
            ] {
                assert!(!defers(&c), "{c:?}");
                args_parity(&c, &[PAYLOAD, "{{ search.data.report }}"]);
            }
        }

        /// Forms outside the supported subset render exactly as main.
        #[test]
        fn unsupported_forms_match_main() {
            args_parity(
                &summary_ctx(),
                &[
                    "{{ search.offers | tojson }}",
                    "{{ search.offers | default({}) | tojson }}",
                    "{{ search.offers | d({}) }}",
                    "{{ search.offers | default('123') }}",
                    "{{ search.offers | default('a|b') }}",
                    "{{ search.offers | default }}",
                    "echo '{{ search.offers }}' | jq .",
                    "prefix {{ search.offers }}",
                    "{{ search.offers }}{{ search.offers }}",
                    " {{ search.offers }}",
                    "{{ search.offers }}{# note #}",
                    "{{ search['offers'] }}",
                    "{{ search.data.rows[0] }}",
                    "{{ search }}",
                    "{{ search | default({}) }}",
                    "{{ ctx.search.offers | default({}) }}",
                    "{{ workload.search.offers }}",
                    "{{ steps.search.offers }}",
                    "{% if true %}{{ search.offers }}{% endif %}",
                    "{{ search.offers or {} }}",
                    "{{- search.offers -}}",
                    "{{ search.offers -}}",
                    "{{- search.offers }}",
                    "{{+ search.offers +}}",
                    "{{ search.offers +}}",
                ],
            );
        }

        /// Steps named like minijinja literals/keywords (`true`, `none`, `if`)
        /// never defer, even when reference-backed: render exactly as main.
        #[test]
        fn literal_and_keyword_roots_match_main() {
            let mut c = summary_ctx();
            let search = c["search"].clone();
            let entry = c["steps"]["search"].clone();
            for name in ["true", "none", "if"] {
                c.insert(name.into(), search.clone());
                c.get_mut("steps").unwrap()[name] = entry.clone();
            }
            args_parity(
                &c,
                &[
                    "{{ true.offers | default({}) }}",
                    "{{ true.offers }}",
                    "{{ none.offers | default({}) }}",
                    "{{ none.data.offers }}",
                    "{{ if.offers }}",
                ],
            );
        }

        /// Injected roots never defer, even when a step has that name.
        #[test]
        fn injected_root_names_stay_eager() {
            let c = with_injected_names(summary_ctx());
            args_parity(
                &c,
                &["{{ output.offers | default({}) }}", "{{ item.offers }}"],
            );
        }

        /// Names the worker's `to_template_context` overlays with execution
        /// metadata never defer, even for a reference-backed step of that
        /// name: render exactly as main, while `search` still defers.
        #[test]
        fn worker_overlay_root_names_match_main() {
            let names = [
                "step",
                "execution_id",
                "server_url",
                "worker_id",
                "command_id",
            ];
            let c = with_search_copies(summary_ctx(), &names);
            assert!(defers(&c));
            let templates: Vec<String> = names
                .iter()
                .flat_map(|n| {
                    [
                        format!("{{{{ {n}.offers | default({{}}) }}}}"),
                        format!("{{{{ {n}.data.rows }}}}"),
                    ]
                })
                .collect();
            let templates: Vec<&str> = templates.iter().map(String::as_str).collect();
            assert!(templates.contains(&"{{ step.offers | default({}) }}"));
            args_parity(&c, &templates);
        }

        /// A leaf inside an args array (also nested in an object) and a
        /// non-envelope top-level key (`query`) holding exactly an array path
        /// defer, in default and strict mode; the envelope still renders.
        #[test]
        fn nested_array_leaf_and_top_level_key_defer() {
            let rows = "{{ search.data.rows }}";
            let xs = json!([PAYLOAD, {"y": [PAYLOAD]}]);
            let mut s = step(ToolKind::Postgres, json!({ "xs": xs }));
            if let ToolDefinition::Single(spec) = &mut s.tool {
                spec.extra.insert("query".into(), json!(rows));
            }
            for opts in [
                TemplateOptions::default(),
                TemplateOptions::default().with_strict_types(true),
            ] {
                let cfg = CommandBuilder::with_options(false, opts)
                    .build_command(1, 2, 3, 4, &s, &summary_ctx(), None)
                    .unwrap()
                    .tool
                    .config
                    .unwrap();
                assert_eq!(cfg["args"]["xs"], xs, "{opts:?}");
                assert_eq!(cfg["query"], json!(rows), "{opts:?}");
                assert_eq!(cfg["url"], json!("https://x/success"), "{opts:?}");
            }
        }

        /// Atomic-item-context commands render exactly as main.
        #[test]
        fn atomic_item_context_matches_main() {
            let c = with_injected_names(summary_ctx());
            let s = step(
                ToolKind::Http,
                json!({"p": PAYLOAD, "o": "{{ output.offers | default({}) }}",
                       "i": "{{ item.offers }}"}),
            );
            let b = CommandBuilder::with_atomic_item_context(true);
            assert_eq!(
                built_with(&b, &s, &c),
                main_config(TemplateOptions::default(), &s, &c)
            );
        }

        /// Iteration commands render exactly as main (then get loop vars).
        #[test]
        fn iteration_commands_match_main() {
            let s = step(
                ToolKind::Python,
                json!({"p": PAYLOAD, "q": "{{ search.offers }}"}),
            );
            let iterator = IteratorMetadata {
                parent_execution_id: 100,
                iterator_step: "loop_step".into(),
                index: 0,
                total: 1,
                item: json!("v"),
                item_var: "item".into(),
            };
            let cmd = CommandBuilder::new()
                .build_iteration_command(1, 2, 3, 4, &s, &summary_ctx(), iterator)
                .unwrap();
            let mut args = cmd.tool.config.as_ref().unwrap()["args"].clone();
            assert_eq!(args["p"], json!({}));
            assert_eq!(args["item"], json!("v"));
            assert_eq!(args["_index"], json!(0));
            assert_eq!(args["_total"], json!(1));
            let injected = args.as_object_mut().unwrap();
            for k in ["item", "_index", "_total"] {
                injected.remove(k);
            }
            // Main over the same iteration context build_iteration_command uses.
            let mut ic = summary_ctx();
            ic.insert("item".into(), json!("v"));
            ic.insert("_index".into(), json!(0));
            ic.insert("_total".into(), json!(1));
            ic.insert(
                "iter".into(),
                json!({"item": "v", "_index": 0, "_total": 1}),
            );
            let main = main_value(TemplateOptions::default(), &s, &ic).unwrap();
            assert_eq!(args, main["args"]);
        }

        /// Only the verified kinds defer; `playbook` and the rest match main.
        #[test]
        fn non_allowlisted_kinds_match_main() {
            for kind in [
                ToolKind::Playbook,
                ToolKind::Rhai,
                ToolKind::Wasm,
                ToolKind::Container,
                ToolKind::Transfer,
                ToolKind::Nats,
            ] {
                assert_parity(&step(kind, json!({"p": PAYLOAD})), &summary_ctx());
            }
            for kind in [
                ToolKind::Http,
                ToolKind::Python,
                ToolKind::Postgres,
                ToolKind::Duckdb,
                ToolKind::Ducklake,
                ToolKind::Shell,
                ToolKind::Script,
                ToolKind::Snowflake,
            ] {
                let cfg = built(&step(kind, json!({"p": PAYLOAD})), &summary_ctx());
                assert_eq!(cfg["args"]["p"], json!(PAYLOAD));
            }
        }
    }
}
