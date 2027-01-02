//! A `mode: cursor` loop on `start`, from the handler's events to the drain
//! (noetl/server#667).
//!
//! The execute handler writes `step.enter` and the frame-0 claim itself. These
//! tests feed `noetl_orchestrate_core` events of that shape and drive the loop
//! to its end, using only the core's public API: they live here because the
//! core itself did not change for #667. That the handler builds those events is
//! unit-tested in `src/handlers/execute.rs`; that `execute_one` plans before it
//! writes is guarded by reading the source, at the end of this file.

use std::collections::HashMap;

use chrono::DateTime;
use noetl_orchestrate_core::commands::{Command, CommandBuilder};
use noetl_orchestrate_core::event::Event;
use noetl_orchestrate_core::orchestrator::{
    EventToEmit, OrchestrationResult, WorkflowOrchestrator,
};
use noetl_orchestrate_core::playbook::Playbook;
use noetl_orchestrate_core::state::WorkflowState;
use noetl_orchestrate_core::EngineMeta;
use serde_json::{json, Value};

/// `start` is a cursor loop with the given `loop.spec.frame`; `after` follows
/// it on `loop.done`.
fn cursor_start_playbook(frame: &str) -> Playbook {
    let yaml = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: t, path: t }
workflow:
  - step: start
    loop:
      iterator: row
      cursor: { claim: "select id from q limit {{ __frame_max_rows }}" }
      spec:
        mode: cursor
        frame: FRAME
    tool: { kind: python, code: "result = {}" }
    next:
      spec: { mode: exclusive }
      arcs:
        - step: after
          when: "{{ event.name == 'loop.done' }}"
  - step: after
    tool: { kind: python, code: "result = {}" }
"#;
    serde_yaml::from_str(&yaml.replace("FRAME", frame)).unwrap()
}

/// An execution's event log, appended to as the server and a worker would.
struct Execution {
    playbook: Playbook,
    events: Vec<Event>,
}

impl Execution {
    /// `playbook_started`, `step.enter` and the frame-0 `command.issued`, as
    /// the execute handler writes them. Returns the claim's command id.
    fn start(
        playbook: Playbook,
        workload: Value,
        enter_context: Value,
        max_rows: i64,
    ) -> (Self, String) {
        let mut exec = Self {
            playbook,
            events: Vec::new(),
        };
        exec.push(
            "playbook_started",
            None,
            json!({"context": {
                "catalog_id": "67890", "execution_id": "12345", "path": "t", "workload": workload,
            }}),
        );

        let state = WorkflowState::from_events(&exec.events).unwrap();
        let context: HashMap<String, Value> =
            serde_json::from_value(state.build_context()).unwrap();
        let start = exec.playbook.get_step("start").unwrap();
        let cursor = start.r#loop.as_ref().unwrap().cursor.as_ref().unwrap();
        let claim = CommandBuilder::new()
            .build_cursor_claim_command(12345, 67890, start, cursor, &context, 0, max_rows)
            .unwrap();

        exec.push(
            "step.enter",
            Some("start"),
            json!({"result": {"status": "ENTERED", "context": enter_context}}),
        );
        let claim_id = exec.issue(&claim);
        (exec, claim_id)
    }

    /// Append an event; `fields` may set `context`, `result` and `meta`.
    fn push(&mut self, event_type: &str, node_name: Option<&str>, fields: Value) {
        self.events.push(Event {
            event_id: self.events.len() as i64 + 1,
            execution_id: 12345,
            catalog_id: 67890,
            event_type: event_type.to_string(),
            node_name: node_name.map(str::to_string),
            status: String::new(),
            context: fields.get("context").cloned(),
            result: fields.get("result").cloned(),
            meta: fields.get("meta").cloned(),
            // Fixed epoch: the core has no clock (deterministic fixtures).
            timestamp: DateTime::from_timestamp(0, 0).unwrap(),
            parent_execution_id: None,
            attempt: None,
        });
    }

    /// Append the command's `command.issued`: its metadata plus a command id.
    fn issue(&mut self, command: &Command) -> String {
        let command_id = format!("c{}", self.events.len() + 1);
        let mut meta = command.metadata.clone().unwrap_or_else(|| json!({}));
        meta["command_id"] = json!(command_id);
        self.push(
            "command.issued",
            Some(&command.step_name),
            json!({ "meta": meta }),
        );
        command_id
    }

    fn issue_all(&mut self, commands: &[Command]) -> Vec<String> {
        commands.iter().map(|c| self.issue(c)).collect()
    }

    /// Persist the events of a pass, as the server's `engine_event_row` does.
    fn record(&mut self, pass: &OrchestrationResult) {
        for e in &pass.events_to_emit {
            let result = json!({"status": e.status, "context": e.context});
            let meta = EngineMeta::stored(e.meta.as_ref());
            self.push(
                &e.event_type,
                e.node_name.as_deref(),
                json!({"result": result, "meta": meta}),
            );
        }
    }

    fn complete(&mut self, step: &str, command_id: &str) {
        self.push(
            "command.completed",
            Some(step),
            json!({"meta": {"command_id": command_id}}),
        );
    }

    /// The worker's report of a claim: the rows on `call.done`, then completion.
    fn complete_claim(&mut self, command_id: &str, rows: Value) {
        self.push(
            "call.done",
            Some("start"),
            json!({"result": {
                "status": "COMPLETED",
                "context": {"command_id": command_id, "data": {"rows": rows}},
            }}),
        );
        self.complete("start", command_id);
    }

    /// One drive pass, triggered as a worker's completion triggers it.
    fn drive(&self) -> OrchestrationResult {
        WorkflowOrchestrator::new()
            .evaluate(&self.events, &self.playbook, Some("command.completed"))
            .unwrap()
    }
}

/// `(phase, frame, row)` of each cursor command; `row` is null for a claim.
fn cursor_commands(result: &OrchestrationResult) -> Vec<(String, i64, Option<i64>)> {
    result
        .commands
        .iter()
        .map(|c| {
            let cursor = &c.metadata.as_ref().expect("cursor metadata")["cursor"];
            (
                cursor["phase"].as_str().unwrap().to_string(),
                cursor["frame"].as_i64().unwrap(),
                cursor["row"].as_i64(),
            )
        })
        .collect()
}

fn body(frame: i64, row: i64) -> (String, i64, Option<i64>) {
    ("body".to_string(), frame, Some(row))
}

fn claim(frame: i64) -> (String, i64, Option<i64>) {
    ("claim".to_string(), frame, None)
}

fn claim_sql(command: &Command) -> &str {
    let config = command.tool.config.as_ref().unwrap();
    config["command"].as_str().unwrap()
}

fn command_steps(result: &OrchestrationResult) -> Vec<&str> {
    result
        .commands
        .iter()
        .map(|c| c.step_name.as_str())
        .collect()
}

fn step_exit(result: &OrchestrationResult) -> Option<&EventToEmit> {
    result
        .events_to_emit
        .iter()
        .find(|e| e.event_type == "step.exit")
}

#[test]
fn a_cursor_start_loop_runs_from_the_first_claim_to_the_next_step() {
    let (mut exec, claim0) = Execution::start(
        cursor_start_playbook("{ max_rows: 3, row_concurrency: 2 }"),
        json!({}),
        json!({"__cursor_loop": true}),
        3,
    );

    // The claim is in flight: an early drive neither re-claims nor completes.
    let pass = exec.drive();
    assert!(pass.commands.is_empty() && !pass.should_complete);

    // Three rows claimed: two bodies, for `row_concurrency: 2`.
    exec.complete_claim(&claim0, json!([{"id": 1}, {"id": 2}, {"id": 3}]));
    let pass = exec.drive();
    assert_eq!(cursor_commands(&pass), [body(0, 0), body(0, 1)]);
    let item = &pass.commands[1].iterator.as_ref().unwrap().item;
    assert_eq!(item, &json!({"id": 2}));
    let mut bodies = exec.issue_all(&pass.commands);

    // One finishes, which frees a slot for the third row.
    exec.complete("start", &bodies[0]);
    let pass = exec.drive();
    assert_eq!(cursor_commands(&pass), [body(0, 2)]);
    bodies.extend(exec.issue_all(&pass.commands));

    // Every row is issued but one is still running: wait.
    exec.complete("start", &bodies[1]);
    let pass = exec.drive();
    assert!(pass.commands.is_empty() && !pass.should_complete);

    // The frame is done: claim the next one.
    exec.complete("start", &bodies[2]);
    let pass = exec.drive();
    assert_eq!(cursor_commands(&pass), [claim(1)]);
    assert_eq!(claim_sql(&pass.commands[0]), "select id from q limit 3");
    assert!(step_exit(&pass).is_none());
    let claim1 = exec.issue(&pass.commands[0]);

    // Nothing left: the step exits and its `loop.done` arc fires.
    exec.complete_claim(&claim1, json!([]));
    let pass = exec.drive();
    let exit = step_exit(&pass).expect("the drain emits step.exit");
    assert_eq!(exit.node_name.as_deref(), Some("start"));
    let drained = json!({"__cursor_drained": true, "frame": 1});
    assert_eq!(exit.context, Some(drained), "the frame that found nothing");
    assert!(pass.commands.is_empty(), "the exit is routed once recorded");
    assert!(!pass.should_complete, "`after` has not run yet");
    exec.record(&pass);

    // The server drives again at once.
    let pass = exec.drive();
    assert_eq!(command_steps(&pass), ["after"]);
    assert!(!pass.should_complete, "`after` has not run yet");
    exec.record(&pass);

    // Run `after`: the execution completes.
    let after = exec.issue(&pass.commands[0]);
    exec.complete("after", &after);
    let pass = exec.drive();
    assert!(pass.commands.is_empty());
    assert!(pass.should_complete);
    assert_eq!(pass.completion_status.unwrap().status, "COMPLETED");
}

/// A first claim that finds no work drains at once.
#[test]
fn an_empty_first_claim_drains_the_loop() {
    let (mut exec, claim0) = Execution::start(
        cursor_start_playbook("{ max_rows: 3 }"),
        json!({}),
        json!({"__cursor_loop": true}),
        3,
    );
    exec.complete_claim(&claim0, json!([]));
    let pass = exec.drive();
    assert!(step_exit(&pass).is_some());
    exec.record(&pass);
    assert_eq!(command_steps(&exec.drive()), ["after"]);
}

/// Templated limits come from the `step.enter` on every later pass. The
/// recorded values differ here from what the templates render to, so a pass
/// that re-rendered them would show.
#[test]
fn recorded_frame_limits_hold_across_frames() {
    let (mut exec, claim0) = Execution::start(
        cursor_start_playbook(
            r#"{ max_rows: "{{ workload.batch }}", row_concurrency: "{{ workload.conc }}" }"#,
        ),
        json!({"batch": 50, "conc": 10}),
        json!({
            "__cursor_loop": true,
            "__cursor_frame_limits": {"max_rows": 3, "row_concurrency": 2},
        }),
        3,
    );

    let rows = json!([{"id": 1}, {"id": 2}, {"id": 3}]);
    exec.complete_claim(&claim0, rows.clone());
    let pass = exec.drive();
    assert_eq!(cursor_commands(&pass), [body(0, 0), body(0, 1)]);
    for id in exec.issue_all(&pass.commands) {
        exec.complete("start", &id);
    }
    let pass = exec.drive();
    assert_eq!(cursor_commands(&pass), [body(0, 2)]);
    let last = exec.issue(&pass.commands[0]);
    exec.complete("start", &last);

    let pass = exec.drive();
    assert_eq!(cursor_commands(&pass), [claim(1)]);
    assert_eq!(claim_sql(&pass.commands[0]), "select id from q limit 3");
    let claim1 = exec.issue(&pass.commands[0]);
    exec.complete_claim(&claim1, rows);
    let pass = exec.drive();
    assert_eq!(cursor_commands(&pass), [body(1, 0), body(1, 1)]);
}

// ---------------------------------------------------------------------------
// Wiring guards. `execute_one` needs an `AppState` and a database, so the order
// of its calls is read from the source.
// ---------------------------------------------------------------------------

const EXECUTE: &str = include_str!("../src/handlers/execute.rs");

/// The code of one top-level function: signature to closing brace, with comment
/// lines dropped so prose naming a call cannot satisfy a guard.
fn function(signature: &str) -> String {
    let body = &EXECUTE[position(EXECUTE, signature)..];
    body[..position(body, "\n}\n")]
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
fn the_start_step_is_planned_before_anything_is_written() {
    let body = function("pub(crate) async fn execute_one(");
    let plan = position(&body, "plan_initial_dispatch(");
    let pin = position(&body, "insert_pin(");
    let started = position(&body, "emit_playbook_started_event(");
    let dispatch = position(&body, "dispatch_initial_plan(");
    assert!(
        plan < pin && pin < started && started < dispatch,
        "a start step that cannot be planned must be refused before the pin and \
         `playbook_started` exist, or it leaves an execution RUNNING forever"
    );
}

/// A claimed key answers the retry with "duplicate", so a request refused with
/// a 4xx must not have claimed it: there is no execution to point at.
#[test]
fn a_refused_request_leaves_its_dedup_key_unclaimed() {
    let body = function("pub(crate) async fn execute_one(");
    assert_eq!(body.matches("claim(").count(), 1);
    let claim = position(&body, "claim(");
    for refusal in [
        "resolve_catalog(",
        "parse_playbook(",
        "plan_initial_dispatch(",
    ] {
        let call = position(&body, refusal);
        assert!(call < claim, "`{refusal}` can refuse after the claim");
        let statement = &body[call..];
        let statement = &statement[..position(statement, ";")];
        assert!(
            statement.ends_with('?'),
            "`{refusal}` must return its error before the claim"
        );
    }
    let pin = position(&body, "insert_pin(");
    let started = position(&body, "emit_playbook_started_event(");
    assert!(
        claim < pin && claim < started,
        "a duplicate must be collapsed before it writes a pin or an event"
    );
}

/// Every command holds a copy of the whole `loop.in` array, so a parallel loop
/// must never have more than one in memory.
#[test]
fn start_loop_commands_are_built_and_persisted_one_at_a_time() {
    let body = function("async fn dispatch_initial_plan(");
    let arm = &body[position(&body, "InitialPlan::Loop(")..];
    let arm = &arm[..position(arm, "InitialPlan::Cursor {")];
    let each = position(arm, "for index in 0..start_loop.dispatch_count()");
    let build = position(arm, "start_loop.build_command(");
    let persist = position(arm, "persist_engine_command(");
    assert!(each < build && build < persist);

    let planner = function("\nfn plan_initial_dispatch(");
    for code in [planner.as_str(), arm] {
        for keeps in ["Vec<", "Vec::", "vec![", ".push("] {
            assert!(!code.contains(keeps), "commands kept with `{keeps}`");
        }
    }
}

#[test]
fn planning_has_no_side_effects() {
    let body = function("\nfn plan_initial_dispatch(");
    for effect in ["AppState", ".await", "snowflake", "emit_event", "persist_"] {
        assert!(!body.contains(effect), "the planner uses `{effect}`");
    }
}

#[test]
fn cursor_mode_is_settled_before_loop_in_is_resolved() {
    let body = function("\nfn plan_initial_dispatch(");
    assert!(
        position(&body, "LoopMode::Cursor") < position(&body, "resolve_start_loop_items("),
        "a cursor loop has no `in:`; resolving it first refuses the playbook"
    );
}

#[test]
fn the_cursor_enter_and_claim_are_one_write() {
    let body = function("async fn dispatch_initial_plan(");
    let arm = &body[position(&body, "InitialPlan::Cursor {")..];
    let arm = &arm[..position(arm, "return Ok(")];
    assert_eq!(arm.matches("persist_engine_commands_batch(").count(), 1);
    assert!(arm.contains("vec![enter]"));
    assert!(
        !arm.contains("emit_event"),
        "a separate `step.enter` write could be lost while the claim is issued"
    );
}
