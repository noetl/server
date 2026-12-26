//! How the drive core handles an empty `loop:` on `start` (noetl/server#668).
//!
//! The execute handler writes the `step.enter` / `step.exit` pair itself, since
//! an empty loop issues no command, then drives from the exit. These tests pin
//! what `noetl_orchestrate_core` does with that pair: the state fold, and the
//! routing or completion that follows. They use only its public API and live
//! here because the core itself did not change for #668.
//!
//! That the handlers write the pair and trigger the drive is guarded by
//! `tests/empty_start_loop_wiring.rs`.

use std::collections::HashMap;

use chrono::DateTime;
use noetl_orchestrate_core::event::Event;
use noetl_orchestrate_core::orchestrator::{OrchestrationResult, WorkflowOrchestrator};
use noetl_orchestrate_core::playbook::{
    Loop, LoopMode, LoopSpec, Metadata, NextArc, NextRouter, NextRouterSpec, NextSpec, Playbook,
    Step, ToolDefinition, ToolKind, ToolSpec,
};
use noetl_orchestrate_core::state::{StepState, WorkflowState};

fn make_step(name: &str) -> Step {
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
        next: None,
    }
}

fn make_event(event_id: i64, event_type: &str, node_name: Option<&str>) -> Event {
    Event {
        event_id,
        execution_id: 12345,
        catalog_id: 67890,
        event_type: event_type.to_string(),
        node_name: node_name.map(|s| s.to_string()),
        status: "".to_string(),
        context: None,
        result: None,
        meta: None,
        // Fixed epoch: the core has no clock (deterministic fixtures).
        timestamp: DateTime::from_timestamp(0, 0).unwrap(),
        parent_execution_id: None,
        attempt: None,
    }
}

fn empty_start_loop_playbook(mode: LoopMode, next: Option<NextSpec>, rest: Vec<Step>) -> Playbook {
    let mut start = make_step("start");
    start.next = next;
    start.r#loop = Some(Loop {
        in_expr: Some("{{ workload.items }}".to_string()),
        cursor: None,
        iterator: "item".to_string(),
        spec: Some(LoopSpec {
            mode,
            max_in_flight: None,
            frame: None,
        }),
    });
    let mut workflow = vec![start];
    workflow.extend(rest);
    Playbook {
        api_version: "noetl.io/v2".to_string(),
        kind: "Playbook".to_string(),
        metadata: Metadata {
            name: "empty_start_loop".to_string(),
            path: Some("test/empty_start_loop".to_string()),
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

/// `playbook_started`, `step.enter`, `step.exit`, as the handler writes them.
fn empty_start_loop_events() -> Vec<Event> {
    let mut started = make_event(10, "playbook_started", None);
    started.context = Some(serde_json::json!({
        "workload": { "items": [] }, "path": "test", "version": "1"
    }));
    let mut enter = make_event(11, "step.enter", Some("start"));
    enter.result = Some(serde_json::json!({
        "status": "ENTERED",
        "context": { "iterations_expected": 0, "iterator_var": "item" },
    }));
    let mut exit = make_event(12, "step.exit", Some("start"));
    exit.result = Some(serde_json::json!({"status": "COMPLETED"}));
    vec![started, enter, exit]
}

fn drive(events: &[Event], playbook: &Playbook, trigger: &str) -> OrchestrationResult {
    WorkflowOrchestrator::new()
        .evaluate(events, playbook, Some(trigger))
        .unwrap()
}

fn drive_empty_start_loop(playbook: &Playbook) -> OrchestrationResult {
    drive(&empty_start_loop_events(), playbook, "step.exit")
}

fn command_steps(result: &OrchestrationResult) -> Vec<&str> {
    result
        .commands
        .iter()
        .map(|c| c.step_name.as_str())
        .collect()
}

/// The exit carries no `command_id`, and its result is only the `{status}`
/// envelope; the step must still complete with an empty list.
#[test]
fn enter_and_exit_complete_the_step_with_an_empty_result() {
    let mut state = WorkflowState::new(1, 1);
    let events = empty_start_loop_events();
    let (enter, exit) = (&events[1], &events[2]);

    state.apply_event(enter);
    assert!(!state.is_step_completed("start"));

    state.apply_event(exit);
    let info = state.steps.get("start").unwrap();
    assert_eq!(info.state, StepState::Completed);
    assert_eq!(info.iterations_expected, Some(0));
    assert_eq!(info.result, Some(serde_json::json!([])));
    assert_eq!(info.completed_event_id, Some(12));
}

#[test]
fn a_start_only_playbook_completes() {
    for mode in [LoopMode::Sequential, LoopMode::Parallel] {
        let playbook = empty_start_loop_playbook(mode.clone(), None, vec![]);
        let result = drive_empty_start_loop(&playbook);
        assert!(result.should_complete, "mode {mode:?}");
        assert!(result.commands.is_empty(), "mode {mode:?}");
        assert_eq!(result.completion_status.unwrap().status, "COMPLETED");
    }
}

#[test]
fn a_defined_end_step_is_dispatched() {
    let playbook = empty_start_loop_playbook(
        LoopMode::Sequential,
        Some(NextSpec::Single("end".to_string())),
        vec![make_step("end")],
    );
    let result = drive_empty_start_loop(&playbook);
    assert_eq!(command_steps(&result), ["end"]);
    assert!(!result.should_complete, "`end` has not run yet");
}

#[test]
fn an_undefined_end_completes_the_execution() {
    let playbook = empty_start_loop_playbook(
        LoopMode::Sequential,
        Some(NextSpec::Single("end".to_string())),
        vec![],
    );
    let result = drive_empty_start_loop(&playbook);
    assert!(result.commands.is_empty());
    assert!(result.should_complete);
}

#[test]
fn conditional_next_arcs_route_on_the_empty_loop() {
    let arc = |step: &str, when: &str| NextArc {
        step: step.to_string(),
        when: Some(when.to_string()),
        set_vars: None,
    };
    for when in [
        "{{ event.name == \"loop.done\" }}",
        "{{ output | length == 0 }}",
    ] {
        let playbook = empty_start_loop_playbook(
            LoopMode::Sequential,
            Some(NextSpec::Router(NextRouter {
                spec: Some(NextRouterSpec {
                    mode: Some("exclusive".to_string()),
                }),
                arcs: vec![
                    arc("has_items", "{{ output | length > 0 }}"),
                    arc("no_items", when),
                ],
            })),
            vec![make_step("has_items"), make_step("no_items")],
        );
        let result = drive_empty_start_loop(&playbook);
        assert_eq!(command_steps(&result), ["no_items"], "when: {when}");
        assert!(!result.should_complete, "when: {when}");
    }
}

#[test]
fn enter_alone_does_not_advance() {
    let playbook = empty_start_loop_playbook(
        LoopMode::Sequential,
        Some(NextSpec::Single("end".to_string())),
        vec![make_step("end")],
    );
    let mut events = empty_start_loop_events();
    events.pop();
    // `command.completed` is what the reconcile poller evaluates with.
    for trigger in ["step.enter", "command.completed"] {
        let result = drive(&events, &playbook, trigger);
        assert!(result.commands.is_empty(), "trigger {trigger}");
        assert!(!result.should_complete, "trigger {trigger}");
    }
}

/// On a cold cache the rebuild has already folded the `step.exit` in, so the
/// server cannot classify the trigger and evaluates with its
/// `command.completed` default instead of `step.exit`.
#[test]
fn the_cold_cache_trigger_advances() {
    let events = empty_start_loop_events();
    for mode in [LoopMode::Sequential, LoopMode::Parallel] {
        let start_only = drive(
            &events,
            &empty_start_loop_playbook(mode.clone(), None, vec![]),
            "command.completed",
        );
        assert!(start_only.should_complete, "mode {mode:?}");
        assert!(start_only.commands.is_empty(), "mode {mode:?}");
        assert_eq!(start_only.completion_status.unwrap().status, "COMPLETED");

        let downstream = drive(
            &events,
            &empty_start_loop_playbook(
                mode.clone(),
                Some(NextSpec::Single("after".to_string())),
                vec![make_step("after")],
            ),
            "command.completed",
        );
        assert_eq!(command_steps(&downstream), ["after"], "mode {mode:?}");
        assert!(!downstream.should_complete, "mode {mode:?}");
    }
}
