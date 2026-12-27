//! Wiring guards for noetl/server#668: an empty `loop:` on `start` must drive
//! the execution, because it issues no command whose completion would.
//!
//! The pieces are unit-tested where they live. What no unit test can see is that
//! `execute_one` and `events_project` call them, in the right order, without an
//! `AppState` and a database. These read the source instead.

const EXECUTE: &str = include_str!("../src/handlers/execute.rs");
const INTERNAL: &str = include_str!("../src/handlers/internal.rs");

/// The code of one top-level function: signature to closing brace, with comment
/// lines dropped so prose naming a call cannot satisfy a guard.
fn function(src: &str, signature: &str) -> String {
    let start = position(src, signature);
    let body = &src[start..];
    let end = position(body, "\n}\n");
    body[..end]
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn position(body: &str, needle: &str) -> usize {
    body.find(needle)
        .unwrap_or_else(|| panic!("`{needle}` not found"))
}

#[test]
fn the_direct_write_trigger_is_guarded_and_follows_the_registration() {
    let body = function(EXECUTE, "pub(crate) async fn execute_one(");

    let registered = position(&body, "mirror_execution_started(");
    let elected = position(&body, "= initial.drive_from_event_id");
    let guard = position(&body, "if !crate::handlers::event_write::should_publish(");
    let trigger = position(&body, "events::trigger_orchestrator(");
    assert!(
        registered < elected,
        "a start-only playbook completes inside the trigger, so it would be \
         deregistered before it was registered"
    );
    assert!(
        elected < guard && guard < trigger,
        "the trigger must run only for an empty start loop, and only when the \
         rows were written directly; under publish-only they are not materialized"
    );
    assert_eq!(
        body.matches("trigger_orchestrator(").count(),
        1,
        "a second trigger in execute_one would bypass the guard checked above"
    );
    assert!(
        !body[trigger..].contains('?'),
        "a failed trigger must not fail the request: the execution has started"
    );
}

#[test]
fn the_empty_loop_is_written_in_one_batch_before_the_mode_split() {
    let plan = function(EXECUTE, "fn plan_initial_dispatch(");
    let empty = position(&plan, "if items.is_empty() {");
    let mode = position(&plan, "let is_parallel = loop_cfg");
    assert!(empty < mode, "both loop modes must take the empty branch");
    assert!(plan[empty..mode].contains("InitialPlan::EmptyLoop {"));

    let body = function(EXECUTE, "async fn dispatch_initial_plan(");
    let arm = position(&body, "InitialPlan::EmptyLoop {");
    let next_arm = position(&body, "InitialPlan::Loop {");
    let branch = &body[arm..next_arm];
    assert!(branch.contains("build_empty_start_loop_events("));
    assert_eq!(
        branch.matches("event_write::emit_event").count(),
        1,
        "enter and exit must be one write, or a crash between them strands the step"
    );
    assert!(branch.contains("event_write::emit_events("));
    assert!(branch.contains("drive_from_event_id: Some(exit_event_id)"));
}

#[test]
fn the_publish_only_trigger_runs_after_the_rows_are_materialized() {
    let body = function(INTERNAL, "pub async fn events_project(");
    let written = position(&body, "svc::project_events(");
    let gate = position(&body, "if state.config.event_ingest_publish_only {");
    let select = position(&body, "project_drive_triggers(&request.events)");
    let trigger = position(&body, "events::trigger_orchestrator(");
    assert!(written < gate && gate < select && select < trigger);
}
