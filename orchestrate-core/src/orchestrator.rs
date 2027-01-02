//! Workflow orchestration engine.
//!
//! Coordinates workflow execution by:
//! - Analyzing events to determine current state
//! - Evaluating transitions to determine next steps
//! - Publishing commands for workers

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::{debug, info, warn};

use crate::error::{CoreError, CoreResult};
use crate::event::Event;
use crate::flow::{EngineMeta, Flow, Graph, Land, Op, Pick, Plan, Routed, Vid, Walk};
use crate::playbook::{LoopMode, Playbook, Step};

use crate::commands::{Command, CommandBuilder, IteratorMetadata};
use crate::evaluator::{ConditionEvaluator, EvaluationResult};
use crate::state::{
    apply_set_mutations, extract_user_data, ExecutionState, Progress, StepInfo, StepState,
    WorkflowState, CURSOR_FRAME_LIMITS_KEY, UNREAD_ROWS,
};
use crate::template::{TemplateOptions, TemplateRenderer};

/// Merge iterator metadata into the step-enter context so
/// `state.apply_event` can stamp `iterations_expected` (and a
/// readable iterator name) onto the resulting `StepInfo` during
/// state reconstruction.  `with_params` is the existing transition
/// context (if any); the helper returns a new JSON object that
/// includes both that AND the iteration keys.
fn merge_iteration_context(
    with_params: Option<serde_json::Value>,
    iterations_expected: i32,
    iterator_var: &str,
) -> serde_json::Value {
    let mut obj = match with_params {
        Some(serde_json::Value::Object(m)) => m,
        _ => serde_json::Map::new(),
    };
    obj.insert(
        "iterations_expected".to_string(),
        serde_json::json!(iterations_expected),
    );
    obj.insert(
        "iterator_var".to_string(),
        serde_json::Value::String(iterator_var.to_string()),
    );
    serde_json::Value::Object(obj)
}

/// Build the `output` namespace for a completed step's `when:` / `set:`
/// rendering (noetl/ai-meta#100 PFT parity).  Exposes the step's unwrapped
/// tool data both as `output.X` and `output.data.X` (mirrors `build_context`'s
/// per-step `with_data` shape).  Returns `None` when the step has no result.
fn output_namespace(state: &WorkflowState, step_name: &str) -> Option<serde_json::Value> {
    let result = state.steps.get(step_name)?.result.as_ref()?;
    let data = extract_user_data(result).unwrap_or_else(|| result.clone());
    let out = match &data {
        serde_json::Value::Object(m) if !m.contains_key("data") => {
            let mut o = m.clone();
            o.insert("data".to_string(), data.clone());
            serde_json::Value::Object(o)
        }
        _ => data,
    };
    Some(out)
}

/// noetl/ai-meta#123: prepend the offending loop step name to an
/// `evaluate_loop` error so the surfaced `playbook.failed` names *which*
/// step's `in:` failed — without nesting a second `Validation error:`
/// prefix (which `CoreError`'s `Display` would add if the whole error were
/// re-wrapped).  The inner message (e.g. `Loop expression '…' did not
/// evaluate to an iterable (got null)`) is preserved verbatim.
fn prefix_loop_step_error(step_name: &str, e: CoreError) -> CoreError {
    match e {
        CoreError::Validation(msg) => {
            CoreError::Validation(format!("loop step '{step_name}': {msg}"))
        }
        CoreError::Template(msg) => CoreError::Template(format!("loop step '{step_name}': {msg}")),
    }
}

/// The frame limits a `mode: cursor` loop reads: `(max_rows,
/// row_concurrency)`, each defaulting to 1 and floored at 1. Either may be a
/// template (noetl/server#617), rendered against `context` with the
/// `ctx`/`workload` shims; a rendered value that is not a valid number fails
/// with an error naming the step and field.
fn cursor_frame_limits(
    renderer: &TemplateRenderer,
    step_name: &str,
    loop_cfg: &crate::playbook::Loop,
    context: &HashMap<String, serde_json::Value>,
) -> CoreResult<(i64, usize)> {
    let Some(frame) = loop_cfg.spec.as_ref().and_then(|s| s.frame.as_ref()) else {
        return Ok((1, 1));
    };
    let mut shimmed = None;
    let mut render = |t: &str| {
        let ctx = shimmed.get_or_insert_with(|| with_ctx_shims(context));
        renderer.render(t, ctx)
    };
    let resolve_err = |e| prefix_loop_step_error(step_name, e);
    let max_rows = match &frame.max_rows {
        Some(v) => v
            .resolve("loop.spec.frame.max_rows", &mut render)
            .map_err(resolve_err)?,
        None => 1,
    };
    let row_concurrency = match &frame.row_concurrency {
        Some(v) => v
            .resolve("loop.spec.frame.row_concurrency", &mut render)
            .map_err(resolve_err)?,
        None => 1,
    };
    Ok((max_rows.max(1), row_concurrency.max(1) as usize))
}

/// True if either frame limit [`cursor_frame_limits`] reads is a template.
fn cursor_frame_limits_templated(loop_cfg: &crate::playbook::Loop) -> bool {
    loop_cfg
        .spec
        .as_ref()
        .and_then(|s| s.frame.as_ref())
        .is_some_and(|f| {
            f.max_rows.as_ref().is_some_and(|v| v.literal().is_none())
                || f.row_concurrency
                    .as_ref()
                    .is_some_and(|v| v.literal().is_none())
        })
}

/// Add `ctx` and `workload` namespace shims to a flat variable
/// context.  Mirrors the same pattern in `CommandBuilder::build_command`
/// (commands.rs:108-115) so that `{{ ctx.foo }}` and `{{ workload.foo }}`
/// resolve in orchestrator-level evaluation (loop expressions, step.when
/// guards, transition conditions), not just in tool command rendering.
///
/// Uses `entry().or_insert_with()` to avoid clobbering existing bindings
/// — if the context already carries a `ctx` or `workload` key (e.g. from
/// a prior shim call or from the workload block), the existing value wins.
fn with_ctx_shims(
    context: &HashMap<String, serde_json::Value>,
) -> HashMap<String, serde_json::Value> {
    let mut render_ctx = context.clone();
    let ctx_value = serde_json::to_value(context).unwrap_or(serde_json::Value::Null);
    render_ctx
        .entry("ctx".to_string())
        .or_insert_with(|| ctx_value.clone());
    render_ctx
        .entry("workload".to_string())
        .or_insert_with(|| ctx_value);
    render_ctx
}

/// Strip `set:` scope prefixes (`ctx.` / `iter.` / `step.`) from
/// rendered mutation keys, mirroring [`apply_set_mutations`]'s write
/// rule, and return the bare-key → value map.
///
/// noetl/ai-meta#85: used to build the `ctx.updated` event payload so
/// the durable-context fold keys match the in-context (post
/// scope-strip) shape — `ctx.offset` persists as `offset`, exactly the
/// key `build_context`'s overlay re-inserts.
fn strip_set_scopes(
    rendered: &HashMap<String, serde_json::Value>,
) -> serde_json::Map<String, serde_json::Value> {
    let mut out = serde_json::Map::with_capacity(rendered.len());
    for (key, value) in rendered {
        let bare = match key.split_once('.') {
            Some(("ctx" | "iter" | "step", bare)) => bare.to_string(),
            _ => key.clone(),
        };
        out.insert(bare, value.clone());
    }
    out
}

/// The context along a path of skipped steps.
struct Trail {
    context: HashMap<String, serde_json::Value>,
    /// The last arc's `args`.
    with_params: Option<serde_json::Value>,
    /// Arcs followed so far.
    hops: usize,
    /// Each step in a loop that was skipped: how many hops led there, and a
    /// digest of the step and everything it can see.
    landings: Vec<(usize, String)>,
}

impl Trail {
    fn new(context: &HashMap<String, serde_json::Value>) -> Self {
        Self {
            context: context.clone(),
            with_params: None,
            hops: 0,
            landings: Vec::new(),
        }
    }

    /// `step`, where the trail ends, is skipped.
    fn skip(&mut self, step: &str, graph: &Graph) {
        if !graph.node(step).is_some_and(|node| graph.in_loop(node)) {
            // No way back to anything before it.
            self.landings.clear();
            return;
        }
        // As JSON values the maps are sorted, so equal contexts are equal text.
        let seen = serde_json::json!([step, &self.context, &self.with_params]);
        let digest = hex::encode(Sha256::digest(seen.to_string()));
        self.landings.push((self.hops, digest));
    }
}

fn invalid_flow(reason: String) -> CoreError {
    CoreError::Validation(format!("control flow: {reason}"))
}

/// Record on `command` which visit issued it. `start`'s first visit is implied.
fn tag_visit(command: &mut Command, visit: Option<Vid>) {
    let Some(visit) = visit.filter(|v| *v != 0) else {
        return;
    };
    let metadata = command
        .metadata
        .get_or_insert_with(|| serde_json::json!({}));
    if let Some(metadata) = metadata.as_object_mut() {
        metadata.insert("flow_visit".to_string(), visit.into());
    }
}

/// Commit what a finished visit chose.
fn route(
    plan: &mut Plan,
    step: &Step,
    visit: Vid,
    gen: i64,
    arcs: Vec<Pick>,
) -> CoreResult<EventToEmit> {
    let routed = Routed {
        step: step.step.clone(),
        visit,
        gen,
        arcs,
    };
    let context = serde_json::json!({ "step": routed.step, "gen": gen, "routed": routed });
    let (_, meta) = plan.commit(Op::Route, Some(routed)).map_err(invalid_flow)?;
    Ok(EventToEmit {
        context: Some(context),
        meta: Some(meta),
        ..EventToEmit::new("ctx.updated", None, "CONTEXT")
    })
}

/// Commit the exit of a loop over an empty collection.
fn exit_empty_loop(plan: &mut Plan, name: &str, visit: Vid) -> CoreResult<EventToEmit> {
    let (_, meta) = plan.commit(Op::Exit(visit), None).map_err(invalid_flow)?;
    Ok(EventToEmit {
        result: Some(serde_json::json!([])),
        meta: Some(meta),
        ..EventToEmit::new("step.exit", Some(name), "COMPLETED")
    })
}

/// Result of orchestration evaluation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrchestrationResult {
    /// Current execution state.
    pub state: ExecutionState,
    /// Commands to issue.
    pub commands: Vec<Command>,
    /// Whether the execution should complete.
    pub should_complete: bool,
    /// Completion status if should_complete is true.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completion_status: Option<CompletionStatus>,
    /// Events to emit.
    pub events_to_emit: Vec<EventToEmit>,
    /// What the state this was decided from had folded. The server compares it
    /// with what has been written since: a result with only commands carries
    /// nothing else that could show that it is outdated. `None` from a plug-in
    /// built before this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Progress>,
    /// What this drive found missing that should still arrive by itself. The
    /// rest of the playbook goes on; the server drives again, and gives up when
    /// it does not come.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waits_for: Option<String>,
}

/// Completion status for a workflow.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompletionStatus {
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_steps: Option<Vec<String>>,
}

/// Event to emit during orchestration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventToEmit {
    pub event_type: String,
    pub node_name: Option<String>,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// To be stored as the event's `meta`, see [`EngineMeta::stored`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<EngineMeta>,
}

impl EventToEmit {
    fn new(event_type: &str, node_name: Option<&str>, status: &str) -> Self {
        Self {
            event_type: event_type.to_string(),
            node_name: node_name.map(str::to_string),
            status: status.to_string(),
            context: None,
            result: None,
            error: None,
            meta: None,
        }
    }
}

/// Workflow orchestrator.
pub struct WorkflowOrchestrator {
    evaluator: ConditionEvaluator,
    command_builder: CommandBuilder,
    renderer: TemplateRenderer,
}

impl Default for WorkflowOrchestrator {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkflowOrchestrator {
    /// Create a new workflow orchestrator (full-context dispatch; default).
    pub fn new() -> Self {
        Self::with_atomic_item_context(false)
    }

    /// Create an orchestrator whose command builder narrows each worker-bound
    /// command context to the minimal working-item slice (RFC noetl/ai-meta#115
    /// Phase 5 / tenet 6).  `enabled = false` is identical to [`Self::new`].
    pub fn with_atomic_item_context(enabled: bool) -> Self {
        Self::with_options(enabled, TemplateOptions::default())
    }

    /// Like [`Self::with_atomic_item_context`], with explicit template options
    /// (noetl/server#623). They reach the two places that render
    /// `render_value` leaves: the command builder (tool configs) and step/arc
    /// `set:`. The condition evaluator is deliberately left on default options:
    /// it renders only `when:` guards (unchanged by the options) and loop
    /// `in:` (`render_to_value`, always typed).
    pub fn with_options(atomic_item_context: bool, template: TemplateOptions) -> Self {
        Self {
            evaluator: ConditionEvaluator::new(),
            command_builder: CommandBuilder::with_options(atomic_item_context, template),
            renderer: TemplateRenderer::with_options(template),
        }
    }

    /// Evaluate an execution and determine next actions.
    ///
    /// This is the main orchestration entry point, called when:
    /// - A new execution starts
    /// - A worker reports a result (via event)
    pub fn evaluate(
        &self,
        events: &[Event],
        playbook: &Playbook,
        trigger_event_type: Option<&str>,
    ) -> CoreResult<OrchestrationResult> {
        // Reconstruct workflow state from events (full path — used by tests and
        // by trigger_orchestrator on a cold cache).  `state` lives in
        // noetl-orchestrate-core on the pure `core::event::Event`; convert the
        // server's `db::Event` slice at this boundary (noetl/ai-meta#109).
        let mut state = WorkflowState::from_events(events)
            .ok_or_else(|| CoreError::Validation("No events found for execution".to_string()))?;
        let latest_ts = events.last().map(|e| e.timestamp);
        self.evaluate_state(&mut state, latest_ts, playbook, trigger_event_type)
    }

    /// Orchestrate against an already-built `WorkflowState` (noetl/ai-meta#100
    /// perf).  `trigger_orchestrator` caches the state per execution and
    /// advances it by applying only NEW events, then calls this — avoiding the
    /// O(n) `from_events` rebuild on every trigger.  `latest_ts` is the most
    /// recent event's timestamp; nothing reads it any more, since a drained
    /// cursor loop completes when its `step.exit` is folded.
    pub fn evaluate_state(
        &self,
        state: &mut WorkflowState,
        _latest_ts: Option<chrono::DateTime<chrono::Utc>>,
        playbook: &Playbook,
        trigger_event_type: Option<&str>,
    ) -> CoreResult<OrchestrationResult> {
        let result = self.decide(state, playbook, trigger_event_type)?;
        Ok(OrchestrationResult {
            input: Some(state.progress()),
            ..result
        })
    }

    fn decide(
        &self,
        state: &WorkflowState,
        playbook: &Playbook,
        trigger_event_type: Option<&str>,
    ) -> CoreResult<OrchestrationResult> {
        debug!(
            "Evaluating execution {}, state: {}, trigger: {:?}",
            state.execution_id, state.state, trigger_event_type
        );

        // Check for terminal states
        if matches!(
            state.state,
            ExecutionState::Completed | ExecutionState::Failed | ExecutionState::Cancelled
        ) {
            return Ok(OrchestrationResult {
                state: state.state,
                commands: vec![],
                should_complete: false,
                completion_status: None,
                events_to_emit: vec![],
                input: None,
                waits_for: None,
            });
        }

        if let Some(fault) = state.flow_fault() {
            return Err(CoreError::Validation(format!(
                "recorded control flow cannot be continued: {fault}"
            )));
        }

        // Skip evaluation for progress marker events
        if let Some(event_type) = trigger_event_type {
            if matches!(event_type, "step_started" | "step_running") {
                debug!("Skipping orchestration for progress marker event");
                return Ok(OrchestrationResult {
                    state: state.state,
                    commands: vec![],
                    should_complete: false,
                    completion_status: None,
                    events_to_emit: vec![],
                    input: None,
                    waits_for: None,
                });
            }
        }

        // Build context for evaluation (convert Value to HashMap)
        let mut context = value_to_hashmap(&state.build_context());

        // Build step lookup
        let steps: HashMap<&str, &Step> = playbook
            .workflow
            .iter()
            .map(|s| (s.step.as_str(), s))
            .collect();

        // Apply step-level `set:` mutations.  Mirrors Python's
        // step-level `set:` in transitions.py — template expressions
        // rendered against the completion context, applied via
        // scope-prefix stripping (ctx.x → x).  Must run before any
        // evaluate_next / evaluate_loop so the downstream context
        // includes the mutations.
        //
        // noetl/ai-meta#85: a step's `set:` fires **once per
        // completion**, and the rendered values are persisted to the
        // event log as a `ctx.updated` event (durable loop-variable
        // propagation).  `build_context` already overlaid the durable
        // fold of all prior `ctx.updated` events, so previously-applied
        // sets are present without re-rendering.  We only render +
        // apply a step's set here when it has NOT yet been persisted for
        // the step's current `completed_at` — i.e. the step just
        // completed (or completed a fresh loop iteration).
        //
        // This replaces the old "apply every completed step's set on
        // every pass" loop, which was the thrash source: `start`'s
        // `set: ctx.offset: {{ workload.offset }}` (= 0) re-fired each
        // pass and competed with `check_pagination`'s advancing
        // `set: ctx.offset` in random HashMap order, reverting the loop
        // variable to its workload default non-deterministically.
        //
        // Newly-completed steps are applied in completion-`event_id`
        // order so that when several complete in the same pass the
        // most-recent one wins the ephemeral context (matches the
        // latest-wins fold the durable persistence does across passes).
        // `event_id` is the stable completion key — `completed_at` can't
        // be used because the event loader fills it with `DateTime::from_timestamp(0, 0).unwrap()`
        // when the row's created_at is unreadable, so it varies across
        // reconstructions and would defeat the once-per-completion guard.
        let mut ctx_update_events: Vec<EventToEmit> = Vec::new();
        let mut newly_completed: Vec<(&str, i64)> = state
            .steps
            .iter()
            .filter(|(name, info)| {
                info.state == StepState::Completed
                    && info.completed_event_id.is_some()
                    && steps
                        .get(name.as_str())
                        .map(|s| s.set_vars.is_some())
                        .unwrap_or(false)
                    // Not yet persisted for this completion.
                    && state.ctx_set_marks.get(name.as_str())
                        != info.completed_event_id.as_ref()
            })
            .map(|(name, info)| (name.as_str(), info.completed_event_id.unwrap()))
            .collect();
        newly_completed.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(b.0)));
        for (step_name, completion_gen) in newly_completed {
            let step_def = match steps.get(step_name) {
                Some(s) => *s,
                None => continue,
            };
            let Some(set_vars) = &step_def.set_vars else {
                continue;
            };
            // ⚠ noetl/server#595 (follow-up): step-level `set:` is rendered
            // here only, so it sees just the reference summary of an
            // externalised result, not its payload.
            let mut shimmed = with_ctx_shims(&context);
            // noetl/ai-meta#100 (PFT parity): expose the completing step's
            // result as `output` so step-level `set:` expressions like
            // `ctx.facility_mapping_id: {{ output.data.rows[0].facility_mapping_id }}`
            // resolve to the real value instead of the `else` default.
            if let Some(out) = output_namespace(state, step_name) {
                shimmed.insert("output".to_string(), out);
            }
            let mut rendered: HashMap<String, serde_json::Value> =
                HashMap::with_capacity(set_vars.len());
            for (key, val) in set_vars {
                let rendered_val = match self.renderer.render_value(val, &shimmed) {
                    Ok(v) => v,
                    Err(e) => {
                        warn!(
                            "step-level set: template render error for key '{}': {}",
                            key, e
                        );
                        val.clone()
                    }
                };
                rendered.insert(key.clone(), rendered_val);
            }
            apply_set_mutations(&mut context, &rendered);
            // Persist this completion's set so it survives the
            // re-dispatch that workflow-arc loops require.
            let values = strip_set_scopes(&rendered);
            if !values.is_empty() {
                ctx_update_events.push(EventToEmit {
                    context: Some(serde_json::json!({
                        "step": step_name,
                        "gen": completion_gen,
                        "values": serde_json::Value::Object(values),
                    })),
                    ..EventToEmit::new("ctx.updated", None, "CONTEXT")
                });
            }
        }

        // Apply worker-side `_context_updates` from policy-rule `set:`
        // evaluation.  The task_sequence tool embeds a `_context_updates`
        // map in its result data when `spec.policy.rules[].then.set`
        // mutations fired — these need to propagate to subsequent steps
        // because the worker only sees one step's pipeline at a time.
        // Playbook order, so that two steps setting one name have a winner.
        for step in &playbook.workflow {
            let Some(info) = state.steps.get(&step.step) else {
                continue;
            };
            if info.state != StepState::Completed {
                continue;
            }
            if let Some(result) = &info.result {
                if let Some(user_data) = extract_user_data(result) {
                    if let Some(updates) = user_data
                        .as_object()
                        .and_then(|m| m.get("_context_updates"))
                        .and_then(|v| v.as_object())
                    {
                        let mutations: HashMap<String, serde_json::Value> = updates
                            .iter()
                            .map(|(k, v)| (k.clone(), v.clone()))
                            .collect();
                        apply_set_mutations(&mut context, &mutations);
                    }
                }
            }
        }

        // Determine what to do based on state
        let mut result = match state.state {
            ExecutionState::Initial => {
                // Start first step(s) - always start with "start" step
                self.dispatch_initial_steps(state, playbook, &context)?
            }
            ExecutionState::InProgress => {
                // Check if we need to dispatch the initial step
                // (playbook_started but no steps entered yet)
                if state.steps.is_empty() {
                    self.dispatch_initial_steps(state, playbook, &context)?
                } else {
                    // Process completed steps and determine next steps
                    self.process_in_progress(
                        state,
                        &playbook.workflow,
                        &steps,
                        &context,
                        trigger_event_type,
                    )?
                }
            }
            _ => OrchestrationResult {
                state: state.state,
                commands: vec![],
                should_complete: false,
                completion_status: None,
                events_to_emit: vec![],
                input: None,
                waits_for: None,
            },
        };

        // noetl/ai-meta#85: persist this pass's freshly-applied
        // step-level `set:` mutations as `ctx.updated` events, ahead of
        // the dispatch (`step.enter` / `command.issued`) events so the
        // causal order in the log is "context updated, then next step
        // dispatched".  Each carries the producing step + its
        // `completed_at` so reconstruction folds it latest-wins and the
        // orchestrator never re-emits the same completion's set.
        if !ctx_update_events.is_empty() {
            ctx_update_events.append(&mut result.events_to_emit);
            result.events_to_emit = ctx_update_events;
        }

        Ok(result)
    }

    /// Dispatch initial workflow steps.
    fn dispatch_initial_steps(
        &self,
        state: &WorkflowState,
        playbook: &Playbook,
        context: &HashMap<String, serde_json::Value>,
    ) -> CoreResult<OrchestrationResult> {
        let mut commands = Vec::new();
        let mut events_to_emit = Vec::new();

        // Find start step (always named "start")
        let start_step = playbook
            .get_step("start")
            .ok_or_else(|| CoreError::Validation("Start step 'start' not found".to_string()))?;

        info!("Dispatching initial step: {}", start_step.step);

        // Create step.enter event
        events_to_emit.push(EventToEmit::new(
            "step.enter",
            Some(&start_step.step),
            "ENTERED",
        ));

        // Build command for the step
        // Note: In a real implementation, command_id would come from get_snowflake_id()
        let command = self.command_builder.build_command(
            0, // Placeholder - real implementation would use snowflake ID
            state.execution_id,
            state.catalog_id,
            0, // Placeholder - would be parent event ID
            start_step,
            context,
            None,
        )?;

        commands.push(command);

        Ok(OrchestrationResult {
            state: ExecutionState::InProgress,
            commands,
            should_complete: false,
            completion_status: None,
            events_to_emit,
            input: None,
            waits_for: None,
        })
    }

    /// Process an in-progress execution.
    fn process_in_progress(
        &self,
        state: &WorkflowState,
        workflow: &[Step],
        steps: &HashMap<&str, &Step>,
        context: &HashMap<String, serde_json::Value>,
        trigger_event_type: Option<&str>,
    ) -> CoreResult<OrchestrationResult> {
        let mut commands = Vec::new();
        let mut events_to_emit = Vec::new();
        let mut waits_for = None;
        // Failure gate (noetl/ai-meta#58, noetl/server#669), before anything
        // that can dispatch: next sequential iteration, cursor claim/body,
        // arcs and fan-in. Policy: once any step has failed, issue nothing
        // new, let what is already issued drain, then emit ONE
        // `playbook.failed`.
        //
        // Decided from state, not from the trigger. The pass that sees the
        // last sibling finish is usually triggered by a `command.completed`,
        // and a rebuilt state reports that type for any trigger; keyed on
        // `command.failed`, those passes dispatched past the failure or
        // stalled. `step.state` / the failed-iteration set are the signal, not
        // `step.error`, which stays None when a tool reports no error string.
        let mut failed_steps: Vec<String> = state
            .steps
            .iter()
            .filter(|(_, info)| info.state == StepState::Failed || info.has_iteration_failures())
            .map(|(name, _)| name.clone())
            .collect();
        if !failed_steps.is_empty() {
            // Still draining: each in-flight command's own completion or
            // failure re-triggers us and we re-check.
            if has_in_flight_work_for_failure_drain(state, steps) {
                return Ok(OrchestrationResult {
                    state: ExecutionState::InProgress,
                    commands,
                    should_complete: false,
                    completion_status: None,
                    events_to_emit,
                    input: None,
                    waits_for: None,
                });
            }

            // All in-flight work drained, at least one step failed: emit the
            // terminal event. `steps` is a HashMap, so sort for a
            // deterministic message.
            failed_steps.sort();
            return Ok(OrchestrationResult {
                state: ExecutionState::Failed,
                commands: vec![],
                should_complete: true,
                completion_status: Some(CompletionStatus {
                    status: "FAILED".to_string(),
                    error: Some(format!("Failed steps: {}", failed_steps.join(", "))),
                    failed_steps: Some(failed_steps),
                }),
                events_to_emit,
                input: None,
                waits_for: None,
            });
        }

        // noetl/ai-meta#186 — `call.done` is a completion event for a step that
        // parked on an async callback, and ONLY for one.
        //
        // On the callback path the usual order inverts: `command.completed`
        // arrives first carrying only the external handle (and does not complete
        // the step — see `state::is_parked_on_callback`), and the terminal
        // `call.done` arrives later from the callback endpoint.  Without
        // admitting it here the resume would complete the step in state and
        // never re-evaluate the DAG, so no successor would ever dispatch.
        //
        // Gated on the execution having actually parked at some point rather
        // than admitted outright.  Every ordinary step emits a `call.done`
        // mid-flight, so accepting it unconditionally would add a whole
        // orchestration pass per step to every execution on the platform — a
        // hot-path cost for a feature only the container tool uses.  With the
        // gate, a playbook that never parks does exactly what it did before,
        // and the check itself is a scan of an already-resident map.
        let callback_resume_trigger = matches!(trigger_event_type, Some("call.done"))
            && state.steps.values().any(|s| s.uses_callback);

        // Only completion events give the steps something new to route. A poll
        // (no trigger) and the engine's own rows drive too: an earlier drive
        // may have stored only part of what it decided.
        if !callback_resume_trigger
            && !matches!(
                trigger_event_type,
                None | Some("command.completed")
                    | Some("action_completed")
                    | Some("step.exit")
                    | Some("step_completed")
                    | Some("iterator_completed")
                    | Some("step.enter")
                    | Some("step.skipped")
                    | Some("ctx.updated")
            )
        {
            return Ok(OrchestrationResult {
                state: ExecutionState::InProgress,
                commands,
                should_complete: false,
                completion_status: None,
                events_to_emit,
                input: None,
                waits_for: None,
            });
        }

        // Before the first routing decision only `start` can have run.
        let begun =
            |name: &str, info: &StepInfo| name != "start" && info.state != StepState::Pending;
        let mut unrecorded: Vec<&str> = state
            .steps
            .iter()
            .filter(|(name, info)| state.flow.is_none() && begun(name, info))
            .filter(|(name, _)| !state.opening.is_early(name))
            .map(|(name, _)| name.as_str())
            .collect();
        if !unrecorded.is_empty() {
            unrecorded.sort_unstable();
            return Err(CoreError::Validation(format!(
                "this execution's routing was not recorded ({} already began): it was started by \
                 an older server version and has to be finished there",
                unrecorded.join(", ")
            )));
        }
        if let Some(gap) = state.opening.gap(|name| steps.contains_key(name)) {
            return Err(invalid_flow(gap));
        }
        let graph = Graph::new(workflow);
        let no_flow = Flow::default();
        let mut plan =
            Plan::replay(&graph, state.flow.as_ref().unwrap_or(&no_flow)).map_err(invalid_flow)?;

        // #76: Sequential-iterator next-dispatch.
        //
        // When a command.completed arrives for a sequential-mode
        // iterator step that has more iterations to go, dispatch
        // the next iteration.  The guard avoids double-dispatch
        // across orchestrator passes: dispatch only when the
        // number of dispatched iterations equals the number of
        // completed iterations (no in-flight iteration).
        //
        // This block runs before the transition-evaluation loop
        // because the iterator step is NOT completed yet (only
        // individual iterations are), so the transition loop
        // won't pick it up.
        //
        // A parked iteration completes on its callback's `call.done`, so that
        // trigger advances the loop too, here and in the cursor drive below.
        let command_finished = callback_resume_trigger
            || matches!(
                trigger_event_type,
                Some("command.completed") | Some("action_completed")
            );
        if command_finished {
            for step in workflow {
                let step_name = &step.step;
                let Some(step_info) = state.steps.get(step_name) else {
                    continue;
                };
                let Some(expected) = step_info.iterations_expected else {
                    continue;
                };
                let completed = step_info.iterations_completed();
                if completed >= expected {
                    continue;
                } // all done
                if completed == 0 {
                    continue;
                } // not started yet
                if step_info.iterations_dispatched != completed {
                    continue;
                } // in-flight iteration

                let Some(step_def) = steps.get(step_name.as_str()) else {
                    continue;
                };
                let Some(loop_cfg) = step_def.r#loop.as_ref() else {
                    continue;
                };

                let is_sequential = loop_cfg
                    .spec
                    .as_ref()
                    .map(|s| s.mode == LoopMode::Sequential)
                    .unwrap_or(true); // default is Sequential
                if !is_sequential {
                    continue;
                }

                let next_idx = completed as usize;
                let shimmed = with_ctx_shims(context);
                // noetl/ai-meta#123: name the loop step in any surfaced error.
                let items = self
                    .evaluator
                    .evaluate_loop(loop_cfg.in_expr.as_deref().unwrap_or(""), &shimmed)
                    .map_err(|e| prefix_loop_step_error(step_name, e))?;
                if next_idx >= items.len() {
                    continue;
                } // safety guard

                info!(
                    "Sequential iterator '{}': dispatching iteration {}/{} after previous completed",
                    step_name,
                    next_idx + 1,
                    expected
                );

                let item = items.into_iter().nth(next_idx).unwrap();
                let iter_meta = IteratorMetadata {
                    parent_execution_id: state.execution_id,
                    iterator_step: step_name.clone(),
                    item_var: loop_cfg.iterator.clone(),
                    item,
                    index: next_idx,
                    total: expected as usize,
                };
                let mut command = self.command_builder.build_iteration_command(
                    0,
                    state.execution_id,
                    state.catalog_id,
                    0,
                    step_def,
                    context,
                    iter_meta,
                )?;
                tag_visit(&mut command, step_info.visit);
                commands.push(command);
            }
        }

        // noetl/ai-meta#100: cursor-loop drive.
        //
        // On a completion event, advance each active `mode: cursor` step:
        //   - claim still in flight        -> wait
        //   - claim done, rows unreported  -> wait for the report
        //   - claim returned 0 rows        -> DRAIN: emit a `__cursor_drained`
        //                                     step.exit. Once it is stored, the
        //                                     next drive routes the step's
        //                                     `next` arcs (event.name=loop.done)
        //   - claim returned K rows, body
        //     not all dispatched           -> dispatch body command(s) per row,
        //                                     bounded by frame.row_concurrency
        //   - all K body rows done         -> re-claim the next frame
        // The claim runs as a normal tool command on a worker; no long-lived
        // worker holds a slot (honors agents/rules/execution-model.md).
        //
        // A poll may find a drain that was not stored, but it issues nothing:
        // the command it would repeat can be on its way.
        {
            let cursor_steps: Vec<String> = workflow
                .iter()
                .filter(|step| {
                    let info = state.steps.get(&step.step);
                    info.is_some_and(|i| i.is_cursor && i.state != StepState::Completed)
                })
                .map(|step| step.step.clone())
                .collect();

            for step_name in cursor_steps {
                let Some(step_def) = steps.get(step_name.as_str()) else {
                    continue;
                };
                let Some(loop_cfg) = step_def.r#loop.as_ref() else {
                    continue;
                };
                let Some(cursor) = loop_cfg.cursor.as_ref() else {
                    continue;
                };
                // noetl/server#617: use the limits resolved at entry, against
                // the entry context (transition args, arc set); this pass's
                // `context` does not carry those. Re-resolve only for a
                // `step.enter` written before the limits were recorded, and
                // always for literal limits (they resolve the same each pass).
                let entry_limits = state
                    .steps
                    .get(&step_name)
                    .and_then(|si| si.cursor_frame_limits)
                    .filter(|_| cursor_frame_limits_templated(loop_cfg));
                let (max_rows, row_concurrency) = match entry_limits {
                    Some(limits) => limits,
                    None => cursor_frame_limits(&self.renderer, &step_name, loop_cfg, context)?,
                };

                // Frame state is maintained incrementally on StepInfo by
                // apply_event (no per-trigger event rescan).
                let info = &state.steps[&step_name];
                let latest = info.cursor_frames.iter().next_back();
                let (frame_idx, frame) = match latest {
                    Some((&idx, frame)) => (idx, frame),
                    None if !command_finished => continue,
                    None => {
                        // Entered but no claim issued yet — claim frame 0.
                        let mut cmd = self.command_builder.build_cursor_claim_command(
                            state.execution_id,
                            state.catalog_id,
                            step_def,
                            cursor,
                            context,
                            0,
                            max_rows,
                        )?;
                        tag_visit(&mut cmd, info.visit);
                        commands.push(cmd);
                        continue;
                    }
                };
                if !frame.claim_completed {
                    continue; // claim in flight; its completion re-triggers us
                }
                if frame.is_unresolved() {
                    // It did find rows: to end the loop here would lose them.
                    return Err(CoreError::Validation(format!(
                        "cursor loop '{step_name}': {UNREAD_ROWS}"
                    )));
                }
                if !frame.is_reported() {
                    // The claim's `call.done` has not been folded, or does not
                    // say what was found. That is not the same as nothing.
                    waits_for = Some(format!(
                        "cursor loop '{step_name}': the claim of frame {frame_idx} completed, \
                         but its list of rows is missing"
                    ));
                    continue;
                }
                let k = frame.claim_rows.len();
                if k == 0 && info.cursor_commands_in_flight() > 0 {
                    continue; // the exit says that nothing is left
                }
                if k == 0 {
                    // DRAIN — the claim found no more work.
                    let visit = info.visit.unwrap_or_default();
                    let (_, meta) = plan.commit(Op::Exit(visit), None).map_err(invalid_flow)?;
                    // The frame whose claim found nothing. The fold accepts
                    // the exit only if its claim did.
                    let mut drained = serde_json::json!({
                        "__cursor_drained": true,
                        "frame": frame_idx,
                    });
                    if let Some(uri) = &frame.claim_ref {
                        // A replay cannot read it, so say what it held.
                        drained["claim_ref"] = uri.as_str().into();
                        drained["claim_empty"] = true.into();
                    }
                    events_to_emit.push(EventToEmit {
                        context: Some(drained),
                        result: Some(serde_json::json!({
                            "cursor": "drained",
                            "frames": frame_idx
                        })),
                        meta: Some(meta),
                        ..EventToEmit::new("step.exit", Some(&step_name), "COMPLETED")
                    });
                    info!(
                        "Cursor loop '{}' drained after {} frame(s)",
                        step_name,
                        frame_idx + 1
                    );
                    continue;
                }
                if !command_finished {
                    continue;
                }
                if frame.body_completed >= k {
                    // Frame fully processed — claim the next frame.
                    let mut cmd = self.command_builder.build_cursor_claim_command(
                        state.execution_id,
                        state.catalog_id,
                        step_def,
                        cursor,
                        context,
                        frame_idx + 1,
                        max_rows,
                    )?;
                    tag_visit(&mut cmd, info.visit);
                    commands.push(cmd);
                    continue;
                }
                // Dispatch the next body command(s), bounded by row_concurrency.
                let in_flight = frame.body_issued.saturating_sub(frame.body_completed);
                if frame.body_issued < k && in_flight < row_concurrency {
                    let can_issue = (row_concurrency - in_flight).min(k - frame.body_issued);
                    for r in frame.body_issued..(frame.body_issued + can_issue) {
                        let iter_meta = IteratorMetadata {
                            parent_execution_id: state.execution_id,
                            iterator_step: step_name.clone(),
                            item_var: loop_cfg.iterator.clone(),
                            item: frame.claim_rows[r].clone(),
                            index: r,
                            total: k,
                        };
                        let mut body_cmd = self.command_builder.build_iteration_command(
                            0,
                            state.execution_id,
                            state.catalog_id,
                            0,
                            step_def,
                            context,
                            iter_meta,
                        )?;
                        body_cmd.metadata = Some(serde_json::json!({
                            "cursor": {
                                "phase": "body",
                                "step": step_name,
                                "frame": frame_idx,
                                "row": r
                            }
                        }));
                        tag_visit(&mut body_cmd, info.visit);
                        commands.push(body_cmd);
                    }
                }
                // else: body in flight — wait for completions to re-trigger.
            }
        }

        // An empty loop was entered, but its synthetic exit was not stored.
        for step in workflow {
            let Some(info) = state.steps.get(&step.step) else {
                continue;
            };
            let empty = info.iterations_expected == Some(0);
            if empty && !info.is_cursor && info.state != StepState::Completed {
                let visit = info.visit.unwrap_or_default();
                events_to_emit.push(exit_empty_loop(&mut plan, &step.step, visit)?);
            }
        }

        // Every finished visit that has not routed yet decides now, once. Its
        // conditions are never read again. Playbook order, not HashMap order:
        // with several arcs into one target, the winner (and its args / `set:`)
        // must be reproducible.
        //
        // One exception: a step in a loop that chose nothing may choose again
        // as long as anything that could change its mind is still going on.
        let open: HashMap<usize, Vid> = plan.open().map(|(v, node)| (node, v)).collect();
        let mut undecided: Vec<(Vid, &Step, i64)> = Vec::new();
        for (node, step) in workflow.iter().enumerate() {
            let (Some(&visit), Some(info)) = (open.get(&node), state.steps.get(&step.step)) else {
                continue;
            };
            let gen = match info.completed_event_id {
                Some(gen) if info.state == StepState::Completed => gen,
                _ => continue,
            };
            let mut shimmed = with_ctx_shims(context);
            // noetl/ai-meta#100 (PFT parity): expose the producing step's
            // result as `output` so arc `when:` conditions like
            // `{{ output.data.row_count }}` resolve. The same data is also
            // available under the step name, but `output` is the
            // step-agnostic alias the canonical playbooks use.
            if let Some(out) = output_namespace(state, &step.step) {
                shimmed.insert("output".to_string(), out);
            }
            // A completed loop step surfaces `event.name == "loop.done"` to
            // its next-arc conditions, the canonical DSL gate for "after the
            // loop finishes" (noetl/ai-meta#84).
            if step.r#loop.is_some() {
                shimmed.insert(
                    "event".to_string(),
                    serde_json::json!({ "name": "loop.done" }),
                );
            }
            let arcs: Vec<Pick> = self
                .evaluator
                .evaluate_next(step, &shimmed)?
                .into_iter()
                .enumerate()
                .filter(|(_, result)| result.matched)
                .filter_map(|(arc, result)| result.next_step.map(|to| Pick { arc, to }))
                .collect();
            for pick in &arcs {
                if pick.to != "end" && !steps.contains_key(pick.to.as_str()) {
                    warn!("Next step '{}' not found in workflow", pick.to);
                }
            }
            if arcs.is_empty() && graph.in_loop(node) {
                undecided.push((visit, step, gen));
            } else {
                events_to_emit.push(route(&mut plan, step, visit, gen, arcs)?);
            }
        }

        // Go on until nothing may start any more. Each landing changes what
        // can still happen, so what may start next is asked again every time.
        let mut trails: HashMap<Vid, Trail> = HashMap::new();
        loop {
            let Some(key) = plan.ready().map_err(invalid_flow)? else {
                if undecided.is_empty() || plan.open().count() > undecided.len() {
                    break;
                }
                // Nothing is left that could change these.
                for (visit, step, gen) in undecided.drain(..) {
                    events_to_emit.push(route(&mut plan, step, visit, gen, Vec::new())?);
                }
                continue;
            };
            let (node, step) = (key.0, &workflow[key.0]);
            let name = step.step.as_str();
            let offers = plan.offers(&key);
            let land = Land {
                step: name.to_string(),
                inputs: offers.iter().map(|offer| offer.port).collect(),
            };
            // The first arc wins: only its args / `set:` reach the step.
            let (winner, path) = (offers[0].port, offers[0].path.clone());
            let is_cursor = |name: &str| {
                let looped = steps.get(name).and_then(|s| s.r#loop.as_ref());
                looped.is_some_and(|l| l.mode() == LoopMode::Cursor)
            };
            if graph.in_loop(node) && plan.is_spinning(name, winner, is_cursor) {
                return Err(CoreError::Validation(format!(
                    "step '{name}' keeps coming round without anything to run"
                )));
            }
            let mut trail = match trails.remove(&winner.0) {
                Some(trail) => self.follow(trail, &path[path.len() - 1..], steps, &graph),
                None => self.follow(Trail::new(context), &path, steps, &graph),
            };

            // `step.when` enable-guard. When it is false, emit `step.skipped`
            // instead of `step.enter` and follow the step's own first matched
            // arc, in this same drive: a skip has no `command.completed` to
            // trigger the next one.
            let shimmed_ctx = with_ctx_shims(&trail.context);
            if !self.evaluator.evaluate_step_when(step, &shimmed_ctx)? {
                info!("Step '{}' skipped (when guard false)", name);
                let next = self
                    .evaluator
                    .evaluate_next(step, &shimmed_ctx)?
                    .into_iter()
                    .enumerate()
                    .filter(|(_, result)| result.matched)
                    .find_map(|(arc, result)| result.next_step.map(|to| Pick { arc, to }));
                trail.skip(name, &graph);
                // Same step, same context, same way on: it would come back
                // here for ever.
                if let (Some(next), Some((at, seen))) = (&next, trail.landings.split_last()) {
                    let again = |(hop, before): &(usize, String)| {
                        *before == at.1 && path[*hop] == (name.to_string(), next.arc)
                    };
                    if seen.iter().any(again) {
                        let first = path.iter().position(|(step, _)| step == name);
                        let round: Vec<&str> = path[first.unwrap_or_default()..]
                            .iter()
                            .map(|(step, _)| step.as_str())
                            .collect();
                        return Err(CoreError::Validation(format!(
                            "every step of the cycle {} -> {name} is skipped and nothing \
                             in it changes",
                            round.join(" -> ")
                        )));
                    }
                }
                if let Some(pick) = &next {
                    if pick.to != "end" && !steps.contains_key(pick.to.as_str()) {
                        warn!("Chained next step '{}' not found in workflow", pick.to);
                    }
                }
                let walk = Walk {
                    land,
                    route: path,
                    next,
                };
                let (visit, meta) = plan.commit(Op::Walk(walk), None).map_err(invalid_flow)?;
                events_to_emit.push(EventToEmit {
                    context: trail.with_params.clone(),
                    meta: Some(meta),
                    ..EventToEmit::new("step.skipped", Some(name), "SKIPPED")
                });
                trails.insert(visit, trail);
                continue;
            }

            let (visit, meta) = plan.commit(Op::Enter(land), None).map_err(invalid_flow)?;
            let first_command = commands.len();
            let enter_context = self.start_step(
                state,
                step,
                &trail.context,
                trail.with_params.take(),
                &mut commands,
            )?;
            for command in &mut commands[first_command..] {
                tag_visit(command, Some(visit));
            }
            events_to_emit.push(EventToEmit {
                context: enter_context,
                meta: Some(meta),
                ..EventToEmit::new("step.enter", Some(name), "ENTERED")
            });
            if commands.len() == first_command {
                // Its `next` is routed once this exit is stored.
                events_to_emit.push(exit_empty_loop(&mut plan, name, visit)?);
            }
        }

        // #67: report every step that was left and that nobody can come to
        // any more. This is for readers of the log; routing never looks at it.
        for (port, node) in plan.exclusions() {
            let name = graph.name(node);
            info!("Step '{name}' skipped (exclusive routing chose a sibling)");
            let (_, meta) = plan.commit(Op::Exclude(port), None).map_err(invalid_flow)?;
            events_to_emit.push(EventToEmit {
                meta: Some(meta),
                ..EventToEmit::new("step.skipped", Some(name), "SKIPPED")
            });
        }

        // R3c parallel-branch completion: complete when no step runs, waits or
        // has still to route, and some branch came to an end: a step without
        // `next`, `end`, or a skipped step with nowhere to go. Otherwise every
        // branch stopped at a step that ran and matched no arc; that playbook
        // stays open.
        if plan.open().next().is_none() && !plan.is_drained() {
            return Err(CoreError::Validation(format!(
                "nothing runs, but these steps still wait for each other: {}",
                plan.waiting().join(", ")
            )));
        }
        let should_complete = plan.is_drained() && plan.ended();

        let completion_status = if should_complete {
            // Check for failures
            let failed_steps: Vec<String> = state
                .steps
                .iter()
                .filter(|(_, info)| info.error.is_some())
                .map(|(name, _)| name.clone())
                .collect();

            if failed_steps.is_empty() {
                Some(CompletionStatus {
                    status: "COMPLETED".to_string(),
                    error: None,
                    failed_steps: None,
                })
            } else {
                Some(CompletionStatus {
                    status: "FAILED".to_string(),
                    error: Some(format!("Failed steps: {}", failed_steps.join(", "))),
                    failed_steps: Some(failed_steps),
                })
            }
        } else {
            None
        };

        Ok(OrchestrationResult {
            state: ExecutionState::InProgress,
            commands,
            should_complete,
            completion_status,
            events_to_emit,
            input: None,
            waits_for,
        })
    }

    /// Queue what an entered step runs first. Returns the context of its
    /// `step.enter`. A loop over an empty collection queues nothing.
    fn start_step(
        &self,
        state: &WorkflowState,
        step: &Step,
        context: &HashMap<String, serde_json::Value>,
        with_params: Option<serde_json::Value>,
        commands: &mut Vec<Command>,
    ) -> CoreResult<Option<serde_json::Value>> {
        let name = step.step.as_str();
        let Some(loop_cfg) = step.r#loop.as_ref() else {
            info!("Transitioning to step: {}", name);
            commands.push(self.command_builder.build_command(
                0,
                state.execution_id,
                state.catalog_id,
                0,
                step,
                context,
                None,
            )?);
            return Ok(with_params);
        };

        // noetl/ai-meta#100: `mode: cursor` — claim-based work loop.  On
        // entry, emit a `step.enter` carrying the `__cursor_loop` marker (so
        // claim/body completions don't complete the step) and dispatch the
        // first claim command.  The cursor-drive block then fans out the body
        // per claimed row, re-claims, and drains.
        if let (LoopMode::Cursor, Some(cursor)) = (loop_cfg.mode(), loop_cfg.cursor.as_ref()) {
            // Resolved once, here, against the entry context (transition
            // args, arc set), and carried on the step.enter so every drive
            // pass uses the same values (noetl/server#617). A bad template
            // fails on entry, not mid-loop.
            let (max_rows, row_concurrency) =
                cursor_frame_limits(&self.renderer, name, loop_cfg, context)?;
            let mut enter_obj = match with_params {
                Some(serde_json::Value::Object(m)) => m,
                _ => serde_json::Map::new(),
            };
            enter_obj.insert("__cursor_loop".to_string(), serde_json::json!(true));
            // Recorded only for templated limits: a literal re-resolves to
            // the same value on every pass, and leaving it out keeps a
            // literal-limit loop's step.enter and state (digest) exactly as
            // before #617. The key is orchestrator-owned: a user-supplied
            // value under the same name (from `next[].args`) is dropped first
            // (review r5).
            enter_obj.remove(CURSOR_FRAME_LIMITS_KEY);
            if cursor_frame_limits_templated(loop_cfg) {
                enter_obj.insert(
                    CURSOR_FRAME_LIMITS_KEY.to_string(),
                    serde_json::json!({
                        "max_rows": max_rows,
                        "row_concurrency": row_concurrency,
                    }),
                );
            }
            commands.push(self.command_builder.build_cursor_claim_command(
                state.execution_id,
                state.catalog_id,
                step,
                cursor,
                context,
                0,
                max_rows,
            )?);
            info!(
                "Cursor loop '{}' entered — claiming frame 0 (max_rows={})",
                name, max_rows
            );
            return Ok(Some(serde_json::Value::Object(enter_obj)));
        }

        // R3b iterator fan-out. The single `step.enter` event carries
        // `iterations_expected` in its context so state reconstruction can
        // aggregate per-iteration `command.completed` events into one
        // step-level completion (see `state.rs::apply_event`).
        //
        // noetl/ai-meta#123: prepend the offending step name so the surfaced
        // `playbook.failed` names *which* loop step's `in:` failed (a
        // non-iterable here returns Err, which the caller turns into a
        // terminal FAILED — not a silent commands=0).
        let items = self
            .evaluator
            .evaluate_loop(
                loop_cfg.in_expr.as_deref().unwrap_or(""),
                &with_ctx_shims(context),
            )
            .map_err(|e| prefix_loop_step_error(name, e))?;
        let total: usize = items.len();
        let parallel = loop_cfg
            .spec
            .as_ref()
            .is_some_and(|s| s.mode == LoopMode::Parallel);
        info!(
            "Fanning out {} iterations for step '{}' (iterator='{}', mode={})",
            total,
            name,
            loop_cfg.iterator,
            if parallel { "parallel" } else { "sequential" },
        );
        // #76: parallel = all items at once; sequential (the default) = only
        // iteration 0, the rest are dispatched one at a time as each
        // command.completed arrives.
        let dispatch_count = if parallel { total } else { 1 };
        for (index, item) in items.into_iter().take(dispatch_count).enumerate() {
            let iter_meta = IteratorMetadata {
                parent_execution_id: state.execution_id,
                iterator_step: name.to_string(),
                item_var: loop_cfg.iterator.clone(),
                item,
                index,
                total,
            };
            commands.push(self.command_builder.build_iteration_command(
                0,
                state.execution_id,
                state.catalog_id,
                0,
                step,
                context,
                iter_meta,
            )?);
        }
        let enter_ctx = merge_iteration_context(with_params, total as i32, &loop_cfg.iterator);
        Ok(Some(enter_ctx))
    }

    /// Extend `trail` by `hops`, the last ones of its path.
    fn follow(
        &self,
        mut trail: Trail,
        hops: &[(String, usize)],
        steps: &HashMap<&str, &Step>,
        graph: &Graph,
    ) -> Trail {
        for (i, hop) in hops.iter().enumerate() {
            (trail.context, trail.with_params) =
                self.apply_route(std::slice::from_ref(hop), steps, &trail.context);
            trail.hops += 1;
            // All steps between two arcs of a path were skipped.
            if let Some((skipped, _)) = hops.get(i + 1) {
                trail.skip(skipped, graph);
            }
        }
        trail
    }

    /// The context a route's target starts from: every arc's `args` and
    /// rendered `set:` applied in order over `context`. Also returns the last
    /// arc's `args`.
    ///
    /// - legacy `args` (Targets) are merged as written, no rendering and no
    ///   scope-stripping;
    /// - arc-level `set:` (Router) is rendered, then scope-stripped by
    ///   `apply_set_mutations`. Mirrors Python's transitions.py:786-791.
    ///
    /// ⚠ noetl/server#595 (follow-up): arc-level `set:` sees only the
    /// reference summary of an externalised result.
    fn apply_route(
        &self,
        route: &[(String, usize)],
        steps: &HashMap<&str, &Step>,
        context: &HashMap<String, serde_json::Value>,
    ) -> (
        HashMap<String, serde_json::Value>,
        Option<serde_json::Value>,
    ) {
        let mut ctx = context.clone();
        let mut with_params = None;
        for (name, arc_idx) in route {
            let Some(arc) = steps
                .get(name.as_str())
                .and_then(|step| EvaluationResult::taken(step, *arc_idx))
            else {
                continue; // the plan has checked every recorded arc
            };
            if let Some(serde_json::Value::Object(params)) = &arc.with_params {
                for (k, v) in params {
                    ctx.insert(k.clone(), v.clone());
                }
            }
            if let Some(set_vars) = &arc.arc_set_vars {
                // ctx/workload shims so {{ ctx.X }} templates resolve.
                let shimmed = with_ctx_shims(&ctx);
                let mut rendered: HashMap<String, serde_json::Value> =
                    HashMap::with_capacity(set_vars.len());
                for (key, val) in set_vars {
                    let rendered_val = match self.renderer.render_value(val, &shimmed) {
                        Ok(v) => v,
                        Err(e) => {
                            warn!("arc set: template render error for key '{}': {}", key, e);
                            val.clone()
                        }
                    };
                    rendered.insert(key.clone(), rendered_val);
                }
                apply_set_mutations(&mut ctx, &rendered);
            }
            with_params = arc.with_params;
        }
        (ctx, with_params)
    }

    /// Handle a failed step.
    pub fn handle_failure(
        &self,
        _state: &WorkflowState,
        step_name: &str,
        error: &str,
    ) -> CoreResult<OrchestrationResult> {
        info!("Handling failure for step '{}': {}", step_name, error);

        let events_to_emit = vec![EventToEmit {
            error: Some(error.to_string()),
            ..EventToEmit::new("step_failed", Some(step_name), "FAILED")
        }];

        Ok(OrchestrationResult {
            state: ExecutionState::Failed,
            commands: vec![],
            should_complete: true,
            completion_status: Some(CompletionStatus {
                status: "FAILED".to_string(),
                error: Some(error.to_string()),
                failed_steps: Some(vec![step_name.to_string()]),
            }),
            events_to_emit,
            input: None,
            waits_for: None,
        })
    }
}

/// Must the failure gate keep waiting before it ends the playbook
/// (noetl/server#669)?
///
/// Not `state.has_running_steps()`: once a step has failed nothing new is
/// dispatched, so a healthy sequential or cursor loop stays "running" between
/// two commands with nothing left to finish it, and waiting on it never ends.
/// And a parallel loop can look finished while its commands are still being
/// issued. So count outstanding commands, per loop mode:
///
/// - parallel: every expected iteration is, or is about to be, issued, so wait
///   for all of them. `execute` issues a `start` loop's commands one by one,
///   and a failure can land in between, when issued == settled;
/// - sequential and cursor: only what was actually issued, except that a loop
///   just entered has its first command on the way: `step.enter` is written
///   before `command.issued`, and a sibling can fail in between;
/// - anything else: the step is entered and not finished.
fn has_in_flight_work_for_failure_drain(
    state: &WorkflowState,
    steps: &HashMap<&str, &Step>,
) -> bool {
    state.steps.iter().any(|(name, info)| {
        let entered = info.state == StepState::Entered;
        if info.is_cursor {
            return info.cursor_commands_in_flight() > 0
                || (entered && info.cursor_issued.is_empty());
        }
        if let Some(expected) = info.iterations_expected {
            let parallel = steps
                .get(name.as_str())
                .and_then(|s| s.r#loop.as_ref())
                .is_some_and(|l| l.mode() == LoopMode::Parallel);
            return if parallel {
                info.iterations_settled() < expected.max(0) as usize
            } else {
                info.sequential_iteration_in_flight()
                    || (entered && expected > 0 && info.iterations_dispatched == 0)
            };
        }
        // The states `WorkflowState::running_steps` counts.
        matches!(
            info.state,
            StepState::Entered
                | StepState::CommandIssued
                | StepState::CommandClaimed
                | StepState::CommandStarted
        )
    })
}

/// Convert a serde_json::Value to HashMap (extracts top-level object keys).
fn value_to_hashmap(value: &serde_json::Value) -> HashMap<String, serde_json::Value> {
    match value {
        serde_json::Value::Object(map) => map.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        _ => HashMap::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playbook::{Metadata, NextSpec, ToolDefinition, ToolKind, ToolSpec};
    use chrono::{DateTime, Utc};

    fn make_step(name: &str, next: Option<&str>) -> Step {
        Step {
            step: name.to_string(),
            desc: None,
            spec: None,
            when: None,
            args: None,
            vars: None,
            set_vars: None,
            r#loop: None,
            tool: ToolDefinition::Single(Box::new(ToolSpec {
                kind: ToolKind::Python,
                eval: None,
                auth: None,
                libs: None,
                args: None,
                code: Some("return {}".to_string()),
                url: None,
                method: None,
                query: None,
                command: None,
                connection: None,
                params: None,
                headers: None,
                output_select: None,
                extra: HashMap::new(),
            })),
            next: next.map(|n| NextSpec::Single(n.to_string())),
        }
    }

    fn make_event(event_type: &str, node_name: Option<&str>) -> Event {
        Event {
            event_id: 1,
            execution_id: 12345,
            catalog_id: 67890,
            event_type: event_type.to_string(),
            node_name: node_name.map(|s| s.to_string()),
            status: "".to_string(),
            context: None,
            result: None,
            meta: None,
            // Fixed epoch — the core has no clock (deterministic fixtures).
            timestamp: DateTime::from_timestamp(0, 0).unwrap(),
            parent_execution_id: None,
            attempt: None,
        }
    }

    /// Store an emitted event the way the server does.
    fn stored(emit: &EventToEmit, event_id: i64, timestamp: DateTime<Utc>) -> Event {
        let mut result = serde_json::json!({ "status": emit.status });
        if let Some(context @ serde_json::Value::Object(_)) = &emit.context {
            result["context"] = context.clone();
        }
        let mut event = make_event(&emit.event_type, emit.node_name.as_deref());
        event.event_id = event_id;
        event.timestamp = timestamp;
        event.result = Some(result);
        event.meta = Some(EngineMeta::stored(emit.meta.as_ref()));
        event
    }

    /// `events` with the routing they imply on record, as the engine would
    /// have written it: a step routes to those of its targets that turn up
    /// later. Logs written by hand leave that out. Event ids are assigned anew.
    pub(super) fn recorded(events: &[Event], playbook: &Playbook) -> Vec<Event> {
        let workflow = &playbook.workflow;
        let graph = Graph::new(workflow);
        let mut out: Vec<Event> = Vec::new();
        let mut renumbered: HashMap<i64, i64> = HashMap::new();
        for (i, event) in events.iter().enumerate() {
            let at = event.timestamp;
            let name = event.node_name.as_deref().unwrap_or("start");
            let enters = event.event_type == "step.enter";
            let skips = event.event_type == "step.skipped";
            let fold = WorkflowState::from_events(&out);
            let open = |info: &StepInfo| {
                info.visit.is_some()
                    && !matches!(info.state, StepState::Completed | StepState::Skipped)
            };
            let goes_on = fold
                .as_ref()
                .and_then(|s| s.steps.get(name))
                .is_some_and(open);
            if name != "start" && (enters || skips || !goes_on) {
                if !fold.is_some_and(|s| s.is_step_completed("start")) {
                    let mut done = make_event("command.completed", Some("start"));
                    done.event_id = out.len() as i64 + 1;
                    out.push(done);
                }
                let fold = WorkflowState::from_events(&out).unwrap();
                let no_flow = Flow::default();
                let mut plan =
                    Plan::replay(&graph, fold.flow.as_ref().unwrap_or(&no_flow)).unwrap();
                let undecided: Vec<(Vid, usize)> = plan.open().collect();
                for (visit, node) in undecided {
                    let step = &workflow[node];
                    let info = &fold.steps[&step.step];
                    if info.state != StepState::Completed {
                        continue;
                    }
                    let ahead = |target: &String| {
                        let mut ahead = events[i..].iter();
                        ahead.any(|e| e.node_name.as_ref() == Some(target))
                    };
                    let targets = crate::flow::collect_arc_targets(step).into_iter();
                    let arcs = targets
                        .enumerate()
                        .filter(|(_, to)| ahead(to))
                        .map(|(arc, to)| Pick { arc, to })
                        .collect();
                    let gen = info.completed_event_id.unwrap();
                    let emit = route(&mut plan, step, visit, gen, arcs).unwrap();
                    out.push(stored(&emit, out.len() as i64 + 1, at));
                }
                let (land, path) = plan.landing(name);
                let op = if skips {
                    let step = workflow.iter().find(|s| s.step == name).unwrap();
                    let mut targets = crate::flow::collect_arc_targets(step).into_iter();
                    Op::Walk(Walk {
                        land,
                        route: path,
                        next: targets.next().map(|to| Pick { arc: 0, to }),
                    })
                } else {
                    Op::Enter(land)
                };
                let (_, meta) = plan.commit(op, None).unwrap();
                let mut begins = match enters || skips {
                    true => event.clone(),
                    false => make_event("step.enter", Some(name)),
                };
                begins.event_id = out.len() as i64 + 1;
                begins.meta = Some(EngineMeta::stored(Some(&meta)));
                renumbered.insert(event.event_id, begins.event_id);
                out.push(begins);
                if enters || skips {
                    continue;
                }
            }
            let mut event = event.clone();
            let id = out.len() as i64 + 1;
            renumbered.insert(event.event_id, id);
            event.event_id = id;
            if let Some(gen) = event
                .result
                .as_mut()
                .and_then(|r| r.pointer_mut("/context/gen"))
            {
                *gen = renumbered[&gen.as_i64().unwrap()].into();
            }
            out.push(event);
        }
        out
    }

    // Moved from state.rs when state moved into noetl-orchestrate-core
    // (noetl/ai-meta#109): this is a state+orchestrator integration test, so it
    // lives with the orchestrator (a server type) until the orchestrator moves too.
    #[test]
    fn test_auth0_login_full_orchestrator_arc_routing_repro() {
        use crate::orchestrator::WorkflowOrchestrator;
        let yaml = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: t
  path: t
workload:
  request_id: "req-123"
workflow:
  - step: start
    tool:
      kind: python
      code: |
        result = {"error": "Invalid JWT format"}
    next:
      spec:
        mode: exclusive
      arcs:
        - step: err_cb
          when: "{{ (start.error is defined) and request_id }}"
        - step: end_step
          when: "{{ start.error is defined and not request_id }}"
        - step: create
          when: "{{ start.sub is defined }}"
  - step: err_cb
    tool: { kind: python, code: "result = {}" }
  - step: end_step
    tool: { kind: python, code: "result = {}" }
  - step: create
    tool: { kind: python, code: "result = {}" }
"#;
        let playbook = serde_yaml::from_str::<crate::playbook::Playbook>(yaml).unwrap();

        let mut e_started = make_event("playbook_started", None);
        e_started.event_id = 1;
        e_started.context = Some(serde_json::json!({
            "workload": { "request_id": "req-123" },
            "path": "t"
        }));
        let mut e_issued = make_event("command.issued", Some("start"));
        e_issued.event_id = 2;
        let mut e_done = make_event("call.done", Some("start"));
        e_done.event_id = 3;
        e_done.result = Some(serde_json::json!({
            "status": "COMPLETED",
            "context": { "result": { "status": "success", "context": {
                "data": { "error": "Invalid JWT format" }, "status": "success" } } }
        }));
        let mut e_completed = make_event("command.completed", Some("start"));
        e_completed.event_id = 4;
        e_completed.result = Some(serde_json::json!({
            "status": "success", "context": { "status": "success", "command_id": "x" }
        }));

        let events = vec![e_started, e_issued, e_done, e_completed];
        let orch = WorkflowOrchestrator::new();
        let result = orch
            .evaluate(&events, &playbook, Some("command.completed"))
            .expect("evaluate ok");

        let skipped: Vec<String> = result
            .events_to_emit
            .iter()
            .filter(|e| e.event_type == "step.skipped")
            .filter_map(|e| e.node_name.clone())
            .collect();
        let cmds: Vec<String> = result
            .commands
            .iter()
            .map(|c| c.step_name.clone())
            .collect();
        assert!(
            !skipped.contains(&"err_cb".to_string()),
            "err_cb arc must fire (start.error defined + request_id truthy), not skip. \
             skipped={skipped:?} commands={cmds:?}"
        );
    }

    /// noetl/server#617: a cursor loop whose frame limits are templates.
    fn templated_cursor_playbook() -> crate::playbook::Playbook {
        serde_yaml::from_str(
            r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: t, path: t }
workflow:
  - step: start
    tool: { kind: python, code: "result = {}" }
    next: cur
  - step: cur
    loop:
      iterator: row
      cursor: { claim: "select id from q limit {{ __frame_max_rows }}" }
      spec:
        mode: cursor
        frame:
          max_rows: "{{ workload.batch }}"
          row_concurrency: "{{ workload.conc }}"
          lease_seconds: "{{ workload.lease }}"
    tool: { kind: python, code: "result = {}" }
"#,
        )
        .unwrap()
    }

    /// Events up to `start` completing, with `workload` as the seed.
    fn started_then_start_done(workload: serde_json::Value) -> Vec<Event> {
        let mut e_started = make_event("playbook_started", None);
        e_started.context = Some(serde_json::json!({ "workload": workload, "path": "t" }));
        let mut e_issued = make_event("command.issued", Some("start"));
        e_issued.event_id = 2;
        let mut e_done = make_event("call.done", Some("start"));
        e_done.event_id = 3;
        e_done.result = Some(serde_json::json!({
            "status": "COMPLETED",
            "context": { "result": { "status": "success", "context": {
                "data": {}, "status": "success" } } }
        }));
        let mut e_completed = make_event("command.completed", Some("start"));
        e_completed.event_id = 4;
        e_completed.result = Some(serde_json::json!({
            "status": "success", "context": { "status": "success", "command_id": "x" }
        }));
        vec![e_started, e_issued, e_done, e_completed]
    }

    /// One drive pass over `events`, run (a) from a fresh fold of the WAL,
    /// (b) from that fold serialised to JSON and back (the worker-driven
    /// handoff), and (c) from a snapshot of the fold of `events[..snapshot_at]`,
    /// serialised and restored, then advanced by `apply_event` over the rest.
    fn drive_three_ways(
        events: &[Event],
        playbook: &crate::playbook::Playbook,
        snapshot_at: usize,
    ) -> Vec<(&'static str, CoreResult<OrchestrationResult>)> {
        use crate::state::WorkflowState;
        let orch = WorkflowOrchestrator::new();
        let trigger = Some("command.completed");
        let latest_ts = events.last().map(|e| e.timestamp);
        let round_trip = |s: &WorkflowState| -> WorkflowState {
            serde_json::from_str(&serde_json::to_string(s).unwrap()).unwrap()
        };
        let mut handoff = round_trip(&WorkflowState::from_events(events).unwrap());
        let mut restored = round_trip(&WorkflowState::from_events(&events[..snapshot_at]).unwrap());
        for e in &events[snapshot_at..] {
            restored.apply_event(e);
        }
        vec![
            ("fresh fold", orch.evaluate(events, playbook, trigger)),
            (
                "handoff",
                orch.evaluate_state(&mut handoff, latest_ts, playbook, trigger),
            ),
            (
                "snapshot restore",
                orch.evaluate_state(&mut restored, latest_ts, playbook, trigger),
            ),
        ]
    }

    fn claim_sql(cmd: &Command) -> &str {
        cmd.tool
            .config
            .as_ref()
            .and_then(|c| c.get("command"))
            .and_then(|c| c.as_str())
            .unwrap_or_default()
    }

    #[test]
    fn templated_frame_max_rows_is_rendered_into_the_claim() {
        let playbook = templated_cursor_playbook();
        let events = started_then_start_done(serde_json::json!({
            "batch": 7, "conc": 2, "lease": 30
        }));
        let result = WorkflowOrchestrator::new()
            .evaluate(&events, &playbook, Some("command.completed"))
            .expect("evaluate ok");
        let claims: Vec<&Command> = result
            .commands
            .iter()
            .filter(|c| c.step_name == "cur")
            .collect();
        assert_eq!(claims.len(), 1, "one frame-0 claim: {:?}", result.commands);
        assert_eq!(claim_sql(claims[0]), "select id from q limit 7");
    }

    #[test]
    fn templated_frame_row_concurrency_bounds_the_body_dispatch() {
        let playbook = templated_cursor_playbook();
        let mut events = started_then_start_done(serde_json::json!({
            "batch": 5, "conc": "2", "lease": 30
        }));
        let mut enter = make_event("step.enter", Some("cur"));
        enter.event_id = 5;
        enter.result = Some(serde_json::json!({"context": {"__cursor_loop": true}}));
        let mut claim = make_event("command.issued", Some("cur"));
        claim.event_id = 6;
        claim.meta =
            Some(serde_json::json!({"command_id": "c0", "cursor": {"phase": "claim", "frame": 0}}));
        let mut claim_data = make_event("call.done", Some("cur"));
        claim_data.event_id = 7;
        claim_data.result = Some(serde_json::json!({
            "context": {"command_id": "c0", "data": {"rows": [{"id": 1}, {"id": 2}, {"id": 3}, {"id": 4}]}}
        }));
        let mut claim_done = make_event("command.completed", Some("cur"));
        claim_done.event_id = 8;
        claim_done.meta = Some(serde_json::json!({"command_id": "c0"}));
        events.extend([enter, claim, claim_data, claim_done]);

        let result = WorkflowOrchestrator::new()
            .evaluate(
                &recorded(&events, &playbook),
                &playbook,
                Some("command.completed"),
            )
            .expect("evaluate ok");
        let bodies = result
            .commands
            .iter()
            .filter(|c| {
                c.metadata
                    .as_ref()
                    .and_then(|m| m.pointer("/cursor/phase"))
                    .and_then(|p| p.as_str())
                    == Some("body")
            })
            .count();
        assert_eq!(bodies, 2, "4 claimed rows, row_concurrency renders to 2");
    }

    /// noetl/server#617 review r1: frame limits that render against
    /// transition-local values (`next[].args`, arc `set`) keep those values on
    /// every drive pass, not only at entry. The later passes' context does not
    /// carry the args, so they read the limits recorded on the `step.enter`.
    #[test]
    fn templated_frame_limits_from_transition_values_hold_across_drive_passes() {
        let cursor_step = r#"
  - step: cur
    loop:
      iterator: row
      cursor: { claim: "select id from q limit {{ __frame_max_rows }}" }
      spec:
        mode: cursor
        frame: { max_rows: "{{ batch }}", row_concurrency: "{{ conc }}" }
    tool: { kind: python, code: "result = {}" }
"#;
        let head = "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata: { name: t, path: t }\n\
                    workflow:\n  - step: start\n    tool: { kind: python, code: \"result = {}\" }\n";
        for (how, next) in [
            (
                "args",
                "    next: [{ step: cur, args: { batch: 3, conc: 2 } }]\n",
            ),
            (
                "arc set",
                "    next: { arcs: [{ step: cur, set: { ctx.batch: 3, ctx.conc: 2 } }] }\n",
            ),
        ] {
            let playbook: crate::playbook::Playbook =
                serde_yaml::from_str(&format!("{head}{next}{cursor_step}")).unwrap();
            let mut events = started_then_start_done(serde_json::json!({}));

            // Pass 1: entry resolves against the transition values.
            let entry = WorkflowOrchestrator::new()
                .evaluate(&events, &playbook, Some("command.completed"))
                .unwrap_or_else(|e| panic!("{how}: entry: {e}"));
            let claim0: Vec<&Command> = entry
                .commands
                .iter()
                .filter(|c| c.step_name == "cur")
                .collect();
            assert_eq!(claim0.len(), 1, "{how}: {:?}", entry.commands);
            assert_eq!(claim_sql(claim0[0]), "select id from q limit 3", "{how}");

            // Persist the entry, then claim frame 0 (3 rows).
            // The routing decision (5) and the step.enter (6).
            for emit in &entry.events_to_emit {
                let id = events.len() as i64 + 1;
                events.push(stored(emit, id, DateTime::from_timestamp(0, 0).unwrap()));
            }
            let mut claim = make_event("command.issued", Some("cur"));
            claim.event_id = 7;
            claim.meta = Some(
                serde_json::json!({"command_id": "c0", "cursor": {"phase": "claim", "frame": 0}}),
            );
            let mut claim_data = make_event("call.done", Some("cur"));
            claim_data.event_id = 8;
            claim_data.result = Some(serde_json::json!({
                "context": {"command_id": "c0", "data": {"rows": [{"id": 1}, {"id": 2}, {"id": 3}]}}
            }));
            let mut claim_done = make_event("command.completed", Some("cur"));
            claim_done.event_id = 9;
            claim_done.meta = Some(serde_json::json!({"command_id": "c0"}));
            events.extend([claim, claim_data, claim_done]);

            // Review r4: every later pass is driven three ways: a fresh fold of
            // the WAL, the worker-driven handoff (the fold serialised to JSON
            // and back, as src/handlers/events.rs hands `WorkflowState` to the
            // orchestrate plugin), and a snapshot restore (the state right
            // after the step.enter, serialised, restored, then advanced by the
            // later events). All three must see the entry-resolved limits.
            let snapshot_at = 6;
            assert_eq!(events[snapshot_at - 1].event_type, "step.enter");
            let drive = |events: &[Event], pass: &str| {
                drive_three_ways(events, &playbook, snapshot_at)
                    .into_iter()
                    .map(|(mode, r)| {
                        (
                            mode,
                            r.unwrap_or_else(|e| panic!("{how}: {pass} ({mode}): {e}")),
                        )
                    })
                    .collect::<Vec<_>>()
            };

            // Pass 2: body dispatch bounded by the entry-resolved concurrency.
            let bodies = |r: &OrchestrationResult| {
                r.commands
                    .iter()
                    .filter(|c| {
                        c.metadata
                            .as_ref()
                            .and_then(|m| m.pointer("/cursor/phase"))
                            .and_then(|p| p.as_str())
                            == Some("body")
                    })
                    .count()
            };
            for (mode, pass2) in drive(&events, "body pass") {
                assert_eq!(bodies(&pass2), 2, "{how} ({mode}): conc 2 from the entry");
            }

            // All three rows done: pass 3 re-claims with the entry's max_rows.
            let mut id = 10;
            for r in 0..3 {
                let cid = format!("b{r}");
                let mut issued = make_event("command.issued", Some("cur"));
                issued.event_id = id;
                issued.meta = Some(serde_json::json!({
                    "command_id": cid, "cursor": {"phase": "body", "frame": 0}
                }));
                let mut done = make_event("command.completed", Some("cur"));
                done.event_id = id + 1;
                done.meta = Some(serde_json::json!({ "command_id": cid }));
                id += 2;
                events.extend([issued, done]);
            }
            for (mode, pass3) in drive(&events, "re-claim pass") {
                let claim1: Vec<&Command> = pass3
                    .commands
                    .iter()
                    .filter(|c| c.step_name == "cur" && bodies_free(c))
                    .collect();
                assert_eq!(claim1.len(), 1, "{how} ({mode}): {:?}", pass3.commands);
                assert_eq!(
                    claim_sql(claim1[0]),
                    "select id from q limit 3",
                    "{how} ({mode})"
                );
            }
        }

        fn bodies_free(c: &Command) -> bool {
            c.metadata
                .as_ref()
                .and_then(|m| m.pointer("/cursor/phase"))
                .and_then(|p| p.as_str())
                != Some("body")
        }
    }

    /// noetl/server#617 review r3: a templated-limit cursor execution refolds
    /// from its WAL to the same canonical digest as the live state (and a
    /// serialised snapshot of it), the refold rebuilds the entry-resolved
    /// limits, and the rendered limits do not enter the digest at all.
    #[test]
    fn templated_frame_limits_refold_from_the_wal_to_the_live_digest() {
        use crate::state::{canonical_state_digest, WorkflowState};
        let playbook = templated_cursor_playbook();
        let mut events = started_then_start_done(serde_json::json!({
            "batch": 7, "conc": 2, "lease": 30
        }));
        let entry = WorkflowOrchestrator::new()
            .evaluate(&events, &playbook, Some("command.completed"))
            .expect("evaluate ok");
        let enter_ctx = entry
            .events_to_emit
            .iter()
            .find(|e| e.event_type == "step.enter" && e.node_name.as_deref() == Some("cur"))
            .and_then(|e| e.context.clone())
            .expect("cursor step.enter emitted");
        let mut enter = make_event("step.enter", Some("cur"));
        enter.event_id = 5;
        enter.result = Some(serde_json::json!({ "status": "ok", "context": enter_ctx }));
        let mut claim = make_event("command.issued", Some("cur"));
        claim.event_id = 6;
        claim.meta =
            Some(serde_json::json!({"command_id": "c0", "cursor": {"phase": "claim", "frame": 0}}));
        events.extend([enter, claim]);

        let live = WorkflowState::from_events(&events).expect("live fold");
        assert_eq!(live.steps["cur"].cursor_frame_limits, Some((7, 2)));

        // The WAL as persisted (JSON rows), refolded.
        let wal = serde_json::to_string(&events).unwrap();
        let replayed: Vec<Event> = serde_json::from_str(&wal).unwrap();
        let refold = WorkflowState::from_events(&replayed).expect("refold");
        assert_eq!(refold.steps["cur"].cursor_frame_limits, Some((7, 2)));
        assert_eq!(
            canonical_state_digest(&refold),
            canonical_state_digest(&live)
        );

        // A serialised snapshot of the live state keeps the limits (review r4)
        // and hashes the same as the live state and the WAL refold.
        let snapshot: WorkflowState =
            serde_json::from_str(&serde_json::to_string(&live).unwrap()).unwrap();
        assert_eq!(snapshot.steps["cur"].cursor_frame_limits, Some((7, 2)));
        assert_eq!(
            canonical_state_digest(&snapshot),
            canonical_state_digest(&live)
        );

        // Templated limits are part of the state (and so of the digest); only
        // literal-limit loops are pinned to the pre-#617 digest
        // (`state::tests::cursor_frame_limits_never_move_the_digest`).
        let mut stripped = events.clone();
        let ctx = stripped[4]
            .result
            .as_mut()
            .and_then(|r| r.get_mut("context"))
            .and_then(|c| c.as_object_mut())
            .expect("step.enter context");
        assert!(
            ctx.remove(CURSOR_FRAME_LIMITS_KEY).is_some(),
            "fixture lacks key"
        );
        let old = WorkflowState::from_events(&stripped).expect("fold");
        assert_eq!(old.steps["cur"].cursor_frame_limits, None);
        assert_ne!(canonical_state_digest(&old), canonical_state_digest(&live));
    }

    /// noetl/server#617 review r4: a literal-limit cursor loop's step.enter
    /// carries no `__frame_*` keys, so its folded state (and digest) is what
    /// it was before #617 and `cursor_frame_limits` is never serialised.
    #[test]
    fn literal_frame_limits_leave_step_enter_as_before() {
        use crate::state::WorkflowState;
        for frame in ["", "\n        frame: { max_rows: 7, row_concurrency: 2 }"] {
            let playbook: crate::playbook::Playbook = serde_yaml::from_str(&format!(
                r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: {{ name: t, path: t }}
workflow:
  - step: start
    tool: {{ kind: python, code: "result = {{}}" }}
    next: cur
  - step: cur
    loop:
      iterator: row
      cursor: {{ claim: "select id from q limit {{{{ __frame_max_rows }}}}" }}
      spec:
        mode: cursor{frame}
    tool: {{ kind: python, code: "result = {{}}" }}
"#
            ))
            .unwrap();
            let mut events = started_then_start_done(serde_json::json!({}));
            let entry = WorkflowOrchestrator::new()
                .evaluate(&events, &playbook, Some("command.completed"))
                .expect("evaluate ok");
            let enter_ctx = entry
                .events_to_emit
                .iter()
                .find(|e| e.event_type == "step.enter" && e.node_name.as_deref() == Some("cur"))
                .and_then(|e| e.context.clone())
                .expect("cursor step.enter emitted");
            assert_eq!(
                enter_ctx,
                serde_json::json!({ "__cursor_loop": true }),
                "{frame:?}"
            );
            let want = if frame.is_empty() { 1 } else { 7 };
            let claim = entry
                .commands
                .iter()
                .find(|c| c.step_name == "cur")
                .expect("frame-0 claim");
            assert_eq!(
                claim_sql(claim),
                format!("select id from q limit {want}"),
                "{frame:?}"
            );
            let mut enter = make_event("step.enter", Some("cur"));
            enter.event_id = 5;
            enter.context = Some(enter_ctx);
            events.push(enter);
            let state = WorkflowState::from_events(&events).expect("fold");
            assert_eq!(state.steps["cur"].cursor_frame_limits, None);
            assert!(!serde_json::to_string(&state)
                .unwrap()
                .contains("cursor_frame_limits"));
        }
    }

    /// Review r5 helper: `start` enters `cur` via `next`, frame 0 claims three
    /// rows, then the body pass and (all bodies done) the re-claim pass are
    /// each driven three ways (`drive_three_ways`). Returns what every pass
    /// saw (frame-0 claim SQL, body count, re-claim SQL) and the canonical
    /// digests of the fresh fold, handoff and snapshot-restored states.
    fn cursor_limits_seen(next: &str, frame: &str) -> (Vec<String>, Vec<String>) {
        use crate::state::{canonical_state_digest, WorkflowState};
        let playbook: crate::playbook::Playbook = serde_yaml::from_str(&format!(
            r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: {{ name: t, path: t }}
workflow:
  - step: start
    tool: {{ kind: python, code: "result = {{}}" }}
{next}
  - step: cur
    loop:
      iterator: row
      cursor: {{ claim: "select id from q limit {{{{ __frame_max_rows }}}}" }}
      spec:
        mode: cursor
        frame: {frame}
    tool: {{ kind: python, code: "result = {{}}" }}
"#
        ))
        .unwrap();
        let phase = |c: &Command| {
            c.metadata
                .as_ref()
                .and_then(|m| m.pointer("/cursor/phase"))
                .and_then(|p| p.as_str())
                .map(str::to_string)
        };
        let mut seen = Vec::new();
        let mut digests = Vec::new();
        let mut events = started_then_start_done(serde_json::json!({}));

        let entry = WorkflowOrchestrator::new()
            .evaluate(&events, &playbook, Some("command.completed"))
            .expect("entry");
        let claim0 = entry
            .commands
            .iter()
            .find(|c| c.step_name == "cur")
            .expect("frame-0 claim");
        seen.push(format!("entry: {}", claim_sql(claim0)));

        // The routing decision (5) and the step.enter (6).
        for emit in &entry.events_to_emit {
            let id = events.len() as i64 + 1;
            events.push(stored(emit, id, DateTime::from_timestamp(0, 0).unwrap()));
        }
        let mut claim = make_event("command.issued", Some("cur"));
        claim.event_id = 7;
        claim.meta =
            Some(serde_json::json!({"command_id": "c0", "cursor": {"phase": "claim", "frame": 0}}));
        let mut claim_data = make_event("call.done", Some("cur"));
        claim_data.event_id = 8;
        claim_data.result = Some(serde_json::json!({
            "context": {"command_id": "c0", "data": {"rows": [{"id": 1}, {"id": 2}, {"id": 3}]}}
        }));
        let mut claim_done = make_event("command.completed", Some("cur"));
        claim_done.event_id = 9;
        claim_done.meta = Some(serde_json::json!({"command_id": "c0"}));
        events.extend([claim, claim_data, claim_done]);

        let snapshot_at = 6;
        let record_digests = |events: &[Event], digests: &mut Vec<String>| {
            let round_trip = |s: &WorkflowState| -> WorkflowState {
                serde_json::from_str(&serde_json::to_string(s).unwrap()).unwrap()
            };
            let fold = WorkflowState::from_events(events).unwrap();
            let mut restored =
                round_trip(&WorkflowState::from_events(&events[..snapshot_at]).unwrap());
            for e in &events[snapshot_at..] {
                restored.apply_event(e);
            }
            for s in [&fold, &round_trip(&fold), &restored] {
                digests.push(canonical_state_digest(s));
            }
        };

        record_digests(&events, &mut digests);
        for (mode, r) in drive_three_ways(&events, &playbook, snapshot_at) {
            let r = r.unwrap_or_else(|e| panic!("body pass ({mode}): {e}"));
            let bodies = r
                .commands
                .iter()
                .filter(|c| phase(c).as_deref() == Some("body"))
                .count();
            seen.push(format!("body pass ({mode}): {bodies} bodies"));
        }

        let mut id = 10;
        for r in 0..3 {
            let cid = format!("b{r}");
            let mut issued = make_event("command.issued", Some("cur"));
            issued.event_id = id;
            issued.meta = Some(serde_json::json!({
                "command_id": cid, "cursor": {"phase": "body", "frame": 0}
            }));
            let mut done = make_event("command.completed", Some("cur"));
            done.event_id = id + 1;
            done.meta = Some(serde_json::json!({ "command_id": cid }));
            id += 2;
            events.extend([issued, done]);
        }
        record_digests(&events, &mut digests);
        for (mode, r) in drive_three_ways(&events, &playbook, snapshot_at) {
            let r = r.unwrap_or_else(|e| panic!("re-claim pass ({mode}): {e}"));
            let claims: Vec<String> = r
                .commands
                .iter()
                .filter(|c| c.step_name == "cur" && phase(c).as_deref() != Some("body"))
                .map(|c| claim_sql(c).to_string())
                .collect();
            seen.push(format!("re-claim pass ({mode}): {claims:?}"));
        }
        (seen, digests)
    }

    /// The frame limits a three-row frame with max_rows 3 / row_concurrency 2
    /// shows on every pass and drive mode.
    fn expected_limits_3_2() -> Vec<String> {
        let mut want = vec!["entry: select id from q limit 3".to_string()];
        for mode in ["fresh fold", "handoff", "snapshot restore"] {
            want.push(format!("body pass ({mode}): 2 bodies"));
        }
        for mode in ["fresh fold", "handoff", "snapshot restore"] {
            want.push(format!(
                "re-claim pass ({mode}): [\"select id from q limit 3\"]"
            ));
        }
        want
    }

    /// `next[].args` that collide with the claim-render names and with the
    /// orchestrator's frame-limits key.
    const COLLIDING_ARGS: &str = "__frame_max_rows: 50, __frame_row_concurrency: 10, \
                                  __cursor_frame_limits: { max_rows: 50, row_concurrency: 10 }";

    /// noetl/server#617 review r5: a literal-limit cursor loop reached with
    /// `next[].args` named like the frame limits keeps its literal limits on
    /// every pass (fresh fold, handoff, snapshot restore), and its state hashes
    /// the same as without those args.
    #[test]
    fn literal_frame_limits_ignore_colliding_transition_args() {
        let frame = "{ max_rows: 3, row_concurrency: 2 }";
        let (plain_seen, plain_digests) = cursor_limits_seen("    next: cur", frame);
        let (args_seen, args_digests) = cursor_limits_seen(
            &format!("    next: [{{ step: cur, args: {{ {COLLIDING_ARGS} }} }}]"),
            frame,
        );
        assert_eq!(plain_seen, expected_limits_3_2());
        assert_eq!(args_seen, expected_limits_3_2());
        assert_eq!(args_digests, plain_digests);
        // Fresh fold, handoff and snapshot restore agree at each pass.
        for pass in plain_digests.chunks(3) {
            assert!(pass.iter().all(|d| d == &pass[0]), "{pass:?}");
        }
    }

    /// noetl/server#617 review r5: a templated-limit loop reached with the
    /// same colliding args still uses its entry-resolved limits on every pass.
    #[test]
    fn templated_frame_limits_ignore_colliding_transition_args() {
        let (seen, digests) = cursor_limits_seen(
            &format!(
                "    next: [{{ step: cur, args: {{ batch: 3, conc: 2, {COLLIDING_ARGS} }} }}]"
            ),
            r#"{ max_rows: "{{ batch }}", row_concurrency: "{{ conc }}" }"#,
        );
        assert_eq!(seen, expected_limits_3_2());
        for pass in digests.chunks(3) {
            assert!(pass.iter().all(|d| d == &pass[0]), "{pass:?}");
        }
    }

    #[test]
    fn templated_frame_limit_that_is_not_a_number_fails_the_step() {
        let playbook = templated_cursor_playbook();
        for batch in [
            serde_json::json!("lots"),
            serde_json::json!(2.5),
            serde_json::Value::Null,
        ] {
            let events = started_then_start_done(serde_json::json!({
                "batch": batch, "conc": 1, "lease": 30
            }));
            let err = WorkflowOrchestrator::new()
                .evaluate(&events, &playbook, Some("command.completed"))
                .expect_err("a non-numeric max_rows must fail");
            let msg = err.to_string();
            assert!(
                msg.contains("loop step 'cur'")
                    && msg.contains("'loop.spec.frame.max_rows' template '{{ workload.batch }}'")
                    && msg.contains("did not render to a valid 64-bit integer")
                    // Review r7: the rendered value is never shown.
                    && !msg.contains("lots")
                    && !msg.contains("2.5"),
                "{msg}"
            );
        }
    }

    #[test]
    fn cursor_frame_tracking_via_apply_event() {
        // noetl/ai-meta#100: cursor frame progress is maintained INCREMENTALLY
        // by WorkflowState::apply_event (no per-trigger log rescan).  Drive a
        // state through the cursor lifecycle and assert StepInfo.cursor_frames.
        let mut ws = WorkflowState::new(123, 456);
        // step.enter carrying the __cursor_loop marker -> is_cursor.
        let mut enter = make_event("step.enter", Some("cur"));
        enter.result = Some(serde_json::json!({"context": {"__cursor_loop": true}}));
        ws.apply_event(&enter);
        assert!(ws.steps.get("cur").unwrap().is_cursor);

        let mut claim0 = make_event("command.issued", Some("cur"));
        claim0.meta =
            Some(serde_json::json!({"command_id": "c0", "cursor": {"phase": "claim", "frame": 0}}));
        ws.apply_event(&claim0);
        // The claim's RETURNING rows arrive on call.done.
        let mut claim0_data = make_event("call.done", Some("cur"));
        claim0_data.result = Some(serde_json::json!({
            "context": {"command_id": "c0", "data": {"rows": [{"id": 1}, {"id": 2}]}}
        }));
        ws.apply_event(&claim0_data);
        let mut claim0_done = make_event("command.completed", Some("cur"));
        claim0_done.meta = Some(serde_json::json!({"command_id": "c0"}));
        ws.apply_event(&claim0_done);

        let f0 = ws.steps.get("cur").unwrap().cursor_frames[&0].clone();
        assert!(f0.claim_completed);
        assert_eq!(f0.claim_rows.len(), 2, "claim returned 2 rows");
        // The cursor sub-command completions must NOT complete the step.
        assert_ne!(ws.steps.get("cur").unwrap().state, StepState::Completed);

        // One body row issued + completed.
        let mut body0 = make_event("command.issued", Some("cur"));
        body0.meta =
            Some(serde_json::json!({"command_id": "b0", "cursor": {"phase": "body", "frame": 0}}));
        ws.apply_event(&body0);
        let mut body0_done = make_event("command.completed", Some("cur"));
        body0_done.meta = Some(serde_json::json!({"command_id": "b0"}));
        ws.apply_event(&body0_done);
        let f0 = ws.steps.get("cur").unwrap().cursor_frames[&0].clone();
        assert_eq!(f0.body_issued, 1);
        assert_eq!(f0.body_completed, 1);

        // Repeated completion events for the same command_id are deduped.
        ws.apply_event(&body0_done);
        assert_eq!(
            ws.steps.get("cur").unwrap().cursor_frames[&0].body_completed,
            1,
            "dedup repeat"
        );

        // Drain frame 1 (0 rows).
        let mut claim1 = make_event("command.issued", Some("cur"));
        claim1.meta =
            Some(serde_json::json!({"command_id": "c1", "cursor": {"phase": "claim", "frame": 1}}));
        ws.apply_event(&claim1);
        let mut claim1_data = make_event("call.done", Some("cur"));
        claim1_data.result =
            Some(serde_json::json!({"context": {"command_id": "c1", "data": {"rows": []}}}));
        ws.apply_event(&claim1_data);
        let mut claim1_done = make_event("command.completed", Some("cur"));
        claim1_done.meta = Some(serde_json::json!({"command_id": "c1"}));
        ws.apply_event(&claim1_done);
        let f1 = ws.steps.get("cur").unwrap().cursor_frames[&1].clone();
        assert!(f1.claim_completed && f1.claim_rows.is_empty());

        // Re-entry (loop-back): a fresh step.enter resets frame tracking.
        ws.apply_event(&enter);
        assert!(ws.steps.get("cur").unwrap().cursor_frames.is_empty());
    }

    #[test]
    fn test_evaluate_initial_state() {
        let orchestrator = WorkflowOrchestrator::new();

        let events = vec![{
            let mut e = make_event("playbook_started", None);
            e.context = Some(serde_json::json!({
                "workload": {},
                "path": "test",
                "version": "1"
            }));
            e
        }];

        let playbook = Playbook {
            api_version: "noetl.io/v2".to_string(),
            kind: "Playbook".to_string(),
            metadata: Metadata {
                name: "test_playbook".to_string(),
                path: Some("test/path".to_string()),
                description: None,
                labels: None,
                extra: HashMap::new(),
            },
            workload: None,
            vars: None,
            keychain: None,
            workbook: None,
            workflow: vec![
                make_step("start", Some("step2")),
                make_step("step2", Some("end")),
                make_step("end", None),
            ],
        };

        let result = orchestrator.evaluate(&events, &playbook, None).unwrap();

        assert_eq!(result.state, ExecutionState::InProgress);
        assert!(!result.commands.is_empty());
        assert!(!result.events_to_emit.is_empty());
    }

    #[test]
    fn test_evaluate_errors_on_invalid_template_in_step_body() {
        // noetl/ai-meta#54 (e2e regression sweep): a step whose tool
        // `code` body carries an invalid Jinja expression (`{{ ctx.* }}`)
        // must make `evaluate` return `Err` — deterministically, not
        // `Ok`-with-no-commands and not a panic.  `handlers::events::
        // trigger_orchestrator` relies on this contract to emit a
        // terminal `playbook.failed` event instead of stranding the
        // execution in RUNNING forever (the original symptom:
        // `test_vars_template_access` hung after `set_variables`).
        let orchestrator = WorkflowOrchestrator::new();

        // `start` has completed; evaluate must now build the command for
        // `bad_step`, which renders its invalid-template code body.
        let events = vec![
            {
                let mut e = make_event("playbook_started", None);
                e.context = Some(serde_json::json!({
                    "workload": {}, "path": "test", "version": "1"
                }));
                e
            },
            make_event("command.completed", Some("start")),
        ];

        let bad_step = {
            let mut s = make_step("bad_step", Some("end"));
            s.tool = ToolDefinition::Single(Box::new(ToolSpec {
                kind: ToolKind::Python,
                eval: None,
                auth: None,
                libs: None,
                args: None,
                code: Some("# uses {{ ctx.* }} templates\nresult = {}".to_string()),
                url: None,
                method: None,
                query: None,
                command: None,
                connection: None,
                params: None,
                headers: None,
                output_select: None,
                extra: HashMap::new(),
            }));
            s
        };

        let playbook = Playbook {
            api_version: "noetl.io/v2".to_string(),
            kind: "Playbook".to_string(),
            metadata: Metadata {
                name: "bad_template".to_string(),
                path: Some("test/bad_template".to_string()),
                description: None,
                labels: None,
                extra: HashMap::new(),
            },
            workload: None,
            vars: None,
            keychain: None,
            workbook: None,
            workflow: vec![
                make_step("start", Some("bad_step")),
                bad_step,
                make_step("end", None),
            ],
        };

        let result = orchestrator.evaluate(&events, &playbook, Some("command.completed"));
        assert!(
            result.is_err(),
            "evaluate must return Err for an invalid template in a step body, got Ok"
        );
    }

    #[test]
    fn test_handle_failure() {
        let orchestrator = WorkflowOrchestrator::new();
        let state = WorkflowState::new(12345, 67890);

        let result = orchestrator
            .handle_failure(&state, "failed_step", "Something went wrong")
            .unwrap();

        assert_eq!(result.state, ExecutionState::Failed);
        assert!(result.should_complete);
        assert!(result.completion_status.is_some());
        let status = result.completion_status.unwrap();
        assert_eq!(status.status, "FAILED");
        assert!(status.error.is_some());
    }

    #[test]
    fn test_command_failed_emits_terminal_playbook_failed() {
        // noetl/ai-meta#58 — process_in_progress used to early-return
        // on command.failed and never emit the terminal playbook.failed
        // event.  Execution would stall mid-flight forever.  With the
        // fix, a command.failed trigger drains in-flight work and
        // (when nothing is still running) marks the playbook as
        // FAILED with the failed_steps list populated.
        let orchestrator = WorkflowOrchestrator::new();

        let start = make_step("start", Some("eval_flag"));
        let eval_flag = make_step("eval_flag", Some("end"));
        let end = make_step("end", None);

        let events = vec![
            {
                let mut e = make_event("playbook_started", None);
                e.context = Some(serde_json::json!({
                    "workload": {}, "path": "test", "version": "1"
                }));
                e
            },
            make_event("command.completed", Some("start")),
            make_event("step.enter", Some("eval_flag")),
            {
                let mut e = make_event("call.error", Some("eval_flag"));
                e.result = Some(serde_json::json!({"error": "Tool not found: workbook"}));
                e
            },
            {
                let mut e = make_event("command.failed", Some("eval_flag"));
                e.result = Some(serde_json::json!({"error": "Tool not found: workbook"}));
                e
            },
        ];

        let playbook = Playbook {
            api_version: "noetl.io/v2".to_string(),
            kind: "Playbook".to_string(),
            metadata: Metadata {
                name: "fail_terminal".to_string(),
                path: Some("test/fail_terminal".to_string()),
                description: None,
                labels: None,
                extra: HashMap::new(),
            },
            workload: None,
            vars: None,
            keychain: None,
            workbook: None,
            workflow: vec![start, eval_flag, end],
        };

        let result = orchestrator
            .evaluate(&events, &playbook, Some("command.failed"))
            .unwrap();

        assert!(
            result.should_complete,
            "command.failed must terminate the playbook when no other steps are running"
        );
        assert_eq!(result.state, ExecutionState::Failed);
        let status = result
            .completion_status
            .expect("completion_status must be populated on terminal failure");
        assert_eq!(status.status, "FAILED");
        assert_eq!(
            status.failed_steps.as_ref().unwrap(),
            &vec!["eval_flag".to_string()]
        );
        assert!(status.error.as_ref().unwrap().contains("eval_flag"));
    }

    #[test]
    fn test_command_failed_defers_terminal_while_sibling_running() {
        // Parallel-branch case: branch_a fails while branch_b is
        // still in flight.  The orchestrator must NOT mark the
        // playbook FAILED yet — wait for branch_b to drain so the
        // event log carries every branch's outcome.  When branch_b
        // eventually finishes (success or failure), the next trigger
        // round re-checks and emits the terminal event then.
        let orchestrator = WorkflowOrchestrator::new();

        let start = make_step_with_parallel_next("start", &["branch_a", "branch_b"]);
        let branch_a = make_step("branch_a", Some("end"));
        let branch_b = make_step("branch_b", Some("end"));
        let end = make_step("end", None);

        let events = vec![
            {
                let mut e = make_event("playbook_started", None);
                e.context = Some(serde_json::json!({
                    "workload": {}, "path": "test", "version": "1"
                }));
                e
            },
            make_event("command.completed", Some("start")),
            // Both branches entered + claimed.
            make_event("step.enter", Some("branch_a")),
            make_event("command.issued", Some("branch_a")),
            make_event("step.enter", Some("branch_b")),
            make_event("command.issued", Some("branch_b")),
            // branch_a fails; branch_b still running.
            {
                let mut e = make_event("call.error", Some("branch_a"));
                e.result = Some(serde_json::json!({"error": "branch_a blew up"}));
                e
            },
            {
                let mut e = make_event("command.failed", Some("branch_a"));
                e.result = Some(serde_json::json!({"error": "branch_a blew up"}));
                e
            },
        ];

        let playbook = Playbook {
            api_version: "noetl.io/v2".to_string(),
            kind: "Playbook".to_string(),
            metadata: Metadata {
                name: "fail_with_sibling".to_string(),
                path: Some("test/fail_with_sibling".to_string()),
                description: None,
                labels: None,
                extra: HashMap::new(),
            },
            workload: None,
            vars: None,
            keychain: None,
            workbook: None,
            workflow: vec![start, branch_a, branch_b, end],
        };

        let result = orchestrator
            .evaluate(&events, &playbook, Some("command.failed"))
            .unwrap();

        assert!(
            !result.should_complete,
            "playbook must NOT terminate while branch_b is still running"
        );
        // State stays InProgress for the deferred outcome.
        assert_eq!(result.state, ExecutionState::InProgress);
    }

    #[test]
    fn test_step_when_guard_skips_step() {
        // Playbook: start → middle (when=false) → end
        // Expectation: orchestrator emits step.skipped(middle) and
        // walks the chain forward to `end`, completing the workflow
        // without ever dispatching a command for `middle`.
        let orchestrator = WorkflowOrchestrator::new();

        let mut start = make_step("start", Some("middle"));
        // start has no guard
        start.when = None;
        let mut middle = make_step("middle", Some("end"));
        middle.when = Some("{{ false }}".to_string());
        let end = make_step("end", None);

        let events = vec![
            {
                let mut e = make_event("playbook_started", None);
                e.context = Some(serde_json::json!({
                    "workload": {},
                    "path": "test",
                    "version": "1"
                }));
                e
            },
            make_event("command.completed", Some("start")),
        ];

        let playbook = Playbook {
            api_version: "noetl.io/v2".to_string(),
            kind: "Playbook".to_string(),
            metadata: Metadata {
                name: "skip_test".to_string(),
                path: Some("test/skip".to_string()),
                description: None,
                labels: None,
                extra: HashMap::new(),
            },
            workload: None,
            vars: None,
            keychain: None,
            workbook: None,
            workflow: vec![start, middle, end],
        };

        let result = orchestrator
            .evaluate(&events, &playbook, Some("command.completed"))
            .unwrap();

        // No command dispatched (skip chain reached `end` directly).
        assert!(
            result.commands.is_empty(),
            "skip chain should not dispatch any command, got {:?}",
            result.commands
        );
        // Should complete with status=COMPLETED.
        assert!(result.should_complete);
        assert_eq!(
            result.completion_status.as_ref().map(|c| c.status.as_str()),
            Some("COMPLETED")
        );
        // A step.skipped event was emitted for `middle`.
        let skipped: Vec<_> = result
            .events_to_emit
            .iter()
            .filter(|e| e.event_type == "step.skipped")
            .collect();
        assert_eq!(skipped.len(), 1, "expected one step.skipped event");
        assert_eq!(skipped[0].node_name.as_deref(), Some("middle"));
    }

    #[test]
    fn test_step_when_guard_passes_dispatches_step() {
        // Same shape but middle's when is true — orchestrator
        // should dispatch a command for `middle` and emit
        // step.enter(middle) (no step.skipped).
        let orchestrator = WorkflowOrchestrator::new();

        let start = make_step("start", Some("middle"));
        let mut middle = make_step("middle", Some("end"));
        middle.when = Some("{{ true }}".to_string());
        let end = make_step("end", None);

        let events = vec![
            {
                let mut e = make_event("playbook_started", None);
                e.context = Some(serde_json::json!({
                    "workload": {},
                    "path": "test",
                    "version": "1"
                }));
                e
            },
            make_event("command.completed", Some("start")),
        ];

        let playbook = Playbook {
            api_version: "noetl.io/v2".to_string(),
            kind: "Playbook".to_string(),
            metadata: Metadata {
                name: "guard_test".to_string(),
                path: Some("test/guard".to_string()),
                description: None,
                labels: None,
                extra: HashMap::new(),
            },
            workload: None,
            vars: None,
            keychain: None,
            workbook: None,
            workflow: vec![start, middle, end],
        };

        let result = orchestrator
            .evaluate(&events, &playbook, Some("command.completed"))
            .unwrap();

        assert_eq!(result.commands.len(), 1, "should dispatch middle");
        let enters: Vec<_> = result
            .events_to_emit
            .iter()
            .filter(|e| e.event_type == "step.enter")
            .collect();
        assert_eq!(enters.len(), 1);
        assert_eq!(enters[0].node_name.as_deref(), Some("middle"));
        let skipped = result
            .events_to_emit
            .iter()
            .any(|e| e.event_type == "step.skipped");
        assert!(!skipped, "should NOT emit step.skipped when guard passes");
    }

    /// noetl/server#623 review: strict typing at the orchestrator level
    /// ([`WorkflowOrchestrator::with_options`]). Step `set:` and arc `set:`
    /// keep the plain leaf `"02134"` a string, the exact token `"{{ n }}"` is
    /// still typed, and the default orchestrator types both as before.
    #[test]
    fn strict_types_reach_step_and_arc_set() {
        let yaml = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: t, path: t }
workload: { n: 7 }
workflow:
  - step: start
    tool: { kind: python, code: "result = {}" }
    set: { ctx.zip: "02134", ctx.sn: "{{ n }}" }
    next:
      arcs:
        - step: second
          set: { ctx.azip: "02134", ctx.an: "{{ n }}" }
  - step: second
    tool: { kind: python, code: "result = {}" }
"#;
        let playbook: crate::playbook::Playbook = serde_yaml::from_str(yaml).unwrap();
        let events = started_then_start_done(serde_json::json!({ "n": 7 }));
        let strict = TemplateOptions::default().with_strict_types(true);
        for (mode, orch, want_zip) in [
            (
                "strict",
                WorkflowOrchestrator::with_options(false, strict),
                serde_json::json!("02134"),
            ),
            (
                "default",
                WorkflowOrchestrator::new(),
                serde_json::json!(2134),
            ),
        ] {
            let r = orch
                .evaluate(&events, &playbook, Some("command.completed"))
                .unwrap_or_else(|e| panic!("{mode}: {e}"));

            // Step `set:` is persisted as a `ctx.updated` event.
            let values = r
                .events_to_emit
                .iter()
                .find(|e| e.event_type == "ctx.updated")
                .and_then(|e| e.context.as_ref())
                .map(|c| c["values"].clone())
                .unwrap_or_else(|| panic!("{mode}: no ctx.updated: {:?}", r.events_to_emit));
            assert_eq!(values["zip"], want_zip, "{mode}: step set: {values}");
            assert_eq!(
                values["sn"],
                serde_json::json!(7),
                "{mode}: step set: {values}"
            );

            // Arc `set:` lands in the dispatched command's context.
            let cmd = r
                .commands
                .iter()
                .find(|c| c.step_name == "second")
                .unwrap_or_else(|| panic!("{mode}: no `second` command: {:?}", r.commands));
            let ctx = cmd.context.as_ref().expect("command context");
            assert_eq!(ctx.get("azip"), Some(&want_zip), "{mode}: arc set: {ctx:?}");
            assert_eq!(
                ctx.get("an"),
                Some(&serde_json::json!(7)),
                "{mode}: arc set: {ctx:?}"
            );
        }
    }

    /// noetl/server#623 review: loop `in:` is unaffected by strict typing at
    /// the orchestrator level: a literal `in: "[1,2,3]"` still fans out into
    /// three commands (it goes through `render_to_value`, always typed).
    #[test]
    fn strict_types_keep_a_literal_loop_list() {
        let yaml = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: t, path: t }
workflow:
  - step: start
    tool: { kind: python, code: "result = {}" }
    next:
      arcs:
        - step: looped
  - step: looped
    loop: { in: "[1,2,3]", iterator: n, spec: { mode: parallel } }
    tool: { kind: python, code: "result = {}" }
"#;
        let playbook: crate::playbook::Playbook = serde_yaml::from_str(yaml).unwrap();
        let events = started_then_start_done(serde_json::json!({}));
        for (mode, orch) in [
            (
                "strict",
                WorkflowOrchestrator::with_options(
                    false,
                    TemplateOptions::default().with_strict_types(true),
                ),
            ),
            ("default", WorkflowOrchestrator::new()),
        ] {
            let r = orch
                .evaluate(&events, &playbook, Some("command.completed"))
                .unwrap_or_else(|e| panic!("{mode}: {e}"));
            let iters: Vec<_> = r
                .commands
                .iter()
                .filter(|c| c.step_name == "looped")
                .collect();
            assert_eq!(iters.len(), 3, "{mode}: {:?}", r.commands);
            for (i, c) in iters.iter().enumerate() {
                let it = c.iterator.as_ref().expect("iterator metadata");
                assert_eq!((it.index, it.total), (i, 3), "{mode}");
            }
        }
    }

    #[test]
    fn test_step_loop_fans_out_iterations() {
        // Playbook: start → looped (loop.in=[1,2,3], mode=parallel) → end.
        // Expectation: orchestrator emits one step.enter(looped)
        // carrying iterations_expected=3 in context, and dispatches
        // three commands (one per item) each with iterator metadata.
        let orchestrator = WorkflowOrchestrator::new();

        let start = make_step("start", Some("looped"));
        let mut looped = make_step("looped", Some("end"));
        looped.r#loop = Some(crate::playbook::Loop {
            in_expr: Some("{{ [1, 2, 3] }}".to_string()),
            cursor: None,
            iterator: "n".to_string(),
            spec: Some(crate::playbook::LoopSpec {
                mode: LoopMode::Parallel,
                max_in_flight: None,
                frame: None,
            }),
        });
        let end = make_step("end", None);

        let events = vec![
            {
                let mut e = make_event("playbook_started", None);
                e.context = Some(serde_json::json!({
                    "workload": {},
                    "path": "test",
                    "version": "1"
                }));
                e
            },
            make_event("command.completed", Some("start")),
        ];

        let playbook = Playbook {
            api_version: "noetl.io/v2".to_string(),
            kind: "Playbook".to_string(),
            metadata: Metadata {
                name: "loop_test".to_string(),
                path: Some("test/loop".to_string()),
                description: None,
                labels: None,
                extra: HashMap::new(),
            },
            workload: None,
            vars: None,
            keychain: None,
            workbook: None,
            workflow: vec![start, looped, end],
        };

        let result = orchestrator
            .evaluate(&events, &playbook, Some("command.completed"))
            .unwrap();

        // Three iteration commands.
        assert_eq!(
            result.commands.len(),
            3,
            "expected 3 iteration commands, got {}",
            result.commands.len()
        );
        // All carry iterator metadata.
        for (idx, cmd) in result.commands.iter().enumerate() {
            let iter = cmd.iterator.as_ref().expect("iterator metadata present");
            assert_eq!(iter.index, idx);
            assert_eq!(iter.total, 3);
            assert_eq!(iter.iterator_step, "looped");
            assert_eq!(iter.item_var, "n");
        }
        // Exactly one step.enter, with iterations_expected=3.
        let enters: Vec<_> = result
            .events_to_emit
            .iter()
            .filter(|e| e.event_type == "step.enter")
            .collect();
        assert_eq!(enters.len(), 1);
        assert_eq!(enters[0].node_name.as_deref(), Some("looped"));
        let enter_ctx = enters[0].context.as_ref().unwrap();
        assert_eq!(
            enter_ctx
                .get("iterations_expected")
                .and_then(|v| v.as_i64()),
            Some(3)
        );
        assert_eq!(
            enter_ctx.get("iterator_var").and_then(|v| v.as_str()),
            Some("n")
        );
    }

    #[test]
    fn test_step_loop_sequential_dispatches_only_first() {
        // #76: Playbook: start → looped (loop.in=[1,2,3],
        // mode=sequential) → end.  Sequential mode dispatches only
        // iteration 0 at fan-out time; subsequent iterations are
        // dispatched one at a time as each command.completed arrives.
        let orchestrator = WorkflowOrchestrator::new();

        let start = make_step("start", Some("looped"));
        let mut looped = make_step("looped", Some("end"));
        looped.r#loop = Some(crate::playbook::Loop {
            in_expr: Some("{{ [1, 2, 3] }}".to_string()),
            cursor: None,
            iterator: "n".to_string(),
            spec: Some(crate::playbook::LoopSpec {
                mode: LoopMode::Sequential,
                max_in_flight: None,
                frame: None,
            }),
        });
        let end = make_step("end", None);

        let events = vec![
            {
                let mut e = make_event("playbook_started", None);
                e.context = Some(serde_json::json!({
                    "workload": {},
                    "path": "test",
                    "version": "1"
                }));
                e
            },
            make_event("command.completed", Some("start")),
        ];

        let playbook = Playbook {
            api_version: "noetl.io/v2".to_string(),
            kind: "Playbook".to_string(),
            metadata: Metadata {
                name: "seq_loop_test".to_string(),
                path: Some("test/seq_loop".to_string()),
                description: None,
                labels: None,
                extra: HashMap::new(),
            },
            workload: None,
            vars: None,
            keychain: None,
            workbook: None,
            workflow: vec![start, looped, end],
        };

        let result = orchestrator
            .evaluate(&events, &playbook, Some("command.completed"))
            .unwrap();

        // Sequential: only ONE command for iteration 0.
        assert_eq!(
            result.commands.len(),
            1,
            "sequential mode should dispatch only iteration 0, got {} commands",
            result.commands.len()
        );
        let iter = result.commands[0]
            .iterator
            .as_ref()
            .expect("iterator metadata present");
        assert_eq!(iter.index, 0);
        assert_eq!(iter.total, 3);
        assert_eq!(iter.iterator_step, "looped");
        assert_eq!(iter.item_var, "n");

        // step.enter still carries the full iterations_expected=3.
        let enters: Vec<_> = result
            .events_to_emit
            .iter()
            .filter(|e| e.event_type == "step.enter")
            .collect();
        assert_eq!(enters.len(), 1);
        let enter_ctx = enters[0].context.as_ref().unwrap();
        assert_eq!(
            enter_ctx
                .get("iterations_expected")
                .and_then(|v| v.as_i64()),
            Some(3)
        );
    }

    #[test]
    fn test_step_loop_sequential_dispatches_next_on_completion() {
        // #76: After iteration 0 completes, the sequential-next-
        // dispatch block should dispatch iteration 1.  Simulate the
        // state where iteration 0 has completed (step.enter with
        // iterations_expected=3, command.issued iteration 0,
        // command.completed iteration 0) and verify that the
        // orchestrator dispatches iteration 1.
        let orchestrator = WorkflowOrchestrator::new();

        let start = make_step("start", Some("looped"));
        let mut looped = make_step("looped", Some("end"));
        looped.r#loop = Some(crate::playbook::Loop {
            in_expr: Some("{{ [10, 20, 30] }}".to_string()),
            cursor: None,
            iterator: "n".to_string(),
            spec: Some(crate::playbook::LoopSpec {
                mode: LoopMode::Sequential,
                max_in_flight: None,
                frame: None,
            }),
        });
        let end = make_step("end", None);

        // Build event sequence: start completes → looped enters
        // (iterations_expected=3) → iteration 0 issued + completed.
        let events = vec![
            {
                let mut e = make_event("playbook_started", None);
                e.context = Some(serde_json::json!({
                    "workload": {},
                    "path": "test",
                    "version": "1"
                }));
                e
            },
            make_event("command.completed", Some("start")),
            {
                // step.enter with iterations_expected=3 (result
                // envelope shape as persisted by trigger_orchestrator).
                let mut e = make_event("step.enter", Some("looped"));
                e.result = Some(serde_json::json!({
                    "status": "ENTERED",
                    "context": {
                        "iterations_expected": 3,
                        "iterator_var": "n",
                    },
                }));
                e
            },
            {
                // command.issued for iteration 0
                let mut e = make_event("command.issued", Some("looped"));
                e.meta = Some(serde_json::json!({
                    "command_id": "1:looped:100:i0",
                    "iteration_index": 0,
                    "iteration_total": 3,
                }));
                e
            },
            {
                // command.completed for iteration 0
                let mut e = make_event("command.completed", Some("looped"));
                e.meta = Some(serde_json::json!({
                    "command_id": "1:looped:100:i0",
                }));
                e.result = Some(serde_json::json!({
                    "status": "success",
                    "context": {"command_id": "1:looped:100:i0"},
                    "data": {"value": 10},
                }));
                e
            },
        ];

        let playbook = Playbook {
            api_version: "noetl.io/v2".to_string(),
            kind: "Playbook".to_string(),
            metadata: Metadata {
                name: "seq_next_test".to_string(),
                path: Some("test/seq_next".to_string()),
                description: None,
                labels: None,
                extra: HashMap::new(),
            },
            workload: None,
            vars: None,
            keychain: None,
            workbook: None,
            workflow: vec![start, looped, end],
        };

        let result = orchestrator
            .evaluate(
                &recorded(&events, &playbook),
                &playbook,
                Some("command.completed"),
            )
            .unwrap();

        // Should dispatch exactly one command for iteration 1.
        assert_eq!(
            result.commands.len(),
            1,
            "expected 1 command for iteration 1, got {}",
            result.commands.len()
        );
        let iter = result.commands[0]
            .iterator
            .as_ref()
            .expect("iterator metadata present");
        assert_eq!(iter.index, 1, "expected iteration index 1");
        assert_eq!(iter.total, 3);
    }

    #[test]
    fn test_loop_done_event_name_dispatches_gated_downstream() {
        // noetl/ai-meta#84 regression: a fully-completed loop step must
        // surface `event.name == "loop.done"` to its next-arc conditions
        // so a `when: {{ event.name == "loop.done" }}` arc fires.  Before
        // the fix, `event` was never injected, the arc never matched, the
        // downstream step was skipped, and the execution hung after the
        // loop (concurrency-probe + load-test fixtures).
        use crate::playbook::{Loop, LoopSpec, NextArc, NextRouter, NextRouterSpec};

        let orchestrator = WorkflowOrchestrator::new();

        let start = make_step("start", Some("looped"));
        let mut looped = make_step("looped", None);
        looped.r#loop = Some(Loop {
            in_expr: Some("{{ [10, 20, 30] }}".to_string()),
            cursor: None,
            iterator: "n".to_string(),
            spec: Some(LoopSpec {
                mode: LoopMode::Sequential,
                max_in_flight: None,
                frame: None,
            }),
        });
        // next: validate WHEN event.name == "loop.done"
        looped.next = Some(NextSpec::Router(NextRouter {
            spec: Some(NextRouterSpec {
                mode: Some("exclusive".to_string()),
            }),
            arcs: vec![NextArc {
                step: "validate".to_string(),
                when: Some("{{ event.name == \"loop.done\" }}".to_string()),
                set_vars: None,
            }],
        }));
        let validate = make_step("validate", Some("end"));
        let end = make_step("end", None);

        // start completes → looped enters (iterations_expected=3) → all
        // three iterations issued + completed.  After the third completes
        // `looped` reaches StepState::Completed.
        let mut events = vec![
            {
                let mut e = make_event("playbook_started", None);
                e.context = Some(serde_json::json!({
                    "workload": {}, "path": "test", "version": "1"
                }));
                e
            },
            make_event("command.completed", Some("start")),
            {
                let mut e = make_event("step.enter", Some("looped"));
                e.result = Some(serde_json::json!({
                    "status": "ENTERED",
                    "context": { "iterations_expected": 3, "iterator_var": "n" },
                }));
                e
            },
        ];
        for i in 0..3 {
            let cid = format!("1:looped:100:i{}", i);
            let mut issued = make_event("command.issued", Some("looped"));
            issued.meta = Some(serde_json::json!({
                "command_id": cid, "iteration_index": i, "iteration_total": 3,
            }));
            events.push(issued);
            let mut done = make_event("command.completed", Some("looped"));
            done.meta = Some(serde_json::json!({ "command_id": cid }));
            done.result = Some(serde_json::json!({
                "status": "success", "context": {"command_id": cid}, "data": {"value": (i + 1) * 10},
            }));
            events.push(done);
        }

        let playbook = Playbook {
            api_version: "noetl.io/v2".to_string(),
            kind: "Playbook".to_string(),
            metadata: Metadata {
                name: "loop_done_test".to_string(),
                path: Some("test/loop_done".to_string()),
                description: None,
                labels: None,
                extra: HashMap::new(),
            },
            workload: None,
            vars: None,
            keychain: None,
            workbook: None,
            workflow: vec![start, looped, validate, end],
        };

        let result = orchestrator
            .evaluate(
                &recorded(&events, &playbook),
                &playbook,
                Some("command.completed"),
            )
            .unwrap();

        // The loop.done-gated arc must dispatch `validate`...
        assert!(
            result.commands.iter().any(|c| c.step_name == "validate"),
            "expected `validate` to dispatch on loop.done; got commands: {:?}",
            result
                .commands
                .iter()
                .map(|c| c.step_name.clone())
                .collect::<Vec<_>>(),
        );
        // ...and `validate` must NOT be skipped.
        assert!(
            !result
                .events_to_emit
                .iter()
                .any(|e| e.event_type == "step.skipped"
                    && e.node_name.as_deref() == Some("validate")),
            "`validate` must not be skipped when the loop completes",
        );
    }

    #[test]
    fn test_step_loop_default_mode_is_sequential() {
        // #76: When no spec is provided, default LoopMode is
        // Sequential.  Verify that spec: None behaves like
        // sequential (dispatches only 1 command).
        let orchestrator = WorkflowOrchestrator::new();

        let start = make_step("start", Some("looped"));
        let mut looped = make_step("looped", Some("end"));
        looped.r#loop = Some(crate::playbook::Loop {
            in_expr: Some("{{ [1, 2] }}".to_string()),
            cursor: None,
            iterator: "x".to_string(),
            spec: None, // default = Sequential
        });
        let end = make_step("end", None);

        let events = vec![
            {
                let mut e = make_event("playbook_started", None);
                e.context = Some(serde_json::json!({
                    "workload": {},
                    "path": "test",
                    "version": "1"
                }));
                e
            },
            make_event("command.completed", Some("start")),
        ];

        let playbook = Playbook {
            api_version: "noetl.io/v2".to_string(),
            kind: "Playbook".to_string(),
            metadata: Metadata {
                name: "default_mode_test".to_string(),
                path: Some("test/default_mode".to_string()),
                description: None,
                labels: None,
                extra: HashMap::new(),
            },
            workload: None,
            vars: None,
            keychain: None,
            workbook: None,
            workflow: vec![start, looped, end],
        };

        let result = orchestrator
            .evaluate(&events, &playbook, Some("command.completed"))
            .unwrap();

        // Default mode = sequential → only 1 command.
        assert_eq!(
            result.commands.len(),
            1,
            "default mode should be sequential (1 command), got {}",
            result.commands.len()
        );
    }

    #[test]
    fn test_step_loop_empty_collection_short_circuits() {
        // Loop expression evaluates to []; orchestrator should
        // emit step.enter (iterations_expected=0) AND a synthetic
        // step.exit so transitions downstream still fire.  No
        // commands dispatched.
        let orchestrator = WorkflowOrchestrator::new();

        let start = make_step("start", Some("looped"));
        let mut looped = make_step("looped", Some("end"));
        looped.r#loop = Some(crate::playbook::Loop {
            in_expr: Some("{{ [] }}".to_string()),
            cursor: None,
            iterator: "x".to_string(),
            spec: None,
        });
        let end = make_step("end", None);

        let events = vec![
            {
                let mut e = make_event("playbook_started", None);
                e.context = Some(serde_json::json!({
                    "workload": {},
                    "path": "test",
                    "version": "1"
                }));
                e
            },
            make_event("command.completed", Some("start")),
        ];

        let playbook = Playbook {
            api_version: "noetl.io/v2".to_string(),
            kind: "Playbook".to_string(),
            metadata: Metadata {
                name: "loop_empty".to_string(),
                path: Some("test/loop_empty".to_string()),
                description: None,
                labels: None,
                extra: HashMap::new(),
            },
            workload: None,
            vars: None,
            keychain: None,
            workbook: None,
            workflow: vec![start, looped, end],
        };

        let result = orchestrator
            .evaluate(&events, &playbook, Some("command.completed"))
            .unwrap();
        assert!(
            result.commands.is_empty(),
            "empty collection should dispatch no commands"
        );
        let types: Vec<&str> = result
            .events_to_emit
            .iter()
            .map(|e| e.event_type.as_str())
            .collect();
        assert!(types.contains(&"step.enter"));
        assert!(types.contains(&"step.exit"));
    }

    #[test]
    fn test_step_loop_non_iterable_in_fails_loudly() {
        // noetl/ai-meta#123: a loop whose `in:` renders to a NON-iterable
        // (here `{{ workload.batch_slots }}` with `batch_slots` absent →
        // undefined → renders empty → null) must return a deterministic Err
        // naming the step + expression — NOT silently produce zero iterations
        // (commands=0) and leave the execution wedged in RUNNING.  The server
        // boundary turns this Err into a terminal `playbook.failed`.
        //
        // Contrast with `test_step_loop_empty_collection_short_circuits`: an
        // *empty* iterable (`[]`) is legitimate and short-circuits to `next`;
        // a *non-iterable* expression is the bug this guards against.
        let orchestrator = WorkflowOrchestrator::new();

        let start = make_step("start", Some("process"));
        let mut process = make_step("process", Some("end"));
        process.r#loop = Some(crate::playbook::Loop {
            in_expr: Some("{{ workload.batch_slots }}".to_string()),
            cursor: None,
            iterator: "slot".to_string(),
            spec: None,
        });
        let end = make_step("end", None);

        let events = vec![
            {
                let mut e = make_event("playbook_started", None);
                // `workload` present but WITHOUT `batch_slots` — the repro shape.
                e.context = Some(serde_json::json!({
                    "workload": { "other_key": 1 },
                    "path": "test",
                    "version": "1"
                }));
                e
            },
            make_event("command.completed", Some("start")),
        ];

        let playbook = Playbook {
            api_version: "noetl.io/v2".to_string(),
            kind: "Playbook".to_string(),
            metadata: Metadata {
                name: "loop_non_iterable".to_string(),
                path: Some("test/loop_non_iterable".to_string()),
                description: None,
                labels: None,
                extra: HashMap::new(),
            },
            workload: None,
            vars: None,
            keychain: None,
            workbook: None,
            workflow: vec![start, process, end],
        };

        let result = orchestrator.evaluate(&events, &playbook, Some("command.completed"));
        let err = result.expect_err(
            "a non-iterable loop `in:` must return Err, not Ok(commands=0) — the silent wedge",
        );
        let msg = err.to_string();
        assert!(
            msg.contains("did not evaluate to an iterable"),
            "error should explain the non-iterable loop, got: {msg}"
        );
        assert!(
            msg.contains("process"),
            "error should name the offending loop step, got: {msg}"
        );
        assert!(
            msg.contains("workload.batch_slots"),
            "error should carry the rendered expression, got: {msg}"
        );
    }

    /// Helper: build a step with a Router-style `next` that has
    /// multiple unconditional arcs (parallel fan-out) in inclusive
    /// mode.
    fn make_step_with_parallel_next(name: &str, targets: &[&str]) -> Step {
        use crate::playbook::{NextArc, NextRouter, NextRouterSpec};
        let mut step = make_step(name, None);
        step.next = Some(NextSpec::Router(NextRouter {
            spec: Some(NextRouterSpec {
                mode: Some("inclusive".to_string()),
            }),
            arcs: targets
                .iter()
                .map(|t| NextArc {
                    step: t.to_string(),
                    when: None,
                    set_vars: None,
                })
                .collect(),
        }));
        step
    }

    #[test]
    fn test_67_exclusive_routing_emits_step_skipped_for_unmatched_siblings() {
        // noetl/ai-meta#67: under `mode: exclusive` routing, only
        // one arc fires; the untaken sibling arcs' targets never
        // run.  Pre-fix the orchestrator silently dropped those
        // siblings (the R4 fan-in barrier then waited for them
        // forever on any downstream merge point that joined on
        // both branches — deadlock).
        //
        // This test pins the fix: after start.command.completed,
        // the orchestrator emits `step.skipped` for the untaken
        // sibling (`process_low`) in the SAME orchestrator pass.
        // The downstream merge target (`summarize`) — declared with
        // two upstreams in the static planner — now dispatches in
        // the same pass because the barrier check treats
        // in-pass step.skipped as terminal.
        //
        // Reproduces the comprehensive_test.yaml shape: summarize's
        // `input:` block has a Jinja conditional `{{ A if A else B.x }}`
        // referencing the untaken sibling — that's the surface
        // symptom, but the underlying bug was the missing
        // step.skipped, not the template render.
        let orchestrator = WorkflowOrchestrator::new();

        // start → process_high (mode: exclusive; only the start
        // event sets up the routing). process_high → summarize.
        let start = {
            let mut s = make_step("start", None);
            s.next = Some(NextSpec::Router(crate::playbook::NextRouter {
                spec: Some(crate::playbook::NextRouterSpec {
                    mode: Some("exclusive".to_string()),
                }),
                arcs: vec![
                    crate::playbook::NextArc {
                        step: "process_high".to_string(),
                        when: Some("{{ start.random_value > 10 }}".to_string()),
                        set_vars: None,
                    },
                    crate::playbook::NextArc {
                        step: "process_low".to_string(),
                        when: Some("{{ start.random_value <= 10 }}".to_string()),
                        set_vars: None,
                    },
                ],
            }));
            s
        };
        let process_high = make_step("process_high", Some("summarize"));
        let process_low = make_step("process_low", Some("summarize"));
        // summarize's tool has `args` with a Jinja conditional that
        // references the untaken sibling step.  Mirrors the
        // comprehensive_test fixture.
        let summarize = {
            let mut s = make_step("summarize", Some("end"));
            s.tool = ToolDefinition::Single(Box::new(ToolSpec {
                kind: ToolKind::Python,
                eval: None,
                auth: None,
                libs: None,
                args: Some(serde_json::json!({
                    "category": "{{ process_high.category if process_high else process_low.category }}",
                    "final_value": "{{ process_high.processed if process_high else process_low.processed }}"
                })),
                code: Some("result = {\"category\": category}".to_string()),
                url: None,
                method: None,
                query: None,
                command: None,
                connection: None,
                params: None,
                headers: None,
                output_select: None,
                extra: HashMap::new(),
            }));
            s
        };
        let end = make_step("end", None);

        // Events: playbook started, start completed (random_value=15
        // surfaces process_high), process_high completed.
        let events = vec![
            {
                let mut e = make_event("playbook_started", None);
                e.context = Some(serde_json::json!({
                    "workload": {"threshold": 10},
                    "path": "test",
                    "version": "1"
                }));
                e
            },
            {
                let mut e = make_event("call.done", Some("start"));
                e.result = Some(serde_json::json!({
                    "status": "COMPLETED",
                    "context": {
                        "result": {
                            "status": "success",
                            "context": {
                                "data": {
                                    "random_value": 15,
                                    "status": "initialized"
                                }
                            }
                        }
                    }
                }));
                e
            },
            make_event("command.completed", Some("start")),
            {
                let mut e = make_event("call.done", Some("process_high"));
                e.result = Some(serde_json::json!({
                    "status": "COMPLETED",
                    "context": {
                        "result": {
                            "status": "success",
                            "context": {
                                "data": {
                                    "category": "high",
                                    "original": 15,
                                    "processed": 30,
                                    "status": "high_processed"
                                }
                            }
                        }
                    }
                }));
                e
            },
            make_event("command.completed", Some("process_high")),
        ];

        let playbook = Playbook {
            api_version: "noetl.io/v2".to_string(),
            kind: "Playbook".to_string(),
            metadata: Metadata {
                name: "comprehensive_repro".to_string(),
                path: Some("test/comprehensive_repro".to_string()),
                description: None,
                labels: None,
                extra: HashMap::new(),
            },
            workload: None,
            vars: None,
            keychain: None,
            workbook: None,
            workflow: vec![start, process_high, process_low, summarize, end],
        };

        // Triggered by process_high.command.completed.  Expected
        // after the #67 fix:
        // - exactly 1 command for `summarize`
        // - 1 step.skipped event for `process_low` (the untaken
        //   exclusive sibling)
        // - 1 step.enter event for `summarize`
        // - !should_complete (summarize hasn't run yet)
        let result = orchestrator
            .evaluate(
                &recorded(&events, &playbook),
                &playbook,
                Some("command.completed"),
            )
            .expect("evaluate should succeed after #67 fix");

        let commands: Vec<&str> = result
            .commands
            .iter()
            .map(|c| c.step_name.as_str())
            .collect();
        let skipped: Vec<&str> = result
            .events_to_emit
            .iter()
            .filter(|e| e.event_type == "step.skipped")
            .filter_map(|e| e.node_name.as_deref())
            .collect();
        let entered: Vec<&str> = result
            .events_to_emit
            .iter()
            .filter(|e| e.event_type == "step.enter")
            .filter_map(|e| e.node_name.as_deref())
            .collect();

        assert_eq!(
            commands,
            vec!["summarize"],
            "expected 1 command for summarize, got {:?}",
            commands
        );
        assert_eq!(
            skipped,
            vec!["process_low"],
            "expected step.skipped for process_low (the untaken exclusive sibling), got {:?}",
            skipped
        );
        assert!(
            entered.contains(&"summarize"),
            "expected step.enter for summarize, got entries: {:?}",
            entered
        );
        assert!(
            !result.should_complete,
            "summarize is queued but not yet completed — must not should_complete"
        );
    }

    #[test]
    fn test_parallel_branches_dispatch_both_in_one_pass() {
        // start → [branch_a, branch_b] (mode: inclusive)
        // After start completes, orchestrator should emit 2 commands
        // (one per branch) and 2 step.enter events; no step.skipped.
        let orchestrator = WorkflowOrchestrator::new();

        let start = make_step_with_parallel_next("start", &["branch_a", "branch_b"]);
        let branch_a = make_step("branch_a", Some("end"));
        let branch_b = make_step("branch_b", Some("end"));
        let end = make_step("end", None);

        let events = vec![
            {
                let mut e = make_event("playbook_started", None);
                e.context = Some(serde_json::json!({
                    "workload": {},
                    "path": "test",
                    "version": "1"
                }));
                e
            },
            make_event("command.completed", Some("start")),
        ];

        let playbook = Playbook {
            api_version: "noetl.io/v2".to_string(),
            kind: "Playbook".to_string(),
            metadata: Metadata {
                name: "parallel_test".to_string(),
                path: Some("test/parallel".to_string()),
                description: None,
                labels: None,
                extra: HashMap::new(),
            },
            workload: None,
            vars: None,
            keychain: None,
            workbook: None,
            workflow: vec![start, branch_a, branch_b, end],
        };

        let result = orchestrator
            .evaluate(&events, &playbook, Some("command.completed"))
            .unwrap();

        // Both parallel branches must dispatch in the same pass.
        assert_eq!(
            result.commands.len(),
            2,
            "expected 2 parallel commands, got {}",
            result.commands.len()
        );
        let dispatched: Vec<String> = result
            .commands
            .iter()
            .map(|c| c.step_name.clone())
            .collect();
        assert!(dispatched.contains(&"branch_a".to_string()));
        assert!(dispatched.contains(&"branch_b".to_string()));

        // One step.enter event per branch.
        let enters: Vec<&str> = result
            .events_to_emit
            .iter()
            .filter(|e| e.event_type == "step.enter")
            .filter_map(|e| e.node_name.as_deref())
            .collect();
        assert_eq!(enters.len(), 2);
        assert!(enters.contains(&"branch_a"));
        assert!(enters.contains(&"branch_b"));

        // Workflow is NOT yet complete — both branches still need to
        // run before `end` can finalise.
        assert!(!result.should_complete);
    }

    #[test]
    fn test_parallel_one_branch_done_defers_completion() {
        // start → [branch_a, branch_b]; branch_a is completed but
        // branch_b is still entered (running).  Orchestrator's
        // evaluate should NOT mark the workflow done just because
        // branch_a transitioned to `end`.
        let orchestrator = WorkflowOrchestrator::new();

        let start = make_step_with_parallel_next("start", &["branch_a", "branch_b"]);
        let branch_a = make_step("branch_a", Some("end"));
        let branch_b = make_step("branch_b", Some("end"));
        let end = make_step("end", None);

        let events = vec![
            {
                let mut e = make_event("playbook_started", None);
                e.context = Some(serde_json::json!({
                    "workload": {}, "path": "test", "version": "1"
                }));
                e
            },
            make_event("command.completed", Some("start")),
            // branch_b is "entered" but not yet completed (state
            // transitions: Entered → CommandIssued via subsequent
            // events that we don't include here).
            make_event("step.enter", Some("branch_b")),
            make_event("command.issued", Some("branch_b")),
            // branch_a completed.
            make_event("step.enter", Some("branch_a")),
            make_event("command.completed", Some("branch_a")),
        ];

        let playbook = Playbook {
            api_version: "noetl.io/v2".to_string(),
            kind: "Playbook".to_string(),
            metadata: Metadata {
                name: "parallel_defer".to_string(),
                path: Some("test/parallel_defer".to_string()),
                description: None,
                labels: None,
                extra: HashMap::new(),
            },
            workload: None,
            vars: None,
            keychain: None,
            workbook: None,
            workflow: vec![start, branch_a, branch_b, end],
        };

        let result = orchestrator
            .evaluate(
                &recorded(&events, &playbook),
                &playbook,
                Some("command.completed"),
            )
            .unwrap();

        // branch_a hit `end` but branch_b still pending — workflow
        // should NOT be marked complete.
        assert!(
            !result.should_complete,
            "workflow must not complete while branch_b is still running"
        );
    }

    #[test]
    fn test_parallel_all_branches_done_dispatches_end_once() {
        // Both branches completed and both routed to `end`.  With
        // the noetl/ai-meta#54 fix, `end` is now a real dispatchable
        // step (not a pure terminal sentinel) — the orchestrator
        // queues a single command for it, and same-pass dedup
        // prevents the second branch's arc from double-dispatching.
        // Completion happens later, on `end`'s own command.completed.
        let orchestrator = WorkflowOrchestrator::new();

        let start = make_step_with_parallel_next("start", &["branch_a", "branch_b"]);
        let branch_a = make_step("branch_a", Some("end"));
        let branch_b = make_step("branch_b", Some("end"));
        let end = make_step("end", None);

        let events = vec![
            {
                let mut e = make_event("playbook_started", None);
                e.context = Some(serde_json::json!({
                    "workload": {}, "path": "test", "version": "1"
                }));
                e
            },
            make_event("command.completed", Some("start")),
            make_event("step.enter", Some("branch_a")),
            make_event("command.completed", Some("branch_a")),
            make_event("step.enter", Some("branch_b")),
            make_event("command.completed", Some("branch_b")),
        ];

        let playbook = Playbook {
            api_version: "noetl.io/v2".to_string(),
            kind: "Playbook".to_string(),
            metadata: Metadata {
                name: "parallel_done".to_string(),
                path: Some("test/parallel_done".to_string()),
                description: None,
                labels: None,
                extra: HashMap::new(),
            },
            workload: None,
            vars: None,
            keychain: None,
            workbook: None,
            workflow: vec![start, branch_a, branch_b, end],
        };

        let result = orchestrator
            .evaluate(
                &recorded(&events, &playbook),
                &playbook,
                Some("command.completed"),
            )
            .unwrap();

        assert_eq!(
            result.commands.len(),
            1,
            "end step must be dispatched exactly once, not duplicated by sibling arcs"
        );
        assert!(
            !result.should_complete,
            "should not complete until end's own command.completed lands"
        );
    }

    #[test]
    fn test_parallel_all_branches_plus_end_completed_finalises() {
        // Follow-on round: once `end`'s own command.completed is in
        // the event log, check_completion fires and the workflow
        // terminates with status COMPLETED.
        let orchestrator = WorkflowOrchestrator::new();

        let start = make_step_with_parallel_next("start", &["branch_a", "branch_b"]);
        let branch_a = make_step("branch_a", Some("end"));
        let branch_b = make_step("branch_b", Some("end"));
        let end = make_step("end", None);

        let events = vec![
            {
                let mut e = make_event("playbook_started", None);
                e.context = Some(serde_json::json!({
                    "workload": {}, "path": "test", "version": "1"
                }));
                e
            },
            make_event("command.completed", Some("start")),
            make_event("step.enter", Some("branch_a")),
            make_event("command.completed", Some("branch_a")),
            make_event("step.enter", Some("branch_b")),
            make_event("command.completed", Some("branch_b")),
            make_event("step.enter", Some("end")),
            make_event("command.completed", Some("end")),
        ];

        let playbook = Playbook {
            api_version: "noetl.io/v2".to_string(),
            kind: "Playbook".to_string(),
            metadata: Metadata {
                name: "parallel_done_end".to_string(),
                path: Some("test/parallel_done_end".to_string()),
                description: None,
                labels: None,
                extra: HashMap::new(),
            },
            workload: None,
            vars: None,
            keychain: None,
            workbook: None,
            workflow: vec![start, branch_a, branch_b, end],
        };

        let result = orchestrator
            .evaluate(
                &recorded(&events, &playbook),
                &playbook,
                Some("command.completed"),
            )
            .unwrap();

        assert!(
            result.should_complete,
            "all branches done + end's own command.completed ⇒ COMPLETED"
        );
        assert_eq!(
            result.completion_status.as_ref().map(|c| c.status.as_str()),
            Some("COMPLETED")
        );
    }

    #[test]
    fn test_orchestration_result_serialization() {
        let result = OrchestrationResult {
            state: ExecutionState::InProgress,
            commands: vec![],
            should_complete: false,
            completion_status: None,
            events_to_emit: vec![],
            input: None,
            waits_for: None,
        };

        let json = serde_json::to_string(&result).unwrap();
        assert!(json.contains("in_progress"));
    }

    // ============================================================
    // R4 fan-in / reduce barrier tests (noetl/server#142).
    //
    // Topology under test:
    //
    //     start
    //       ├── branch_a ─┐
    //       └── branch_b ─┴── reduce → end
    //
    // `reduce` has TWO incoming arcs (branch_a, branch_b).  The
    // orchestrator must defer its dispatch until BOTH branches
    // finish.
    // ============================================================

    /// Build the fanout_reduce topology used across the R4 tests.
    /// Mirrors `tests/fixtures/playbooks/fanout_reduce/fanout_reduce_phase6.yaml`
    /// in `repos/noetl`.
    fn make_fanout_reduce_workflow() -> Vec<Step> {
        let start = make_step_with_parallel_next("start", &["branch_a", "branch_b"]);
        let branch_a = make_step("branch_a", Some("reduce"));
        let branch_b = make_step("branch_b", Some("reduce"));
        let reduce = make_step("reduce", Some("end"));
        let end = make_step("end", None);
        vec![start, branch_a, branch_b, reduce, end]
    }

    fn fanout_reduce_playbook(workflow: Vec<Step>) -> Playbook {
        Playbook {
            api_version: "noetl.io/v2".to_string(),
            kind: "Playbook".to_string(),
            metadata: Metadata {
                name: "fanout_reduce_test".to_string(),
                path: Some("test/fanout_reduce".to_string()),
                description: None,
                labels: None,
                extra: HashMap::new(),
            },
            workload: None,
            vars: None,
            keychain: None,
            workbook: None,
            workflow,
        }
    }

    #[test]
    fn test_reduce_step_defers_when_one_upstream_still_running() {
        // start fans out to branch_a + branch_b; both target `reduce`.
        // Events show branch_a COMPLETED, branch_b only ENTERED
        // (still running).  Expected: orchestrator does NOT dispatch
        // `reduce` — the second upstream hasn't finished.
        let orchestrator = WorkflowOrchestrator::new();
        let workflow = make_fanout_reduce_workflow();

        let events = vec![
            {
                let mut e = make_event("playbook_started", None);
                e.context = Some(serde_json::json!({
                    "workload": {},
                    "path": "test/fanout_reduce",
                    "version": "1"
                }));
                e
            },
            // start was the previous round; both branches have been
            // dispatched.
            make_event("step.enter", Some("start")),
            make_event("command.completed", Some("start")),
            make_event("step.enter", Some("branch_a")),
            make_event("step.enter", Some("branch_b")),
            // branch_a finishes; branch_b is still running.
            make_event("command.completed", Some("branch_a")),
        ];

        let playbook = fanout_reduce_playbook(workflow);
        let result = orchestrator
            .evaluate(
                &recorded(&events, &playbook),
                &playbook,
                Some("command.completed"),
            )
            .unwrap();

        // The orchestrator must NOT have dispatched `reduce` yet —
        // branch_b is still in-flight.
        let dispatched: Vec<String> = result
            .commands
            .iter()
            .map(|c| c.step_name.clone())
            .collect();
        assert!(
            !dispatched.contains(&"reduce".to_string()),
            "reduce should not dispatch while branch_b is still running; got commands: {:?}",
            dispatched,
        );
        assert!(!result.should_complete);
    }

    #[test]
    fn test_reduce_step_dispatches_after_all_upstreams_complete() {
        // Same topology; events now show BOTH branches completed.
        // Expected: orchestrator dispatches `reduce` exactly once.
        let orchestrator = WorkflowOrchestrator::new();
        let workflow = make_fanout_reduce_workflow();

        let events = vec![
            {
                let mut e = make_event("playbook_started", None);
                e.context = Some(serde_json::json!({
                    "workload": {},
                    "path": "test/fanout_reduce",
                    "version": "1"
                }));
                e
            },
            make_event("step.enter", Some("start")),
            make_event("command.completed", Some("start")),
            make_event("step.enter", Some("branch_a")),
            make_event("step.enter", Some("branch_b")),
            make_event("command.completed", Some("branch_a")),
            // branch_b finishes last; this is the trigger event.
            make_event("command.completed", Some("branch_b")),
        ];

        let playbook = fanout_reduce_playbook(workflow);
        let result = orchestrator
            .evaluate(
                &recorded(&events, &playbook),
                &playbook,
                Some("command.completed"),
            )
            .unwrap();

        // Both branches done → `reduce` dispatches exactly once.
        let reduce_dispatches: usize = result
            .commands
            .iter()
            .filter(|c| c.step_name == "reduce")
            .count();
        assert_eq!(
            reduce_dispatches, 1,
            "expected reduce to dispatch exactly once after both upstreams done; got commands: {:?}",
            result.commands.iter().map(|c| c.step_name.clone()).collect::<Vec<_>>(),
        );
    }

    /// Phase D R4 slice 2 (noetl/server#144) flipped this from
    /// `#[ignore]` to active by adding the `step.skipped` arm to
    /// `state::apply_event`.  The barrier check already treated
    /// Skipped as terminal via `is_step_done` (state.rs:540); the
    /// missing piece was the apply_event mapping that records the
    /// skipped step into `state.steps` with `StepState::Skipped`.
    #[test]
    fn test_reduce_step_treats_skipped_upstream_as_done() {
        // Same topology but branch_b is SKIPPED (the step.when
        // guard-false path emits `step.skipped`, which apply_event
        // marks as terminal `StepState::Skipped`).  branch_a
        // COMPLETED.  Expected: `reduce` dispatches — `is_step_done`
        // already treats Skipped as terminal, so the barrier check
        // should clear and dispatch should proceed.
        let orchestrator = WorkflowOrchestrator::new();
        let workflow = make_fanout_reduce_workflow();

        let events = vec![
            {
                let mut e = make_event("playbook_started", None);
                e.context = Some(serde_json::json!({
                    "workload": {},
                    "path": "test/fanout_reduce",
                    "version": "1"
                }));
                e
            },
            make_event("step.enter", Some("start")),
            make_event("command.completed", Some("start")),
            make_event("step.enter", Some("branch_a")),
            // branch_b never enters — it's skipped via a step.skipped
            // event instead (the canonical when-guard-false path).
            {
                let mut e = make_event("step.skipped", Some("branch_b"));
                e.status = "SKIPPED".to_string();
                e
            },
            // branch_a finishes; trigger event for the orchestrator.
            make_event("command.completed", Some("branch_a")),
        ];

        let playbook = fanout_reduce_playbook(workflow);
        let result = orchestrator
            .evaluate(
                &recorded(&events, &playbook),
                &playbook,
                Some("command.completed"),
            )
            .unwrap();

        let reduce_dispatches: usize = result
            .commands
            .iter()
            .filter(|c| c.step_name == "reduce")
            .count();
        assert_eq!(
            reduce_dispatches, 1,
            "expected reduce to dispatch once after branch_a Completed + branch_b Skipped; got commands: {:?}",
            result.commands.iter().map(|c| c.step_name.clone()).collect::<Vec<_>>(),
        );
    }

    #[test]
    fn test_open_loop_back_edge_does_not_block_dispatch() {
        // noetl/ai-meta#120 regression: an OPEN / asymmetric loop join.
        //
        //   start -> setup_facility_work -> process_batches -> end
        //   load_next_facility -> setup_facility_work   (back-edge)
        //
        // `setup_facility_work` is the target of TWO static arcs:
        // `start` (taken) and `load_next_facility` (the per-facility
        // cursor loop's back-edge).  Unlike the CLOSED pagination loop
        // above, the forward return path is ABSENT — `setup_facility_work`
        // does NOT forward-reach `load_next_facility` (the loop is
        // bypassed by the action-batch refactor).  So in the static graph the
        // arc looks exactly like a genuine fan-in.
        //
        // The runtime barrier must NOT treat `load_next_facility` as a
        // pending dependency, because it never runs on the taken path —
        // it is not done, not skipped, not in-flight, and not reachable
        // from any live step (`start` does not forward-reach it).  Pre-fix
        // the barrier deferred forever -> `commands=0`.  This asserts
        // `setup_facility_work` IS dispatched after `start` completes.
        let orchestrator = WorkflowOrchestrator::new();

        let start = make_step("start", Some("setup_facility_work"));
        let setup = make_step("setup_facility_work", Some("process_batches"));
        let process = make_step("process_batches", Some("end"));
        // The severed back-edge source: declares `next -> setup` but is
        // never entered on the taken path (no inbound forward arc).
        let load_next_facility = make_step("load_next_facility", Some("setup_facility_work"));
        let end = make_step("end", None);
        let workflow = vec![start, setup, process, load_next_facility, end];

        let playbook = Playbook {
            api_version: "noetl.io/v2".to_string(),
            kind: "Playbook".to_string(),
            metadata: Metadata {
                name: "open_loop_test".to_string(),
                path: Some("test/open_loop".to_string()),
                description: None,
                labels: None,
                extra: HashMap::new(),
            },
            workload: None,
            vars: None,
            keychain: None,
            workbook: None,
            workflow,
        };

        let events = vec![
            {
                let mut e = make_event("playbook_started", None);
                e.context = Some(serde_json::json!({
                    "workload": {},
                    "path": "test/open_loop",
                    "version": "1"
                }));
                e
            },
            make_event("step.enter", Some("start")),
            // start completes; load_next_facility never entered.
            make_event("command.completed", Some("start")),
        ];

        let result = orchestrator
            .evaluate(&events, &playbook, Some("command.completed"))
            .unwrap();

        let dispatched: Vec<String> = result
            .commands
            .iter()
            .map(|c| c.step_name.clone())
            .collect();
        assert!(
            dispatched.contains(&"setup_facility_work".to_string()),
            "setup_facility_work must dispatch despite the open back-edge from \
             load_next_facility (which never runs); got commands: {:?}",
            dispatched,
        );
    }

    #[test]
    fn test_orchestrator_dispatches_with_arc_set_mutations_applied() {
        // Integration-level pin: an arc with `set: { ctx.x: 42 }` must
        // result in the downstream step's command context carrying
        // `x = 42` (scope-stripped bare key, literal value — no
        // rendering needed for a constant).
        //
        // Topology: start → use_vars (via Router arc with set: { ctx.x: 42 }).
        // After start.command.completed the orchestrator evaluates the arc,
        // applies the mutation, and builds the command for use_vars.
        // We inspect the command's context (tool_config.args) for the key.
        use crate::playbook::{
            NextArc, NextRouter, NextRouterSpec, ToolDefinition, ToolKind, ToolSpec,
        };

        let orchestrator = WorkflowOrchestrator::new();

        let start = {
            let mut s = make_step("start", None);
            s.next = Some(NextSpec::Router(NextRouter {
                spec: Some(NextRouterSpec {
                    mode: Some("exclusive".to_string()),
                }),
                arcs: vec![NextArc {
                    step: "use_vars".to_string(),
                    when: None,
                    set_vars: Some(
                        [("ctx.x".to_string(), serde_json::json!(42))]
                            .into_iter()
                            .collect(),
                    ),
                }],
            }));
            s
        };

        // use_vars step reads x from its input template.
        let use_vars = {
            let mut s = make_step("use_vars", Some("end"));
            s.tool = ToolDefinition::Single(Box::new(ToolSpec {
                kind: ToolKind::Python,
                eval: None,
                auth: None,
                libs: None,
                args: Some({
                    let mut m = serde_json::Map::new();
                    // Template that should resolve to 42 via ctx.x → x.
                    m.insert("the_value".to_string(), serde_json::json!("{{ x }}"));
                    serde_json::Value::Object(m)
                }),
                code: Some("result = {}".to_string()),
                url: None,
                method: None,
                query: None,
                command: None,
                connection: None,
                params: None,
                headers: None,
                output_select: None,
                extra: HashMap::new(),
            }));
            s
        };

        let playbook = Playbook {
            api_version: "noetl.io/v2".to_string(),
            kind: "Playbook".to_string(),
            metadata: crate::playbook::Metadata {
                name: "arc_set_test".to_string(),
                path: None,
                description: None,
                labels: None,
                extra: HashMap::new(),
            },
            workload: None,
            vars: None,
            keychain: None,
            workbook: None,
            workflow: vec![start, use_vars],
        };

        let events = vec![
            {
                let mut e = make_event("playbook_started", None);
                e.context = Some(serde_json::json!({
                    "workload": {}, "path": "test", "version": "1"
                }));
                e
            },
            make_event("command.completed", Some("start")),
        ];

        let result = orchestrator
            .evaluate(&events, &playbook, Some("command.completed"))
            .expect("orchestrator must not error");

        assert!(
            !result.commands.is_empty(),
            "expected a command for use_vars"
        );
        // The command for use_vars should carry x=42 in its context
        // (the rendered `{{ x }}` → 42).
        let cmd = &result.commands[0];
        let ctx = cmd
            .context
            .as_ref()
            .expect("command context must be populated");
        // `ctx.x` mutation strips to bare key `x`; the command builder
        // renders the step's `input.the_value: {{ x }}` against that.
        // Verify the raw context passed to build_command contains `x`.
        assert_eq!(
            ctx.get("x"),
            Some(&serde_json::json!(42)),
            "arc set: ctx.x = 42 must appear as bare key x in command context; ctx = {:?}",
            ctx
        );
    }

    /// Regression test: `{{ ctx.X }}` must resolve inside a `loop.in`
    /// expression (not just in tool templates).  Before the
    /// `with_ctx_shims` fix the orchestrator passed raw context (no
    /// `ctx` namespace) to `evaluate_loop`, so the loop errored with
    /// "Loop expression did not evaluate to an iterable".
    #[test]
    fn test_loop_in_resolves_ctx_namespace() {
        use crate::playbook::{
            Loop, NextArc, NextRouter, NextRouterSpec, ToolDefinition, ToolKind, ToolSpec,
        };

        let orchestrator = WorkflowOrchestrator::new();

        // Step 1: `setup` — produces `items: [1,2,3]` in its result.
        let setup = make_step("start", None);

        // Arc from start → loop_step with `set: { ctx.items: "{{ start.items }}" }`.
        // Then loop_step has `loop: { in: "{{ ctx.items }}", iterator: item }`.
        let mut setup_with_arc = setup;
        setup_with_arc.next = Some(NextSpec::Router(NextRouter {
            spec: Some(NextRouterSpec {
                mode: Some("exclusive".to_string()),
            }),
            arcs: vec![NextArc {
                step: "loop_step".to_string(),
                when: None,
                set_vars: Some(
                    [(
                        "ctx.items".to_string(),
                        serde_json::json!("{{ start.items }}"),
                    )]
                    .into_iter()
                    .collect(),
                ),
            }],
        }));

        let mut loop_step = make_step("loop_step", Some("end"));
        loop_step.r#loop = Some(Loop {
            in_expr: Some("{{ ctx.items }}".to_string()),
            cursor: None,
            iterator: "item".to_string(),
            spec: None,
        });
        loop_step.tool = ToolDefinition::Single(Box::new(ToolSpec {
            kind: ToolKind::Python,
            eval: None,
            auth: None,
            libs: None,
            args: None,
            code: Some("result = {}".to_string()),
            url: None,
            method: None,
            query: None,
            command: None,
            connection: None,
            params: None,
            headers: None,
            output_select: None,
            extra: HashMap::new(),
        }));

        let playbook = Playbook {
            api_version: "noetl.io/v2".to_string(),
            kind: "Playbook".to_string(),
            metadata: crate::playbook::Metadata {
                name: "ctx_loop_test".to_string(),
                path: None,
                description: None,
                labels: None,
                extra: HashMap::new(),
            },
            workload: None,
            vars: None,
            keychain: None,
            workbook: None,
            workflow: vec![setup_with_arc, loop_step],
        };

        // Simulate: playbook_started → setup completes with result { items: [1,2,3] }
        let events = vec![
            {
                let mut e = make_event("playbook_started", None);
                e.context = Some(serde_json::json!({
                    "workload": {}, "path": "test", "version": "1"
                }));
                e
            },
            {
                let mut e = make_event("command.completed", Some("start"));
                e.result = Some(serde_json::json!({ "items": [1, 2, 3] }));
                e
            },
        ];

        let result = orchestrator
            .evaluate(&events, &playbook, Some("command.completed"))
            .expect("orchestrator must not error — ctx.items must resolve in loop.in");

        // The orchestrator should have produced iteration commands for the
        // loop_step.  Default mode is sequential, so only iteration 0
        // dispatches, but step.enter + at least one command must appear.
        assert!(
            !result.commands.is_empty(),
            "expected at least one iteration command for loop_step; got none — \
             ctx.items did not resolve in the loop expression"
        );

        // Verify the iterator metadata
        let cmd = &result.commands[0];
        let iter = cmd
            .iterator
            .as_ref()
            .expect("command must carry iterator metadata");
        assert_eq!(iter.item_var, "item");
        assert_eq!(iter.total, 3);
        assert_eq!(iter.index, 0);
        assert_eq!(iter.item, serde_json::json!(1));
    }

    // ----- noetl/ai-meta#85: workflow-arc loop re-entry -----

    /// Build the canonical pagination loop:
    ///   start -> fetch_page -> check_pagination
    ///   check_pagination -> fetch_page (when has_more) | validate_results (else)
    ///   validate_results -> end
    fn make_pagination_workflow() -> Vec<Step> {
        use crate::playbook::{NextArc, NextRouter, NextRouterSpec};
        let start = make_step("start", Some("fetch_page"));
        let fetch_page = make_step("fetch_page", Some("check_pagination"));
        let check_pagination = {
            let mut s = make_step("check_pagination", None);
            s.next = Some(NextSpec::Router(NextRouter {
                spec: Some(NextRouterSpec {
                    mode: Some("exclusive".to_string()),
                }),
                arcs: vec![
                    NextArc {
                        step: "fetch_page".to_string(),
                        when: Some("{{ ctx.has_more == true }}".to_string()),
                        set_vars: None,
                    },
                    NextArc {
                        step: "validate_results".to_string(),
                        when: Some("{{ ctx.has_more != true }}".to_string()),
                        set_vars: None,
                    },
                ],
            }));
            s
        };
        let validate_results = make_step("validate_results", Some("end"));
        let end = make_step("end", None);
        vec![start, fetch_page, check_pagination, validate_results, end]
    }

    fn make_pagination_playbook() -> Playbook {
        Playbook {
            api_version: "noetl.io/v2".to_string(),
            kind: "Playbook".to_string(),
            metadata: Metadata {
                name: "pagination".to_string(),
                path: Some("test/pagination".to_string()),
                description: None,
                labels: None,
                extra: HashMap::new(),
            },
            workload: None,
            vars: None,
            keychain: None,
            workbook: None,
            workflow: make_pagination_workflow(),
        }
    }

    #[test]
    fn test_loop_back_arc_reenters_completed_step() {
        // The core #85 regression: when check_pagination completes
        // with has_more == true, its matched back-edge to the already-
        // Completed fetch_page must RE-ENTER fetch_page (re-dispatch the
        // head) rather than be suppressed by the is_step_done guard.
        let orchestrator = WorkflowOrchestrator::new();

        let t0 = DateTime::from_timestamp(0, 0).unwrap();
        let mut started = make_event("playbook_started", None);
        started.context = Some(serde_json::json!({
            "workload": { "has_more": true },
            "path": "test/pagination",
            "version": "1",
        }));
        started.timestamp = t0;

        let mut fetch_done = make_event("command.completed", Some("fetch_page"));
        fetch_done.timestamp = t0 + chrono::Duration::seconds(1);
        fetch_done.result = Some(serde_json::json!({"page": 1}));

        let mut check_done = make_event("command.completed", Some("check_pagination"));
        check_done.timestamp = t0 + chrono::Duration::seconds(2);
        check_done.result = Some(serde_json::json!({"has_more": true}));

        let events = vec![started, fetch_done, check_done];
        let playbook = make_pagination_playbook();

        let result = orchestrator
            .evaluate(
                &recorded(&events, &playbook),
                &playbook,
                Some("command.completed"),
            )
            .unwrap();

        // fetch_page is re-dispatched exactly once.
        assert_eq!(
            result.commands.len(),
            1,
            "expected exactly one re-dispatch command; got {:?}",
            result
                .commands
                .iter()
                .map(|c| &c.step_name)
                .collect::<Vec<_>>(),
        );
        assert_eq!(result.commands[0].step_name, "fetch_page");

        // No state is reset — re-entry is a plain re-dispatch.  The loop
        // head gets a fresh step.enter (which, paired with the command's
        // command.issued, re-activates it on the next reconstruction).
        assert!(result
            .events_to_emit
            .iter()
            .any(|e| e.event_type == "step.enter" && e.node_name.as_deref() == Some("fetch_page")));

        // The exit branch must NOT be skipped while the loop iterates —
        // otherwise the final iteration's exit dispatch is suppressed.
        assert!(
            !result
                .events_to_emit
                .iter()
                .any(|e| e.event_type == "step.skipped"
                    && e.node_name.as_deref() == Some("validate_results")),
            "validate_results must stay Pending during looping iterations",
        );

        assert!(!result.should_complete);
    }

    #[test]
    fn test_exit_branch_not_skipped_on_loop_body_completion_pass() {
        // noetl/ai-meta#85: regression for the loop-exit hang.  On the
        // pass triggered by the loop BODY completing (`fetch_page`
        // newer than `check_pagination`), `check_pagination` is not the
        // most-recent completion, so the recency-based branch-point set
        // misses it.  Without the structural-branch-point guard, pass 1
        // emits `step.skipped` for `check_pagination`'s unmatched exit
        // arc (`validate_results`), making it terminal — and the final
        // iteration's exit dispatch is then suppressed by the
        // `is_step_done` guard, hanging the loop at exit.  The exit
        // branch must stay Pending here.
        let orchestrator = WorkflowOrchestrator::new();

        let t0 = DateTime::from_timestamp(0, 0).unwrap();
        let mut started = make_event("playbook_started", None);
        started.context = Some(serde_json::json!({
            "workload": { "has_more": true },
            "path": "test/pagination",
            "version": "1",
        }));
        started.timestamp = t0;

        // One whole iteration, then fetch_page completed again.
        let mut first_fetch = make_event("command.completed", Some("fetch_page"));
        first_fetch.timestamp = t0;
        let mut check_done = make_event("command.completed", Some("check_pagination"));
        check_done.timestamp = t0 + chrono::Duration::seconds(1);
        check_done.result = Some(serde_json::json!({"has_more": true}));

        let mut fetch_done = make_event("command.completed", Some("fetch_page"));
        fetch_done.timestamp = t0 + chrono::Duration::seconds(2);
        fetch_done.result = Some(serde_json::json!({"page": 2}));

        let events = vec![started, first_fetch, check_done, fetch_done];
        let playbook = make_pagination_playbook();

        let result = orchestrator
            .evaluate(
                &recorded(&events, &playbook),
                &playbook,
                Some("command.completed"),
            )
            .unwrap();

        assert!(
            !result
                .events_to_emit
                .iter()
                .any(|e| e.event_type == "step.skipped"
                    && e.node_name.as_deref() == Some("validate_results")),
            "exit branch validate_results must not be skipped on a body-completion pass",
        );
    }

    #[test]
    fn test_loop_exit_dispatches_exit_branch_not_back_edge() {
        // When has_more == false, the back-edge is NOT taken: no
        // re-dispatch of fetch_page; the exit branch validate_results
        // dispatches normally.
        let orchestrator = WorkflowOrchestrator::new();

        let t0 = DateTime::from_timestamp(0, 0).unwrap();
        let mut started = make_event("playbook_started", None);
        started.context = Some(serde_json::json!({
            "workload": { "has_more": false },
            "path": "test/pagination",
            "version": "1",
        }));
        started.timestamp = t0;

        let mut fetch_done = make_event("command.completed", Some("fetch_page"));
        fetch_done.timestamp = t0 + chrono::Duration::seconds(1);
        fetch_done.result = Some(serde_json::json!({"page": 1}));

        let mut check_done = make_event("command.completed", Some("check_pagination"));
        check_done.timestamp = t0 + chrono::Duration::seconds(2);
        check_done.result = Some(serde_json::json!({"has_more": false}));

        let events = vec![started, fetch_done, check_done];
        let playbook = make_pagination_playbook();

        let result = orchestrator
            .evaluate(
                &recorded(&events, &playbook),
                &playbook,
                Some("command.completed"),
            )
            .unwrap();

        // Exit branch dispatched, nothing else.
        assert_eq!(result.commands.len(), 1);
        assert_eq!(result.commands[0].step_name, "validate_results");
    }

    // ----- noetl/ai-meta#85: durable loop-variable propagation -----

    /// A step carrying a step-level `set:` map.
    fn make_step_with_set(name: &str, next: NextSpec, set: &[(&str, &str)]) -> Step {
        let mut s = make_step(name, None);
        s.next = Some(next);
        let mut m = HashMap::new();
        for (k, v) in set {
            m.insert(k.to_string(), serde_json::json!(v));
        }
        s.set_vars = Some(m);
        s
    }

    /// The canonical workflow-arc counter loop, mirroring the
    /// offset/cursor pagination fixtures' shape:
    ///   start    (set ctx.counter = workload.counter) -> work
    ///   work     -> gate
    ///   gate     (set ctx.counter = {{ gate.next_counter }})
    ///            -> work     when ctx.counter < 3   (back-edge)
    ///            -> validate when ctx.counter >= 3  (exit to a REAL step)
    ///   validate -> end
    ///
    /// The exit arc targets a real `validate` step (not the `end`
    /// sentinel) so the harness exercises the loop-exit path the live
    /// fixtures hit: `validate` must NOT be marked `step.skipped` while
    /// the loop iterates, else its terminal state would suppress the
    /// exit dispatch and hang the loop.
    ///
    /// `start`'s initializer `set` is the thrash trap: under the old
    /// "apply every completed step's set every pass" loop it re-fired
    /// `ctx.counter = 0` on every pass and competed non-deterministically
    /// with `gate`'s advancing set.
    fn make_counter_loop_playbook() -> Playbook {
        use crate::playbook::{NextArc, NextRouter, NextRouterSpec};
        let start = make_step_with_set(
            "start",
            NextSpec::Single("work".to_string()),
            &[("ctx.counter", "{{ workload.counter }}")],
        );
        let work = make_step("work", Some("gate"));
        let gate = {
            let mut s = make_step_with_set(
                "gate",
                NextSpec::Router(NextRouter {
                    spec: Some(NextRouterSpec {
                        mode: Some("exclusive".to_string()),
                    }),
                    arcs: vec![
                        NextArc {
                            step: "work".to_string(),
                            when: Some("{{ ctx.counter < 3 }}".to_string()),
                            set_vars: None,
                        },
                        NextArc {
                            step: "validate".to_string(),
                            when: Some("{{ ctx.counter >= 3 }}".to_string()),
                            set_vars: None,
                        },
                    ],
                }),
                &[("ctx.counter", "{{ gate.next_counter }}")],
            );
            s.desc = Some("brancher".to_string());
            s
        };
        let validate = make_step("validate", Some("end"));
        let end = make_step("end", None);
        Playbook {
            api_version: "noetl.io/v2".to_string(),
            kind: "Playbook".to_string(),
            metadata: Metadata {
                name: "counter_loop".to_string(),
                path: Some("test/counter_loop".to_string()),
                description: None,
                labels: None,
                extra: HashMap::new(),
            },
            workload: None,
            vars: None,
            keychain: None,
            workbook: None,
            workflow: vec![start, work, gate, validate, end],
        }
    }

    /// A **self-loop** counter playbook: a single step `fetch` whose own `next`
    /// arc re-enters `fetch` while the guard holds — the exact shape of
    /// `tests/pagination/{max_iterations,retry}` (a step that loops to itself,
    /// not a 2-cycle through a separate brancher). Regression fixture for the
    /// self-loop back-edge classification (self-loop `src == target`, where the
    /// strict recency test can never fire).
    fn make_self_loop_playbook() -> Playbook {
        use crate::playbook::{NextArc, NextRouter, NextRouterSpec};
        let start = make_step_with_set(
            "start",
            NextSpec::Single("fetch".to_string()),
            &[("ctx.counter", "{{ workload.counter }}")],
        );
        let fetch = {
            let mut s = make_step_with_set(
                "fetch",
                NextSpec::Router(NextRouter {
                    spec: Some(NextRouterSpec {
                        mode: Some("exclusive".to_string()),
                    }),
                    arcs: vec![
                        NextArc {
                            step: "fetch".to_string(),
                            when: Some("{{ ctx.counter < 3 }}".to_string()),
                            set_vars: None,
                        },
                        NextArc {
                            step: "validate".to_string(),
                            when: Some("{{ ctx.counter >= 3 }}".to_string()),
                            set_vars: None,
                        },
                    ],
                }),
                &[("ctx.counter", "{{ fetch.next_counter }}")],
            );
            s.desc = Some("self-loop pagination head".to_string());
            s
        };
        let validate = make_step("validate", Some("end"));
        let end = make_step("end", None);
        Playbook {
            api_version: "noetl.io/v2".to_string(),
            kind: "Playbook".to_string(),
            metadata: Metadata {
                name: "self_loop".to_string(),
                path: Some("test/self_loop".to_string()),
                description: None,
                labels: None,
                extra: HashMap::new(),
            },
            workload: None,
            vars: None,
            keychain: None,
            workbook: None,
            workflow: vec![start, fetch, validate, end],
        }
    }

    /// Persist an `EventToEmit` into a growing event log the way
    /// `handlers::events::trigger_orchestrator` does: a `context`
    /// payload is wrapped in the `{status, context}` result envelope so
    /// state reconstruction reads it back from `result.context`.
    fn persist_emit(
        log: &mut Vec<Event>,
        emit: &EventToEmit,
        seq: &mut i64,
        t0: chrono::DateTime<Utc>,
    ) {
        *seq += 1;
        let mut e = make_event(&emit.event_type, emit.node_name.as_deref());
        e.event_id = *seq;
        e.event_id = *seq;
        e.timestamp = t0 + chrono::Duration::milliseconds(*seq);
        let status = if emit.status.is_empty() {
            "STARTED".to_string()
        } else {
            emit.status.clone()
        };
        e.result = match &emit.context {
            Some(serde_json::Value::Object(_)) => Some(serde_json::json!({
                "status": status,
                "context": emit.context.clone().unwrap(),
            })),
            _ => Some(serde_json::json!({ "status": status })),
        };
        e.meta = Some(EngineMeta::stored(emit.meta.as_ref()));
        log.push(e);
    }

    /// Append a worker lifecycle (`command.issued` → `call.done` →
    /// `command.completed`) for a dispatched command, attaching
    /// `done_result` as the step's user result.
    fn simulate_worker(
        log: &mut Vec<Event>,
        step_name: &str,
        done_result: serde_json::Value,
        seq: &mut i64,
        t0: chrono::DateTime<Utc>,
    ) {
        let command_id = format!("{step_name}-{}", *seq + 1);
        for ev in ["command.issued", "call.done", "command.completed"] {
            *seq += 1;
            let mut e = make_event(ev, Some(step_name));
            e.event_id = *seq;
            e.event_id = *seq;
            e.timestamp = t0 + chrono::Duration::milliseconds(*seq);
            e.meta = Some(serde_json::json!({ "command_id": command_id }));
            if ev == "call.done" {
                e.result = Some(done_result.clone());
            }
            log.push(e);
        }
    }

    #[test]
    fn test_counter_loop_advances_monotonically_across_iterations() {
        // The end-to-end #85 regression: a workflow-arc counter loop
        // driven by step-level `set: ctx.counter` must advance
        // 0 -> 1 -> 2 and terminate, NOT thrash (0,0,1,0,1,2,…) or hang.
        // Drives the orchestrator pass-by-pass through a faithful
        // worker + event-log simulation.
        let orchestrator = WorkflowOrchestrator::new();
        let playbook = make_counter_loop_playbook();
        let t0 = DateTime::from_timestamp(0, 0).unwrap();
        let mut seq = 0i64;

        let mut log: Vec<Event> = Vec::new();
        {
            let mut started = make_event("playbook_started", None);
            started.event_id = 0;
            started.event_id = 0;
            started.timestamp = t0;
            started.context = Some(serde_json::json!({
                "workload": { "counter": 0 },
                "path": "test/counter_loop",
                "version": "1",
            }));
            log.push(started);
        }

        // What `work` was dispatched with each time (the loop variable
        // value reaching the loop body).
        let mut work_dispatched_counters: Vec<i64> = Vec::new();
        let mut trigger: Option<&str> = None;
        let mut completed = false;

        for _pass in 0..40 {
            let result = orchestrator
                .evaluate(&log, &playbook, trigger)
                .expect("evaluate must not error");

            if result.should_complete {
                completed = true;
                break;
            }

            // Persist emitted events (ctx.updated, step.enter, …).
            for emit in &result.events_to_emit {
                persist_emit(&mut log, emit, &mut seq, t0);
            }

            if result.commands.is_empty() {
                // Nothing dispatched and not complete — stuck.
                break;
            }

            for command in &result.commands {
                let step = command.step_name.as_str();
                let seen = command
                    .context
                    .as_ref()
                    .and_then(|c| c.get("counter"))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(-1);
                let done_result = match step {
                    "gate" => serde_json::json!({ "next_counter": seen + 1 }),
                    _ => serde_json::json!({}),
                };
                if step == "work" {
                    work_dispatched_counters.push(seen);
                }
                simulate_worker(&mut log, step, done_result, &mut seq, t0);
            }

            trigger = Some("command.completed");
        }

        assert!(
            completed,
            "loop did not terminate; work dispatched with counters {:?}",
            work_dispatched_counters,
        );
        assert_eq!(
            work_dispatched_counters,
            vec![0, 1, 2],
            "counter must advance 0->1->2 monotonically, not thrash",
        );
    }

    #[test]
    fn test_self_loop_reenters_and_terminates() {
        // Regression for the pagination self-loop wedge
        // (tests/pagination/{max_iterations,retry}): a step whose own `next` arc
        // re-enters itself (`src == target`) must be recognised as a loop
        // back-edge and re-dispatch each iteration until its guard goes false,
        // then take the exit arc. Before the fix the strict recency test
        // (`src.completed_at > target.completed_at`) could never hold for a
        // self-loop (same step, same `completed_at`), so the arc was never
        // classified, the step wedged `Completed`, and the execution hung with
        // no terminal event (the 14-event stall).
        let orchestrator = WorkflowOrchestrator::new();
        let playbook = make_self_loop_playbook();
        let t0 = DateTime::from_timestamp(0, 0).unwrap();
        let mut seq = 0i64;

        let mut log: Vec<Event> = Vec::new();
        {
            let mut started = make_event("playbook_started", None);
            started.event_id = 0;
            started.timestamp = t0;
            started.context = Some(serde_json::json!({
                "workload": { "counter": 0 },
                "path": "test/self_loop",
                "version": "1",
            }));
            log.push(started);
        }

        let mut fetch_dispatched_counters: Vec<i64> = Vec::new();
        let mut trigger: Option<&str> = None;
        let mut completed = false;

        for _pass in 0..40 {
            let result = orchestrator
                .evaluate(&log, &playbook, trigger)
                .expect("evaluate must not error");

            if result.should_complete {
                completed = true;
                break;
            }
            for emit in &result.events_to_emit {
                persist_emit(&mut log, emit, &mut seq, t0);
            }
            if result.commands.is_empty() {
                // Nothing dispatched and not complete — the self-loop wedge.
                break;
            }
            for command in &result.commands {
                let step = command.step_name.as_str();
                let seen = command
                    .context
                    .as_ref()
                    .and_then(|c| c.get("counter"))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(-1);
                let done_result = match step {
                    "fetch" => serde_json::json!({ "next_counter": seen + 1 }),
                    _ => serde_json::json!({}),
                };
                if step == "fetch" {
                    fetch_dispatched_counters.push(seen);
                }
                simulate_worker(&mut log, step, done_result, &mut seq, t0);
            }
            trigger = Some("command.completed");
        }

        assert!(
            completed,
            "self-loop did not terminate; fetch dispatched with counters {:?}",
            fetch_dispatched_counters,
        );
        assert_eq!(
            fetch_dispatched_counters,
            vec![0, 1, 2],
            "self-loop must re-enter fetch 0->1->2 then exit, not wedge after the first iteration",
        );
    }

    #[test]
    fn test_step_set_emits_ctx_updated_and_reenters_with_advanced_value() {
        // On the pass where `gate` completes with the loop guard still
        // true, the orchestrator (a) emits a `ctx.updated` event
        // carrying the advanced loop variable, and (b) re-dispatches the
        // loop head `work` with that advanced value — not the workload
        // default.
        let orchestrator = WorkflowOrchestrator::new();
        let playbook = make_counter_loop_playbook();
        let t0 = DateTime::from_timestamp(0, 0).unwrap();

        let mut started = make_event("playbook_started", None);
        started.timestamp = t0;
        started.event_id = 1;
        started.context = Some(serde_json::json!({
            "workload": { "counter": 0 }, "path": "test/counter_loop", "version": "1",
        }));

        // start completed (counter initialized to 0 and already
        // persisted), work completed, gate completed with next_counter=1.
        let mut start_done = make_event("command.completed", Some("start"));
        start_done.event_id = 2;
        start_done.timestamp = t0 + chrono::Duration::seconds(1);

        // start's set already persisted at its completion — `gen`
        // references start's command.completed event_id (= 2).
        let mut start_ctx = make_event("ctx.updated", None);
        start_ctx.event_id = 3;
        start_ctx.timestamp = t0 + chrono::Duration::seconds(1);
        start_ctx.result = Some(serde_json::json!({
            "status": "CONTEXT",
            "context": {
                "step": "start",
                "gen": 2,
                "values": { "counter": 0 },
            },
        }));

        let mut work_done = make_event("command.completed", Some("work"));
        work_done.event_id = 4;
        work_done.timestamp = t0 + chrono::Duration::seconds(2);

        let mut gate_issued = make_event("command.issued", Some("gate"));
        gate_issued.event_id = 5;
        gate_issued.timestamp = t0 + chrono::Duration::seconds(2);
        gate_issued.meta = Some(serde_json::json!({ "command_id": "gate-1" }));

        let mut gate_call = make_event("call.done", Some("gate"));
        gate_call.event_id = 6;
        gate_call.timestamp = t0 + chrono::Duration::seconds(3);
        gate_call.result = Some(serde_json::json!({ "next_counter": 1 }));

        let mut gate_done = make_event("command.completed", Some("gate"));
        gate_done.event_id = 7;
        gate_done.timestamp = t0 + chrono::Duration::seconds(3);
        gate_done.meta = Some(serde_json::json!({ "command_id": "gate-1" }));

        let events = vec![
            started,
            start_done,
            start_ctx,
            work_done,
            gate_issued,
            gate_call,
            gate_done,
        ];

        let result = orchestrator
            .evaluate(
                &recorded(&events, &playbook),
                &playbook,
                Some("command.completed"),
            )
            .unwrap();

        // (a) ctx.updated emitted for gate carrying counter = 1.
        let ctx_evt = result
            .events_to_emit
            .iter()
            .find(|e| e.event_type == "ctx.updated")
            .expect("gate completion must emit ctx.updated");
        let payload = ctx_evt.context.as_ref().unwrap();
        assert_eq!(payload.get("step").unwrap(), "gate");
        assert_eq!(payload.get("values").unwrap().get("counter").unwrap(), 1);

        // start's set must NOT be re-emitted — its mark already matches.
        assert!(
            result
                .events_to_emit
                .iter()
                .filter(|e| e.event_type == "ctx.updated")
                .all(|e| e.context.as_ref().unwrap().get("step").unwrap() != "start"),
            "start's already-persisted set must not re-emit (no thrash)",
        );

        // (b) work re-dispatched with counter = 1.
        let work_cmd = result
            .commands
            .iter()
            .find(|c| c.step_name == "work")
            .expect("work must be re-dispatched on the back-edge");
        assert_eq!(
            work_cmd
                .context
                .as_ref()
                .and_then(|c| c.get("counter"))
                .and_then(|v| v.as_i64()),
            Some(1),
            "loop head must re-enter with the advanced counter, not the workload default",
        );
    }

    #[test]
    fn test_persisted_set_not_re_emitted_for_same_completion() {
        // Idempotency: once a step's set is persisted (a `ctx.updated`
        // event records its completion event_id), re-evaluating the same
        // log must NOT emit a duplicate ctx.updated for that completion.
        let orchestrator = WorkflowOrchestrator::new();
        let playbook = make_counter_loop_playbook();
        let t0 = DateTime::from_timestamp(0, 0).unwrap();

        let mut started = make_event("playbook_started", None);
        started.timestamp = t0;
        started.context = Some(serde_json::json!({
            "workload": { "counter": 0 }, "path": "test/counter_loop", "version": "1",
        }));

        let mut start_done = make_event("command.completed", Some("start"));
        start_done.event_id = 2;
        start_done.timestamp = t0 + chrono::Duration::seconds(1);

        // gen references start's command.completed event_id (= 2).
        let mut start_ctx = make_event("ctx.updated", None);
        start_ctx.event_id = 3;
        start_ctx.timestamp = t0 + chrono::Duration::seconds(1);
        start_ctx.result = Some(serde_json::json!({
            "status": "CONTEXT",
            "context": {
                "step": "start",
                "gen": 2,
                "values": { "counter": 0 },
            },
        }));

        let events = vec![started, start_done, start_ctx];

        let result = orchestrator
            .evaluate(&events, &playbook, Some("command.completed"))
            .unwrap();

        assert!(
            result
                .events_to_emit
                .iter()
                .filter_map(|e| e.context.as_ref())
                .all(|context| context.get("values").is_none()),
            "start's set is already persisted for this completion — must not re-emit",
        );
        // work is still dispatched (start -> work), carrying counter = 0
        // from the durable overlay.
        let work_cmd = result.commands.iter().find(|c| c.step_name == "work");
        assert!(work_cmd.is_some(), "work should be dispatched from start");
        assert_eq!(
            work_cmd
                .unwrap()
                .context
                .as_ref()
                .and_then(|c| c.get("counter"))
                .and_then(|v| v.as_i64()),
            Some(0),
        );
    }
}

/// noetl/server#669: once any step has failed, a drive pass issues nothing
/// new, waits for what is already issued, then ends the playbook once.
#[cfg(test)]
mod loop_failure_tests {
    use super::*;
    use chrono::DateTime;
    use serde_json::{json, Value};

    /// `start` fans out to a three-item loop and a plain `side` step.
    /// `NEXT_OF_LOOP` and `NEXT_OF_SIDE` name what follows each.
    const FAN_OUT: &str = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: t, path: t }
workflow:
  - step: start
    tool: { kind: python, code: "result = {}" }
    next:
      spec: { mode: inclusive }
      arcs:
        - step: looped
        - step: side
  - step: looped
    loop: { in: "[1,2,3]", iterator: n, spec: { mode: parallel } }
    tool: { kind: python, code: "result = {}" }
    next: NEXT_OF_LOOP
  - step: side
    tool: { kind: python, code: "result = {}" }
    next: NEXT_OF_SIDE
  - step: after_loop
    tool: { kind: python, code: "result = {}" }
  - step: after_side
    tool: { kind: python, code: "result = {}" }
"#;

    /// `start` -> `looped` -> `after_loop`, with `LOOP` as the loop block.
    const CHAIN: &str = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: t, path: t }
workflow:
  - step: start
    tool: { kind: python, code: "result = {}" }
    next: looped
  - step: looped
    loop: LOOP
    tool: { kind: python, code: "result = {}" }
    next: after_loop
  - step: after_loop
    tool: { kind: python, code: "result = {}" }
"#;

    /// The loop is `start` itself, with `LOOP` as the loop block.
    const START_LOOP: &str = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: t, path: t }
workflow:
  - step: start
    loop: LOOP
    tool: { kind: python, code: "result = {}" }
    next: after_loop
  - step: after_loop
    tool: { kind: python, code: "result = {}" }
"#;

    const PARALLEL: &str = r#"{ in: "[1,2,3]", iterator: n, spec: { mode: parallel } }"#;
    const SEQUENTIAL: &str = r#"{ in: "[1,2,3]", iterator: n, spec: { mode: sequential } }"#;
    const CURSOR: &str = r#"{ iterator: row, cursor: { claim: "select 1" }, spec: { mode: cursor, frame: { max_rows: 3, row_concurrency: 2 } } }"#;

    /// An execution's event log, `start` already completed.
    struct Run {
        playbook: Playbook,
        events: Vec<Event>,
        /// Drive on `events` as they are, without routing on record: an older
        /// log. Enough to fail, not to go on.
        unrecorded: bool,
    }

    impl Run {
        fn new(yaml: &str) -> Self {
            let mut run = Self {
                playbook: serde_yaml::from_str(yaml).unwrap(),
                events: Vec::new(),
                unrecorded: false,
            };
            run.push("playbook_started", None, Value::Null, Value::Null);
            run.report("command.issued", "start", "s");
            run.report("command.completed", "start", "s");
            run
        }

        fn chain(loop_block: &str) -> Self {
            Self::new(&CHAIN.replace("LOOP", loop_block))
        }

        /// [`FAN_OUT`] with `loop_block` as its loop, not entered yet, and
        /// `side` in flight.
        fn beside(loop_block: &str) -> Self {
            assert!(FAN_OUT.contains(PARALLEL));
            let yaml = FAN_OUT
                .replace(PARALLEL, loop_block)
                .replace("NEXT_OF_LOOP", "after_loop")
                .replace("NEXT_OF_SIDE", "after_side");
            let mut run = Self::new(&yaml);
            run.enter("side", json!({}));
            run.report("command.issued", "side", "side");
            run
        }

        /// [`FAN_OUT`] with every loop iteration and `side` in flight.
        fn fan_out(next_of_loop: &str, next_of_side: &str) -> Self {
            let yaml = FAN_OUT
                .replace("NEXT_OF_LOOP", next_of_loop)
                .replace("NEXT_OF_SIDE", next_of_side);
            let mut run = Self::new(&yaml);
            run.enter_loop(3);
            run.enter("side", json!({}));
            run.report("command.issued", "side", "side");
            run
        }

        fn push(&mut self, event_type: &str, step: Option<&str>, meta: Value, result: Value) {
            let id = self.events.len() as i64 + 1;
            self.events.push(Event {
                event_id: id,
                execution_id: 12345,
                catalog_id: 67890,
                event_type: event_type.to_string(),
                node_name: step.map(str::to_string),
                status: String::new(),
                context: None,
                result: Some(result).filter(|v| !v.is_null()),
                meta: Some(meta).filter(|v| !v.is_null()),
                timestamp: DateTime::from_timestamp(id, 0).unwrap(),
                parent_execution_id: None,
                attempt: None,
            });
        }

        /// A command lifecycle event.
        fn report(&mut self, event_type: &str, step: &str, cid: &str) {
            self.push(
                event_type,
                Some(step),
                json!({ "command_id": cid }),
                Value::Null,
            );
        }

        fn enter(&mut self, step: &str, context: Value) {
            let result = json!({ "status": "ENTERED", "context": context });
            self.push("step.enter", Some(step), Value::Null, result);
        }

        /// Enter `looped` (three items) and issue its first `issued` iterations.
        fn enter_loop(&mut self, issued: usize) {
            self.enter("looped", json!({ "iterations_expected": 3 }));
            for i in 0..issued {
                self.report("command.issued", "looped", &format!("i{i}"));
            }
        }

        /// Issue a sub-command of the cursor loop's frame 0.
        fn issue_cursor(&mut self, cid: &str, phase: &str) {
            let meta = json!({ "command_id": cid, "cursor": { "phase": phase, "frame": 0 } });
            self.push("command.issued", Some("looped"), meta, Value::Null);
        }

        /// Enter the cursor loop, claim three rows and issue the two bodies
        /// (`b0`, `b1`) its concurrency allows. Row 3 stays unissued.
        fn enter_cursor(&mut self) {
            self.enter("looped", json!({ "__cursor_loop": true }));
            self.issue_cursor("c0", "claim");
            self.push(
                "call.done",
                Some("looped"),
                json!({ "command_id": "c0" }),
                json!({ "context": { "data": { "rows": [{"id": 1}, {"id": 2}, {"id": 3}] } } }),
            );
            let result = self.finish("command.completed", "looped", "c0");
            assert_eq!(dispatched(&result), ["looped", "looped"], "two bodies");
            self.issue_cursor("b0", "body");
            self.issue_cursor("b1", "body");
        }

        fn drive(&self, trigger: &str) -> OrchestrationResult {
            let events = match self.unrecorded {
                true => self.events.clone(),
                false => super::tests::recorded(&self.events, &self.playbook),
            };
            WorkflowOrchestrator::new()
                .evaluate(&events, &self.playbook, Some(trigger))
                .unwrap()
        }

        /// Append a command's outcome and run the drive it triggers.
        fn finish(&mut self, event_type: &str, step: &str, cid: &str) -> OrchestrationResult {
            self.report(event_type, step, cid);
            self.drive(event_type)
        }
    }

    fn dispatched(result: &OrchestrationResult) -> Vec<&str> {
        result
            .commands
            .iter()
            .map(|c| c.step_name.as_str())
            .collect()
    }

    #[track_caller]
    fn assert_draining(result: &OrchestrationResult) {
        assert_eq!(dispatched(result), Vec::<&str>::new());
        assert!(result.events_to_emit.is_empty());
        assert_eq!(result.state, ExecutionState::InProgress);
        assert!(!result.should_complete && result.completion_status.is_none());
    }

    #[track_caller]
    fn assert_failed(result: &OrchestrationResult, steps: &[&str]) {
        assert_eq!(dispatched(result), Vec::<&str>::new());
        assert_eq!(result.state, ExecutionState::Failed);
        assert!(result.should_complete);
        let status = result.completion_status.as_ref().unwrap();
        assert_eq!(status.status, "FAILED");
        assert_eq!(
            status.error,
            Some(format!("Failed steps: {}", steps.join(", ")))
        );
        let names: Vec<&str> = status
            .failed_steps
            .iter()
            .flatten()
            .map(String::as_str)
            .collect();
        assert_eq!(names, steps);
    }

    #[test]
    fn a_failed_parallel_iteration_waits_for_its_siblings_then_fails_once() {
        let mut run = Run::chain(PARALLEL);
        run.enter_loop(3);
        assert_draining(&run.finish("command.failed", "looped", "i0"));
        assert_draining(&run.finish("command.completed", "looped", "i1"));
        assert_failed(
            &run.finish("command.completed", "looped", "i2"),
            &["looped"],
        );

        // The terminal event is in the log: a later drive emits nothing.
        run.push("playbook.failed", None, Value::Null, Value::Null);
        let again = run.drive("command.completed");
        assert_eq!(again.state, ExecutionState::Failed);
        assert!(!again.should_complete && again.commands.is_empty());
    }

    /// The failure's own drive sees a sibling's claim folded after it. That
    /// used to put the step back to running, hiding the failure for good.
    #[test]
    fn a_failure_followed_by_a_sibling_claim_does_not_stall() {
        let mut run = Run::chain(PARALLEL);
        run.enter_loop(3);
        run.report("command.failed", "looped", "i0");
        run.report("command.claimed", "looped", "i1");
        run.report("command.started", "looped", "i1");
        assert_draining(&run.drive("command.failed"));
        assert_draining(&run.finish("command.completed", "looped", "i1"));
        run.report("command.claimed", "looped", "i2");
        assert_failed(
            &run.finish("command.completed", "looped", "i2"),
            &["looped"],
        );
        // A claim folded after the last outcome changes nothing.
        run.report("command.started", "looped", "i2");
        assert_failed(&run.drive("command.completed"), &["looped"]);
    }

    #[test]
    fn a_fan_in_step_never_runs_after_an_upstream_loop_failed() {
        let outcomes = [
            ("command.failed", "looped", "i0"),
            ("command.completed", "looped", "i1"),
            ("command.completed", "looped", "i2"),
            ("command.completed", "side", "side"),
        ];
        // All 24 orders of the four outcomes.
        for order in 0..24 {
            let mut left = outcomes.to_vec();
            let mut run = Run::fan_out("after_loop", "after_loop");
            let mut code = order;
            while !left.is_empty() {
                let pick = code % left.len();
                code /= left.len();
                let (event_type, step, cid) = left.remove(pick);
                let result = run.finish(event_type, step, cid);
                if left.is_empty() {
                    assert_failed(&result, &["looped"]);
                } else {
                    // A finished `side` may put its choice on record.
                    let routes = |e: &EventToEmit| e.event_type == "ctx.updated";
                    assert!(result.events_to_emit.iter().all(routes));
                    assert_eq!(dispatched(&result), Vec::<&str>::new());
                    assert!(!result.should_complete);
                }
            }
        }
    }

    #[test]
    fn a_failed_loop_waits_for_a_sibling_branch_and_stops_it_advancing() {
        // Control: without a failure, `side` finishing dispatches `after_side`.
        let mut run = Run::fan_out("after_loop", "after_side");
        let result = run.finish("command.completed", "side", "side");
        assert_eq!(dispatched(&result), ["after_side"]);

        let mut run = Run::fan_out("after_loop", "after_side");
        for (event_type, cid) in [
            ("command.failed", "i0"),
            ("command.completed", "i1"),
            ("command.completed", "i2"),
        ] {
            assert_draining(&run.finish(event_type, "looped", cid));
        }
        assert_failed(
            &run.finish("command.completed", "side", "side"),
            &["looped"],
        );
    }

    #[test]
    fn every_failed_step_is_named_in_a_fixed_order() {
        let mut run = Run::fan_out("after_loop", "after_side");
        assert_draining(&run.finish("command.failed", "side", "side"));
        assert_draining(&run.finish("command.failed", "looped", "i0"));
        assert_draining(&run.finish("command.failed", "looped", "i1"));
        assert_failed(
            &run.finish("command.failed", "looped", "i2"),
            &["looped", "side"],
        );
    }

    #[test]
    fn a_failed_cursor_body_stops_claims_and_bodies() {
        let mut run = Run::chain(CURSOR);
        run.enter_cursor();

        // Row 3 is unissued and a slot is free: a healthy loop would issue it.
        assert_draining(&run.finish("command.failed", "looped", "b0"));
        assert_failed(
            &run.finish("command.completed", "looped", "b1"),
            &["looped"],
        );
    }

    #[test]
    fn a_sequential_loop_fails_on_its_first_failure() {
        let mut run = Run::chain(SEQUENTIAL);
        run.enter_loop(1);
        assert_failed(&run.finish("command.failed", "looped", "i0"), &["looped"]);
        // A rebuilt state reports `command.completed` for any trigger.
        assert_failed(&run.drive("command.completed"), &["looped"]);
    }

    /// The set that dedups `command.issued` is not serialised, so a restored
    /// state can count one twice and wait for an iteration that never existed.
    #[test]
    fn a_double_counted_sequential_iteration_still_fails() {
        let mut run = Run::chain(SEQUENTIAL);
        run.enter_loop(1);
        let folded = WorkflowState::from_events(&run.events).unwrap();
        let json = serde_json::to_string(&folded).unwrap();
        let mut state: WorkflowState = serde_json::from_str(&json).unwrap();
        state.apply_event(run.events.last().unwrap());
        assert_eq!(state.steps["looped"].iterations_dispatched, 2);

        run.report("command.failed", "looped", "i0");
        state.apply_event(run.events.last().unwrap());
        assert!(state.has_running_steps(), "the fold alone cannot tell");
        let result = WorkflowOrchestrator::new()
            .evaluate_state(&mut state, None, &run.playbook, Some("command.failed"))
            .unwrap();
        assert_failed(&result, &["looped"]);
    }

    /// `execute` issues a `start` loop's commands one by one, so iteration 0
    /// can fail before the others are issued. The fold then sees nothing in
    /// flight; only the expected count says more is coming.
    #[test]
    fn a_start_loop_failing_while_still_being_issued_waits_for_the_rest() {
        let yaml = START_LOOP.replace("LOOP", PARALLEL);
        let mut run = Run {
            playbook: serde_yaml::from_str(&yaml).unwrap(),
            events: Vec::new(),
            unrecorded: false,
        };
        run.push("playbook_started", None, Value::Null, Value::Null);
        run.enter("start", json!({ "iterations_expected": 3 }));
        run.report("command.issued", "start", "i0");
        assert_draining(&run.finish("command.failed", "start", "i0"));
        let state = WorkflowState::from_events(&run.events).unwrap();
        assert!(!state.has_running_steps(), "the fold alone cannot tell");

        run.report("command.issued", "start", "i1");
        run.report("command.issued", "start", "i2");
        assert_draining(&run.finish("command.completed", "start", "i1"));
        assert_failed(&run.finish("command.completed", "start", "i2"), &["start"]);

        run.push("playbook.failed", None, Value::Null, Value::Null);
        assert!(!run.drive("command.completed").should_complete);
    }

    /// The gate never issues the healthy loop's next iteration, so it must not
    /// wait for the loop to finish either.
    #[test]
    fn a_failed_branch_beside_a_healthy_sequential_loop_does_not_deadlock() {
        // `side` fails while iteration 0 is in flight.
        let mut run = Run::beside(SEQUENTIAL);
        run.enter_loop(1);
        assert_draining(&run.finish("command.failed", "side", "side"));
        assert_failed(&run.finish("command.completed", "looped", "i0"), &["side"]);

        // Control: without a failure the loop goes on to its next iteration.
        let mut run = Run::beside(SEQUENTIAL);
        run.enter_loop(1);
        let result = run.finish("command.completed", "looped", "i0");
        assert_eq!(dispatched(&result), ["looped"]);
        // `side` fails between two iterations.
        assert_failed(&run.finish("command.failed", "side", "side"), &["side"]);
    }

    #[test]
    fn a_failed_branch_beside_a_healthy_cursor_loop_does_not_deadlock() {
        let mut run = Run::beside(CURSOR);
        run.enter_cursor();
        assert_draining(&run.finish("command.failed", "side", "side"));
        assert_draining(&run.finish("command.completed", "looped", "b0"));
        assert_failed(&run.finish("command.completed", "looped", "b1"), &["side"]);
    }

    /// `step.enter` is written before the loop's first `command.issued`. A
    /// sibling failing in between must wait for that command.
    #[test]
    fn a_loop_entered_but_not_issued_yet_holds_a_siblings_failure() {
        let mut run = Run::beside(SEQUENTIAL);
        run.enter_loop(0);
        assert_draining(&run.finish("command.failed", "side", "side"));
        run.report("command.issued", "looped", "i0");
        assert_draining(&run.drive("command.failed"));
        assert_failed(&run.finish("command.completed", "looped", "i0"), &["side"]);

        let mut run = Run::beside(CURSOR);
        run.enter("looped", json!({ "__cursor_loop": true }));
        assert_draining(&run.finish("command.failed", "side", "side"));
        run.issue_cursor("c0", "claim");
        assert_draining(&run.drive("command.failed"));
        assert_failed(&run.finish("command.completed", "looped", "c0"), &["side"]);

        // An empty loop has no command coming.
        let mut run = Run::beside(SEQUENTIAL);
        run.enter("looped", json!({ "iterations_expected": 0 }));
        assert_failed(&run.finish("command.failed", "side", "side"), &["side"]);
    }

    /// The last of the two events ends the loop, in either order: the playbook
    /// fails if the Job failed, and advances if it succeeded.
    #[test]
    fn a_container_callback_drives_its_parked_loop() {
        for (status, terminal_state) in [("FAILED", "failed_oom"), ("COMPLETED", "succeeded")] {
            let parked = (
                "command.completed",
                json!({ "command_id": "i2" }),
                json!({ "context": { "pending_callback": true } }),
            );
            let callback = (
                "call.done",
                json!({ "resumed_by": "container_callback" }),
                json!({ "status": status, "context": {
                    "job_name": "job-1", "terminal_state": terminal_state
                } }),
            );
            for (first, last) in [(&parked, &callback), (&callback, &parked)] {
                let mut run = Run::chain(PARALLEL);
                run.enter_loop(3);
                run.report("command.completed", "looped", "i0");
                run.report("command.completed", "looped", "i1");
                run.push(first.0, Some("looped"), first.1.clone(), first.2.clone());
                assert_draining(&run.drive(first.0));
                run.push(last.0, Some("looped"), last.1.clone(), last.2.clone());
                let result = run.drive(last.0);
                if status == "FAILED" {
                    assert_failed(&result, &["looped"]);
                } else {
                    assert_eq!(dispatched(&result), ["after_loop"]);
                }
            }
        }
    }

    #[test]
    fn a_failure_folded_before_the_loops_step_enter_still_ends_the_playbook() {
        let mut run = Run::chain(PARALLEL);
        run.unrecorded = true;
        run.report("command.failed", "looped", "i0");
        run.enter_loop(3);
        assert_draining(&run.drive("command.failed"));
        assert_draining(&run.finish("command.completed", "looped", "i1"));
        assert_failed(
            &run.finish("command.completed", "looped", "i2"),
            &["looped"],
        );
    }

    #[test]
    fn a_parked_iteration_holds_the_failure_until_its_callback() {
        let mut run = Run::chain(PARALLEL);
        run.enter_loop(3);
        assert_draining(&run.finish("command.failed", "looped", "i0"));
        assert_draining(&run.finish("command.completed", "looped", "i1"));
        run.push(
            "command.completed",
            Some("looped"),
            json!({ "command_id": "i2" }),
            json!({ "context": { "pending_callback": true } }),
        );
        assert_draining(&run.drive("command.completed"));
        assert_failed(&run.finish("call.done", "looped", "i2"), &["looped"]);
    }

    #[test]
    fn a_re_entered_parallel_loop_drains_its_new_pass() {
        let back = "next: [{ step: looped, when: \"{{ false }}\" }, { step: after_loop }]";
        let mut run = Run::new(
            &CHAIN
                .replace("LOOP", PARALLEL)
                .replace("next: after_loop", back),
        );
        run.enter_loop(3);
        for cid in ["i0", "i1", "i2"] {
            run.report("command.completed", "looped", cid);
        }
        run.enter_loop(0);
        for cid in ["j0", "j1", "j2"] {
            run.report("command.issued", "looped", cid);
        }
        assert_draining(&run.finish("command.failed", "looped", "j0"));
        assert_draining(&run.finish("command.completed", "looped", "j1"));
        assert_failed(
            &run.finish("command.completed", "looped", "j2"),
            &["looped"],
        );
    }

    #[test]
    fn a_cursor_failure_without_a_command_id_still_ends_the_playbook() {
        let mut run = Run::chain(CURSOR);
        run.enter_cursor();
        run.push("command.failed", Some("looped"), Value::Null, Value::Null);
        assert_draining(&run.drive("command.failed"));
        assert_failed(
            &run.finish("command.completed", "looped", "b1"),
            &["looped"],
        );
    }

    #[test]
    fn a_parallel_loop_without_failures_still_advances() {
        let mut run = Run::chain(PARALLEL);
        run.enter_loop(3);
        assert_draining(&run.finish("command.completed", "looped", "i0"));
        assert_draining(&run.finish("command.completed", "looped", "i1"));
        let result = run.finish("command.completed", "looped", "i2");
        assert_eq!(dispatched(&result), ["after_loop"]);
        assert!(!result.should_complete);
    }
}
