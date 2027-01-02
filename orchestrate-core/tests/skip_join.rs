//! A walk through guard-skipped steps must respect the join barrier.
//!
//! Every case runs the real core over several drives: complete a command,
//! evaluate, persist what was emitted the way the server does, repeat.
//! `HashMap` order differs per rebuilt state, so each case runs [`RUNS`] times.
//! Every drive also checks that a JSON round trip of the state gives the same
//! result, that folding event by event gives the same state as folding the log,
//! and that driving again without new events emits nothing.

use noetl_orchestrate_core::{
    event::Event,
    orchestrator::{EventToEmit, OrchestrationResult, WorkflowOrchestrator},
    playbook::Playbook,
    state::{canonical_state_digest, WorkflowState},
    EngineMeta,
};
use serde_json::{json, Value};

const RUNS: usize = 50;
const SKIP: &str = "    when: \"{{ false }}\"\n";

/// An issued command: step, command id, `command.issued` meta.
type Issued = (String, String, Value);

struct Sim {
    playbook: Playbook,
    events: Vec<Event>,
    running: Vec<Issued>,
    /// `run(x)`, `done(x)`, `skip(x)`, `enter(x)` and the terminal status.
    log: Vec<String>,
    /// Context of the last command issued per step.
    contexts: Vec<(String, Value)>,
    terminal: bool,
    /// The state kept between drives, as the server's cache does.
    cached: Option<WorkflowState>,
}

impl Sim {
    /// `start` is running. As on the server, a plain entry step gets no
    /// `step.enter`, only a command.
    fn new(workflow: &str) -> Self {
        let yaml = format!(
            "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata: {{name: t, path: t}}\nworkflow:\n{workflow}"
        );
        let mut sim = Sim {
            playbook: serde_yaml::from_str(&yaml).unwrap_or_else(|e| panic!("{e}\n{yaml}")),
            events: vec![],
            running: vec![],
            log: vec![],
            contexts: vec![],
            terminal: false,
            cached: None,
        };
        sim.push("playbook_started", None, Value::Null, Value::Null);
        sim.issue("start", Value::Null);
        sim
    }

    fn push(&mut self, kind: &str, step: Option<&str>, result: Value, meta: Value) {
        let id = self.events.len() as i64 + 1;
        self.events.push(Event {
            event_id: id,
            execution_id: 1,
            catalog_id: 1,
            event_type: kind.into(),
            node_name: step.map(Into::into),
            status: String::new(),
            context: None,
            result: Some(result).filter(|v| !v.is_null()),
            meta: Some(meta).filter(|v| !v.is_null()),
            timestamp: chrono::DateTime::from_timestamp(id, 0).unwrap(),
            parent_execution_id: None,
            attempt: None,
        });
        let event = self.events.last().unwrap();
        let cached = self.cached.get_or_insert_with(|| WorkflowState::new(1, 1));
        cached.apply_event(event);
    }

    fn issue(&mut self, step: &str, metadata: Value) {
        let id = format!("c{}", self.events.len() + 1);
        let mut meta = metadata;
        if !meta.is_object() {
            meta = json!({});
        }
        meta["command_id"] = json!(id);
        self.push("command.issued", Some(step), Value::Null, meta.clone());
        self.running.push((step.into(), id, meta));
    }

    fn state(&self) -> WorkflowState {
        WorkflowState::from_events(&self.events).unwrap()
    }

    fn evaluate(&self, trigger: Option<&str>) -> Result<OrchestrationResult, String> {
        WorkflowOrchestrator::new()
            .evaluate(&self.events, &self.playbook, trigger)
            .map_err(|e| e.to_string())
    }

    /// Store an emitted event the way the server does.
    fn store(&mut self, event: &EventToEmit) {
        let mut stored = json!({ "status": event.status });
        if let Some(context @ Value::Object(_)) = &event.context {
            stored["context"] = context.clone();
        }
        let meta = EngineMeta::stored(event.meta.as_ref());
        // The server reads these two from `meta` for purposes of its own.
        assert!(meta.get("attempt").is_none() && meta.get("command_id").is_none());
        let step = event.node_name.as_deref();
        self.push(&event.event_type, step, stored, meta);
        match event.event_type.as_str() {
            "step.skipped" => self.log.push(format!("skip({})", step.unwrap())),
            "step.enter" => self.log.push(format!("enter({})", step.unwrap())),
            _ => {}
        }
    }

    /// One drive; persists what it emits. Returns whether it emitted anything.
    fn drive(&mut self) -> bool {
        let trigger = Some("command.completed");
        let result = self.evaluate(trigger).unwrap();

        let state = self.state();
        assert_eq!(state.flow_fault(), None);
        assert_eq!(
            canonical_state_digest(&state),
            canonical_state_digest(self.cached.as_ref().unwrap()),
            "folding event by event differs from folding the log"
        );
        // The server and the plug-in exchange the state as JSON.
        let wire = serde_json::to_string(&state).unwrap();
        let mut restored: WorkflowState = serde_json::from_str(&wire).unwrap();
        let latest = self.events.last().map(|e| e.timestamp);
        let again = WorkflowOrchestrator::new()
            .evaluate_state(&mut restored, latest, &self.playbook, trigger)
            .unwrap();
        assert_eq!(
            serde_json::to_value(&result).unwrap(),
            serde_json::to_value(&again).unwrap(),
            "a restored state must drive the same way"
        );

        let mut exited = false;
        for event in &result.events_to_emit {
            self.store(event);
            exited |= event.event_type == "step.exit";
        }
        for command in &result.commands {
            let step = command.step_name.as_str();
            self.log.push(format!("run({step})"));
            self.contexts.push((
                step.to_string(),
                serde_json::to_value(&command.context).unwrap(),
            ));
            self.issue(step, command.metadata.clone().unwrap_or(Value::Null));
        }
        if result.should_complete {
            self.terminal = true;
            let status = result.completion_status.unwrap().status;
            if status == "COMPLETED" {
                assert!(
                    self.running.is_empty(),
                    "completed with commands outstanding: {:?}",
                    self.log
                );
            }
            self.log.push(status);
        } else if exited && result.commands.is_empty() {
            // No worker will report back, so the server drives again at once.
            self.drive();
        } else if !exited {
            for trigger in [trigger, None, Some("ctx.updated")] {
                let extra = self.evaluate(trigger).unwrap();
                assert!(
                    extra.events_to_emit.is_empty()
                        && extra.commands.is_empty()
                        && !extra.should_complete,
                    "a drive without new events did something: {:?} then {extra:?}",
                    self.log
                );
            }
        }
        !result.events_to_emit.is_empty() || !result.commands.is_empty()
    }

    /// Record the end of one running command of `step`, without driving.
    fn settle(&mut self, step: &str, kind: &str) {
        let at = self
            .running
            .iter()
            .position(|r| r.0 == step)
            .unwrap_or_else(|| panic!("{step} is not running: {:?}", self.log));
        let (_, _, meta) = self.running.remove(at);
        self.push(kind, Some(step), json!({ "ok": true }), meta);
        self.log.push(format!("done({step})"));
    }

    fn done(&mut self, step: &str) {
        self.settle(step, "command.completed");
        self.drive();
    }

    /// Complete `order`, then whatever else gets issued, until the end.
    fn finish(mut self, order: &[&str]) -> Self {
        for step in order {
            self.done(step);
        }
        while !self.terminal {
            assert!(self.log.len() < 200, "runs on and on: {:?}", self.log);
            if let Some((step, ..)) = self.running.first().cloned() {
                self.done(&step);
            } else if !self.drive() && !self.terminal {
                // An empty loop issues no command; its successor comes from
                // the poller's drive. Anything else here is a hang.
                panic!("hung: {:?}", self.log);
            }
        }
        self
    }

    fn count(&self, entry: &str) -> usize {
        self.log.iter().filter(|l| *l == entry).count()
    }

    fn at(&self, entry: &str) -> usize {
        self.log
            .iter()
            .position(|l| l == entry)
            .unwrap_or_else(|| panic!("no {entry} in {:?}", self.log))
    }

    /// `step` ran once, after all of `after` finished, and the run completed.
    fn ran_once_after(&self, step: &str, after: &[&str]) {
        assert_eq!(self.count(&format!("run({step})")), 1, "{:?}", self.log);
        assert_eq!(self.count(&format!("enter({step})")), 1, "{:?}", self.log);
        for a in after {
            assert!(
                self.at(&format!("done({a})")) < self.at(&format!("run({step})")),
                "{step} before {a}: {:?}",
                self.log
            );
        }
        assert_eq!(self.log.last().unwrap(), "COMPLETED", "{:?}", self.log);
    }

    /// The context the (only) command of `step` was built from.
    fn context(&self, step: &str) -> &Value {
        &self.contexts.iter().find(|c| c.0 == step).unwrap().1
    }

    /// What each completion of `step` chose, as arc positions.
    fn routes(&self, step: &str) -> Vec<Vec<u64>> {
        let routed = |e: &Event| Some(e.result.as_ref()?["context"].get("routed")?.clone());
        let arcs = |r: &Value| -> Vec<u64> {
            let arcs = r["arcs"].as_array().unwrap();
            arcs.iter().map(|a| a["arc"].as_u64().unwrap()).collect()
        };
        let all = self.events.iter().filter_map(routed);
        all.filter(|r| r["step"] == step)
            .map(|r| arcs(&r))
            .collect()
    }

    /// The `meta.flow` of every event of this kind and step.
    fn stamps(&self, kind: &str, step: Option<&str>) -> Vec<&Value> {
        self.events
            .iter()
            .filter(|e| e.event_type == kind && e.node_name.as_deref() == step)
            .filter_map(|e| e.meta.as_ref()?.get("flow"))
            .collect()
    }

    fn skip_events(&self, step: &str) -> Vec<&Value> {
        self.events
            .iter()
            .filter(|e| e.event_type == "step.skipped" && e.node_name.as_deref() == Some(step))
            .map(|e| e.result.as_ref().unwrap())
            .collect()
    }
}

fn step(name: &str, extra: &str) -> String {
    format!("  - step: {name}\n    tool: {{kind: python, code: \"result = {{}}\"}}\n{extra}")
}

fn skipped(name: &str, extra: &str) -> String {
    step(name, &format!("{SKIP}{extra}"))
}

/// Unconditional `next`, to all of `targets`.
fn to(targets: &[&str]) -> String {
    format!("    next: [{}]\n", targets.join(", "))
}

/// A router; `arcs` is the YAML of its arcs.
fn router(mode: &str, arcs: &str) -> String {
    format!("    next: {{spec: {{mode: {mode}}}, arcs: [{arcs}]}}\n")
}

/// Exclusive router that takes `taken`, leaving an unmatched arc to `dead`.
fn takes(taken: &str, dead: &str) -> String {
    router("exclusive", &format!("{{step: {taken}}}, {{step: {dead}}}"))
}

fn repeat(f: impl Fn()) {
    for _ in 0..RUNS {
        f();
    }
}

/// `start -> [a, b]`, `a` guard-skipped into `j`, `b -> j`.
fn skip_into_join(join: &str) -> String {
    step("start", &to(&["a", "b"]))
        + &*skipped("a", &to(&["j"]))
        + &*step("b", &to(&["j"]))
        + &*step("j", join)
}

/// `b` leaves for `k`, so only the walk through `a` can start `j`. While `b`
/// runs, its route `u -> j` is still possible and `j` waits.
fn sibling_leaves() -> String {
    step("b", &takes("k", "u")) + &*step("u", &to(&["j"])) + &*step("k", "")
}

// ---- barrier ----

#[test]
fn skip_into_join_waits_for_the_running_sibling() {
    repeat(|| {
        let sim = Sim::new(&skip_into_join("")).finish(&["start", "b"]);
        sim.ran_once_after("j", &["b"]);
        assert_eq!(sim.context("j")["b"]["ok"], json!(true));
    });
}

#[test]
fn skip_mid_branch_waits_in_both_completion_orders() {
    let wf = step("start", &to(&["a", "b"]))
        + &*step("a", &to(&["s"]))
        + &*skipped("s", &to(&["j"]))
        + &*step("b", &to(&["j"]))
        + &*step("j", "");
    for order in [["start", "a", "b"], ["start", "b", "a"]] {
        repeat(|| {
            let sim = Sim::new(&wf).finish(&order);
            sim.ran_once_after("j", &["a", "b"]);
            assert_eq!(sim.context("j")["b"]["ok"], json!(true));
        });
    }
}

#[test]
fn two_skips_in_a_row_wait_for_a_longer_branch() {
    let wf = step("start", &to(&["a", "b"]))
        + &*skipped("a", &to(&["s"]))
        + &*skipped("s", &to(&["j"]))
        + &*step("b", &to(&["c"]))
        + &*step("c", &to(&["j"]))
        + &*step("j", "");
    repeat(|| {
        let sim = Sim::new(&wf).finish(&["start", "b", "c"]);
        sim.ran_once_after("j", &["b", "c"]);
        assert_eq!(sim.skip_events("s"), [&json!({"status": "SKIPPED"})]);
        assert_eq!(
            sim.stamps("step.skipped", Some("s"))[0]["op"]["data"],
            json!({
                "land": {"step": "s", "inputs": [[2, 0]]},
                "route": [["start", 0], ["a", 0]],
                "next": {"arc": 0, "to": "j"},
            })
        );
    });
}

#[test]
fn all_branches_skipped_run_the_join_once() {
    let same_drive = step("start", &to(&["a", "b"]))
        + &*skipped("a", &to(&["j"]))
        + &*skipped("b", &to(&["j"]))
        + &*step("j", "");
    let across_drives = step("start", &to(&["x", "y"]))
        + &*step("x", &to(&["a"]))
        + &*step("y", &to(&["b"]))
        + &*skipped("a", &to(&["j"]))
        + &*skipped("b", &to(&["j"]))
        + &*step("j", "");
    repeat(|| {
        Sim::new(&same_drive)
            .finish(&["start"])
            .ran_once_after("j", &["start"]);
        for order in [["start", "x", "y"], ["start", "y", "x"]] {
            Sim::new(&across_drives)
                .finish(&order)
                .ran_once_after("j", &["x", "y"]);
        }
    });
}

#[test]
fn join_guard_is_read_after_the_barrier() {
    let passes = skip_into_join("    when: \"{{ b.ok }}\"\n");
    let fails = step("start", &to(&["a", "b"]))
        + &*skipped("a", &to(&["j"]))
        + &*step("b", &to(&["j"]))
        + &*skipped("j", &to(&["t"]))
        + &*step("t", "");
    repeat(|| {
        Sim::new(&passes)
            .finish(&["start", "b"])
            .ran_once_after("j", &["b"]);
        let sim = Sim::new(&fails).finish(&["start", "b"]);
        assert_eq!(sim.count("skip(j)"), 1);
        assert!(sim.at("done(b)") < sim.at("skip(j)"));
        sim.ran_once_after("t", &["b"]);
    });
}

#[test]
fn join_that_is_a_loop_is_entered_once() {
    for (spec, commands) in [
        (
            "{in: \"[1,2]\", iterator: n, spec: {mode: parallel}}",
            2,
        ),
        (
            "{in: \"[1,2]\", iterator: n, spec: {mode: sequential}}",
            2,
        ),
        ("{in: \"[]\", iterator: n}", 0),
        (
            "{iterator: n, cursor: {kind: postgres, auth: x, claim: \"select 1\"}, spec: {mode: cursor}}",
            1,
        ),
    ] {
        for a in [SKIP, ""] {
            let wf = step("start", &to(&["a", "b"]))
                + &*step("a", &format!("{a}{}", to(&["j"])))
                + &*step("b", &to(&["j"]))
                + &*step("j", &format!("    loop: {spec}\n{}", to(&["k"])))
                + &*step("k", "");
            let order: &[&str] = if a == SKIP {
                &["start", "b"]
            } else {
                &["start", "a", "b"]
            };
            repeat(|| {
                let sim = Sim::new(&wf).finish(order);
                assert_eq!(sim.count("enter(j)"), 1, "{spec}: {:?}", sim.log);
                assert_eq!(sim.count("run(j)"), commands, "{spec}: {:?}", sim.log);
                assert!(sim.at("done(b)") < sim.at("enter(j)"));
                sim.ran_once_after("k", &["b"]);
            });
        }
    }
}

// ---- release when the sibling does not select the join ----

#[test]
fn join_is_released_when_the_sibling_cannot_reach_it_any_more() {
    let start_and_a = step("start", &to(&["a", "b"])) + &*skipped("a", &to(&["j"]));
    let elsewhere = start_and_a.clone() + &*sibling_leaves() + &*step("j", "");
    let unmatched =
        start_and_a.clone() + &*step("b", &takes("k", "j")) + &*step("k", "") + &*step("j", "");
    let no_match = start_and_a
        + &*step("b", &to(&["c"]))
        + &*skipped(
            "c",
            &router("exclusive", "{step: j, when: \"{{ false }}\"}"),
        )
        + &*step("j", "");
    repeat(|| {
        for wf in [&elsewhere, &unmatched, &no_match] {
            Sim::new(wf)
                .finish(&["start", "b"])
                .ran_once_after("j", &["b"]);
        }
    });
}

#[test]
fn untaken_two_step_branch_does_not_block_the_join() {
    for a in [SKIP, ""] {
        let wf = step("start", &takes("a", "q"))
            + &*step("a", &format!("{a}{}", to(&["j"])))
            + &*step("q", &to(&["v"]))
            + &*step("v", &to(&["j"]))
            + &*step("j", "");
        repeat(|| {
            Sim::new(&wf)
                .finish(&["start"])
                .ran_once_after("j", &["start"]);
        });
    }
}

#[test]
fn unmatched_arc_does_not_skip_a_join_another_branch_selects() {
    let wf = step(
        "start",
        &router(
            "inclusive",
            "{step: a}, {step: j, when: \"{{ false }}\"}, {step: b}",
        ),
    ) + &*skipped("a", &to(&["j"]))
        + &*step("b", &to(&["j"]))
        + &*step("j", "");
    repeat(|| {
        let sim = Sim::new(&wf).finish(&["start", "b"]);
        sim.ran_once_after("j", &["b"]);
        assert_eq!(sim.count("skip(j)"), 0);
    });
}

#[test]
fn two_parked_joins_in_sequence() {
    // j1 is skipped once released, and its walk parks again at j2.
    let wf = step("start", &to(&["a", "b", "c"]))
        + &*skipped("a", &to(&["j1"]))
        + &*step("b", &to(&["j1"]))
        + &*skipped("j1", &to(&["j2"]))
        + &*step("c", &to(&["j2"]))
        + &*step("j2", "");
    for order in [["start", "b", "c"], ["start", "c", "b"]] {
        repeat(|| {
            let sim = Sim::new(&wf).finish(&order);
            assert_eq!(sim.count("skip(j1)"), 1);
            sim.ran_once_after("j2", &["b", "c"]);
        });
    }
}

// ---- the recorded route ----

#[test]
fn recorded_route_survives_changed_conditions() {
    // The skipped step's own routing would change once `b` is done.
    let skipped_step = step("start", &to(&["a", "b"]))
        + &*skipped(
            "a",
            &router(
                "exclusive",
                "{step: j, when: \"{{ b is undefined }}\"}, {step: other}",
            ),
        )
        + &*sibling_leaves()
        + &*step("j", "")
        + &*step("other", "");
    // The completed source's arc into the skipped step stops matching.
    let source = step(
        "start",
        &router(
            "inclusive",
            "{step: a, when: \"{{ b is undefined }}\"}, {step: b}",
        ),
    ) + &*skipped("a", &to(&["j"]))
        + &*sibling_leaves()
        + &*step("j", "");
    repeat(|| {
        for wf in [&skipped_step, &source] {
            let sim = Sim::new(wf).finish(&["start", "b"]);
            sim.ran_once_after("j", &["b"]);
            assert_eq!(sim.count("run(other)"), 0);
        }
    });
}

#[test]
fn args_and_set_of_every_hop_reach_the_join() {
    let wf = step(
        "start",
        &router("inclusive", "{step: a, set: {ctx.x: 1}}, {step: b}"),
    ) + &*skipped("a", &router("exclusive", "{step: c, set: {ctx.y: 2}}"))
        + &*skipped("c", "    next: [{step: d, args: {w: 5}}]\n")
        + &*skipped(
            "d",
            &router("exclusive", "{step: j, set: {ctx.z: \"{{ x + y + w }}\"}}"),
        )
        + &*sibling_leaves()
        + &*step("j", "");
    repeat(|| {
        let sim = Sim::new(&wf).finish(&["start", "b"]);
        sim.ran_once_after("j", &["b"]);
        let ctx = sim.context("j");
        assert_eq!(
            json!([ctx["x"], ctx["y"], ctx["w"], ctx["z"]]),
            json!([1, 2, 5, 8])
        );
    });
}

/// `set:` on the arc into a waiting join is rendered when the join is
/// released, whether the arc's source ran or was skipped.
#[test]
fn set_across_the_wait_is_the_same_for_executed_and_skipped_sources() {
    let set = "{step: j, set: {\
        ctx.phase: \"{{ 'late' if b is defined else 'early' }}\", ctx.go: \"{{ b.ok }}\"}}";
    for (guard, runs) in [
        ("", true),
        ("    when: \"{{ go and phase == 'late' }}\"\n", true),
        ("    when: \"{{ phase == 'early' }}\"\n", false),
    ] {
        for a in [SKIP, ""] {
            let wf = step("start", &to(&["a", "b"]))
                + &*step("a", &format!("{a}{}", router("exclusive", set)))
                + &*sibling_leaves()
                + &*step("j", guard);
            let order: &[&str] = if a == SKIP {
                &["start", "b"]
            } else {
                &["start", "a", "b"]
            };
            repeat(|| {
                let sim = Sim::new(&wf).finish(order);
                if runs {
                    sim.ran_once_after("j", &["b"]);
                    let ctx = sim.context("j");
                    assert_eq!(json!([ctx["phase"], ctx["go"]]), json!(["late", true]));
                } else {
                    assert_eq!((sim.count("skip(j)"), sim.count("run(j)")), (1, 0));
                }
            });
        }
    }
}

#[test]
fn the_parked_walk_wins_over_later_arrivals() {
    let v = |n: i32| router("exclusive", &format!("{{step: j, set: {{ctx.v: {n}}}}}"));
    // `b` arrives directly, or through its own skip; both sort before `a`.
    let direct = step("start", &to(&["b", "a"]))
        + &*step("b", &v(2))
        + &*skipped("a", &v(1))
        + &*step("j", "");
    let through_skip = step("start", &to(&["b", "a"]))
        + &*step("b", &to(&["c"]))
        + &*skipped("c", &v(2))
        + &*skipped("a", &v(1))
        + &*step("j", "");
    // `c` parks a drive after `a`, and both wait for `d`.
    let both_parked = step("start", &to(&["b", "a", "d"]))
        + &*step("b", &to(&["c"]))
        + &*skipped("c", &v(2))
        + &*skipped("a", &v(1))
        + &*step("d", &to(&["j"]))
        + &*step("j", "");
    repeat(|| {
        for (wf, order) in [
            (&direct, &["start", "b"][..]),
            (&through_skip, &["start", "b"]),
            (&both_parked, &["start", "b", "d"]),
        ] {
            let sim = Sim::new(wf).finish(order);
            sim.ran_once_after("j", &order[1..]);
            assert_eq!(sim.context("j")["v"], json!(1), "{:?}", sim.log);
        }
    });
}

#[test]
fn walk_released_from_one_join_does_not_displace_the_winner_of_the_next() {
    let v = |n: i32| router("exclusive", &format!("{{step: j2, set: {{ctx.v: {n}}}}}"));
    // `c` parks at `j2` first. `b` then releases `j1`, whose walk gets to
    // `j2` later, although `a` and `j1` come before `c` in the playbook.
    let wf = |c_or_d: &str| {
        step("start", &to(&["a", "b", "c", "d"]))
            + &*skipped("a", &to(&["j1"]))
            + &*step("b", &to(&["j1"]))
            + &*skipped("j1", &v(1))
            + &*skipped("c", &v(2))
            + &*step("d", c_or_d)
            + &*step("j2", "    when: \"{{ v == 2 }}\"\n")
    };
    let (on_dispatch, parked_again) = (wf(""), wf(&to(&["j2"])));
    repeat(|| {
        for wf in [&on_dispatch, &parked_again] {
            for order in [["start", "b", "d"], ["start", "d", "b"]] {
                let sim = Sim::new(wf).finish(&order);
                sim.ran_once_after("j2", &["b"]);
                assert_eq!(sim.context("j2")["v"], json!(2), "{:?}", sim.log);
            }
        }
    });
}

// ---- persistence ----

#[test]
fn every_decision_is_stored_once_with_its_place_in_the_order() {
    let mut sim = Sim::new(&skip_into_join(""));
    // Nothing changes for an execution that has not routed yet.
    let before = serde_json::to_string(&sim.state()).unwrap();
    assert!(!before.contains("flow") && !before.contains("visit"));
    sim.done("start");
    sim.done("b");
    let stored: Vec<(&str, &Value, &Value)> = sim
        .events
        .iter()
        .filter(|e| e.meta.as_ref().is_some_and(|m| m.get("flow").is_some()))
        .map(|e| {
            let (result, meta) = (e.result.as_ref(), e.meta.as_ref());
            (e.event_type.as_str(), result.unwrap(), meta.unwrap())
        })
        .collect();
    let meta = |seq: u64, op: Value| json!({"emitted_by": "orchestrator", "flow": {"v": 1, "seq": seq, "op": op}});
    let route = |step: &str, visit: u64, gen: u64, arcs: Value| {
        json!({"status": "CONTEXT", "context": {"step": step, "gen": gen, "routed": {
            "step": step, "visit": visit, "gen": gen, "arcs": arcs
        }}})
    };
    let (skipped, entered) = (json!({"status": "SKIPPED"}), json!({"status": "ENTERED"}));
    assert_eq!(
        stored,
        [
            (
                "ctx.updated",
                &route(
                    "start",
                    0,
                    3,
                    json!([{"arc": 0, "to": "a"}, {"arc": 1, "to": "b"}])
                ),
                &meta(1, json!({"kind": "route"})),
            ),
            (
                "step.skipped",
                &skipped,
                &meta(
                    2,
                    json!({"kind": "walk", "data": {
                        "land": {"step": "a", "inputs": [[0, 0]]},
                        "route": [["start", 0]],
                        "next": {"arc": 0, "to": "j"},
                    }})
                ),
            ),
            (
                "step.enter",
                &entered,
                &meta(
                    3,
                    json!({"kind": "enter", "data": {"step": "b", "inputs": [[0, 1]]}})
                ),
            ),
            (
                "ctx.updated",
                &route("b", 3, 8, json!([{"arc": 0, "to": "j"}])),
                &meta(4, json!({"kind": "route"})),
            ),
            // `j` takes both arcs, the one that came first in front.
            (
                "step.enter",
                &entered,
                &meta(
                    5,
                    json!({"kind": "enter", "data": {"step": "j", "inputs": [[2, 0], [3, 0]]}})
                ),
            ),
        ]
    );
    // Commands say which visit issued them; `start` is implied.
    let issued = sim
        .events
        .iter()
        .filter(|e| e.event_type == "command.issued");
    let visits: Vec<Option<u64>> = issued
        .map(|e| e.meta.as_ref()?.get("flow_visit")?.as_u64())
        .collect();
    assert_eq!(visits, [None, Some(3), Some(5)]);
}

/// A log whose control flow was damaged is refused, not guessed at.
#[test]
fn damaged_control_flow_stops_the_playbook() {
    let stamped = |e: &Event| e.meta.as_ref().is_some_and(|m| m.get("flow").is_some());
    let edit = |at: usize, change: &dyn Fn(&mut Value)| {
        let mut sim = Sim::new(&skip_into_join(""));
        sim.done("start");
        sim.done("b");
        let event = sim.events.iter_mut().filter(|e| stamped(e)).nth(at);
        change(event.unwrap().meta.as_mut().unwrap());
        sim
    };
    let op = |at: usize, path: &'static str, to: Value| {
        edit(at, &move |meta| {
            *meta.pointer_mut(path).unwrap_or_else(|| panic!("{path}")) = to.clone();
        })
    };
    for (what, sim) in [
        ("version", op(0, "/flow/v", json!(2))),
        ("gap", op(1, "/flow/seq", json!(7))),
        ("repeated number", op(1, "/flow/seq", json!(1))),
        ("unknown kind", op(1, "/flow/op/kind", json!("jump"))),
        ("other kind", op(1, "/flow/op", json!({"kind": "route"}))),
        ("step", op(1, "/flow/op/data/land/step", json!("b"))),
        ("route", op(1, "/flow/op/data/route", json!([["start", 1]]))),
        ("route end", op(1, "/flow/op/data/next/to", json!("b"))),
        ("arc", op(1, "/flow/op/data/next/arc", json!(3))),
        (
            "unchosen input",
            op(2, "/flow/op/data/inputs", json!([[0, 2]])),
        ),
        ("used input", op(2, "/flow/op/data/inputs", json!([[0, 0]]))),
        (
            "missing input",
            op(4, "/flow/op/data/inputs", json!([[2, 0]])),
        ),
        (
            "input order",
            op(4, "/flow/op/data/inputs", json!([[3, 0], [2, 0]])),
        ),
        (
            "no stamp",
            edit(2, &|meta| {
                drop(meta.as_object_mut().unwrap().remove("flow"))
            }),
        ),
    ] {
        for trigger in [Some("command.completed"), None] {
            let error = sim.evaluate(trigger).err();
            assert!(error.is_some(), "{what} was accepted");
        }
    }
    // A stamp without the engine's mark is not one.
    let forged = edit(0, &|meta| meta["emitted_by"] = json!("worker"));
    assert!(forged.evaluate(None).is_err());
}

/// What a worker or a playbook writes is never taken for a decision.
#[test]
fn only_the_engine_decides() {
    let mut sim = Sim::new(&skip_into_join(""));
    sim.done("start");
    let before = sim.state().flow;
    let stamp = json!({"flow": {"v": 1, "seq": 4, "op": {"kind": "enter", "data":
        {"step": "j", "inputs": [[2, 0]]}}}});
    let routed = json!({"status": "CONTEXT", "context": {"values": {"routed": {
        "step": "b", "visit": 3, "gen": 1, "arcs": []}}}});
    sim.push("step.enter", Some("j"), Value::Null, stamp.clone());
    sim.push("ctx.updated", None, routed, stamp);
    let after = sim.state().flow;
    assert_eq!(before.unwrap().facts, after.unwrap().facts);
    sim.finish(&["b"]).ran_once_after("j", &["b"]);
}

/// Before routing was recorded, where the log of an unfinished playbook stood
/// could only be guessed. Such a playbook has to finish on the old version.
#[test]
fn an_older_log_in_the_middle_is_refused() {
    let mut sim = Sim::new(&skip_into_join(""));
    sim.done("start");
    for event in &mut sim.events {
        event.meta = None;
    }
    let error = sim.evaluate(Some("command.completed")).unwrap_err();
    assert!(error.contains("older server version"), "{error}");
    // While only `start` has run there is nothing to guess.
    let mut sim = Sim::new(&skip_into_join(""));
    sim.settle("start", "command.completed");
    for event in &mut sim.events {
        event.meta = None;
    }
    assert!(sim.evaluate(Some("command.completed")).is_ok());
}

/// The server folds the tail of the log again over a snapshot that has it, and
/// a snapshot can be taken anywhere.
#[test]
fn a_snapshot_and_any_tail_give_the_same_state() {
    for (wf, order) in [
        (reskipped_holder(), &REVISITS[..]),
        (shared_exit(), &["start", "r", "r", "b"]),
        (
            diamond_in_a_loop(),
            &["start", "b", "h", "q", "p", "j", "h"],
        ),
    ] {
        let mut sim = Sim::new(&wf);
        for name in order {
            sim.done(name);
        }
        let whole = canonical_state_digest(&sim.state());
        for cut in 1..=sim.events.len() {
            let snapshot = WorkflowState::from_events(&sim.events[..cut]).unwrap();
            let snapshot = serde_json::to_value(&snapshot).unwrap();
            for from in 0..=cut {
                let mut state: WorkflowState = serde_json::from_value(snapshot.clone()).unwrap();
                for event in &sim.events[from..] {
                    state.apply_event(event);
                }
                assert_eq!(state.flow_fault(), None, "cut {cut}, from {from}");
                let state = canonical_state_digest(&state);
                assert_eq!(state, whole, "cut {cut}, from {from}\n{wf}");
            }
        }
    }
}

/// A playbook may pass anything to a step as `args`. Whatever it passes under
/// a name like the record's, on an arc taken or not, a parked walk goes on.
#[test]
fn args_that_look_like_the_record_do_not_hide_it() {
    const ROUTE: &str = "[[start, 0], [a, 0]]";
    let args = format!(
        "{{__skip_route: {ROUTE}, parked: {{step: k, route: {ROUTE}}}, routed: {{step: b, arcs: [1]}}, branch_ended: true}}"
    );
    let inclusive = "    spec: {next_mode: inclusive}\n";
    let taken = format!("    next: [{{step: a, args: {args}}}, {{step: b}}]\n{inclusive}");
    let rest = skipped("a", &to(&["j"])) + &*sibling_leaves() + &*step("j", "");
    let on_the_arc = step("start", &taken) + &*rest;
    let elsewhere = step("start", &to(&["a", "b"]))
        + &*rest
        + &*step("never", &format!("    next: [{{step: a, args: {args}}}]\n"));
    repeat(|| {
        for wf in [&on_the_arc, &elsewhere] {
            let mut sim = Sim::new(wf);
            sim.done("start");
            assert_eq!(sim.state().flow.unwrap().facts.len(), 3);
            sim.finish(&["b", "k"]).ran_once_after("j", &["b"]);
        }
    });
}

/// `args` are stored on `step.skipped` as the playbook gives them. They are
/// never read back as a route.
#[test]
fn old_args_under_the_route_key_start_nothing() {
    for (forged, a_next) in [
        ("[[a, 1]]", takes("k", "j")),
        ("[[start, 0], [a, 1]]", takes("k", "j")),
        (
            "[[start, 0], [a, 0]]",
            router("exclusive", "{step: j, when: \"{{ false }}\"}"),
        ),
        // `u` never ran.
        ("[[u, 0], [a, 1]]", takes("k", "j")),
    ] {
        let wf = step(
            "start",
            &format!("    next: [{{step: a, args: {{__skip_route: {forged}}}}}, {{step: b}}]\n    spec: {{next_mode: inclusive}}\n"),
        ) + &*skipped("a", &a_next)
            + &*step("b", "")
            + &*step("k", "")
            + &*step("j", "")
            + &*step("u", &to(&["a"]));
        let args: Value = serde_yaml::from_str(forged).unwrap();
        repeat(|| {
            let mut sim = Sim::new(&wf);
            sim.done("start");
            let stored = json!({"status": "SKIPPED", "context": {"__skip_route": args}});
            assert_eq!(sim.skip_events("a"), [&stored]);
            let sim = sim.finish(&["b"]);
            assert_eq!(sim.count("run(j)"), 0, "{forged}: {:?}", sim.log);
        });
    }
}

// ---- completion and failure ----

#[test]
fn finished_terminal_sibling_does_not_complete_a_drive_that_starts_work() {
    let wf = |a: &str, join: &str| {
        step("start", &to(&["t", "a", "b"]))
            + &*step("t", "")
            + &*step("a", &format!("{a}{}", to(&["j"])))
            + &*step("b", &to(&["j"]))
            + &*step("j", join)
            + &*step("k", "")
    };
    let empty_loop = format!("    loop: {{in: \"[]\", iterator: n}}\n{}", to(&["k"]));
    repeat(|| {
        // `Sim::drive` asserts no completion with commands outstanding.
        Sim::new(&wf(SKIP, ""))
            .finish(&["start", "t", "b"])
            .ran_once_after("j", &["t", "b"]);
        Sim::new(&wf("", ""))
            .finish(&["start", "t", "a", "b"])
            .ran_once_after("j", &["t", "a", "b"]);
        Sim::new(&wf(SKIP, &empty_loop))
            .finish(&["start", "t", "b"])
            .ran_once_after("k", &["t", "b"]);
    });
}

#[test]
fn skip_to_end_beside_an_empty_loop_still_completes() {
    let empty = |next: &str| format!("    loop: {{in: \"[]\", iterator: n}}\n{next}");
    let wf = |e_next: &str, rest: &str| {
        step("start", &to(&["a", "e"]))
            + &*skipped("a", &to(&["end"]))
            + &*step("e", &empty(e_next))
            + rest
    };
    let no_match = router("exclusive", "{step: k, when: \"{{ false }}\"}");
    repeat(|| {
        for (wf, k_runs) in [
            (wf(&no_match, &step("k", "")), 0),
            (wf(&to(&["k"]), &skipped("k", "")), 0),
            (wf(&to(&["k"]), &step("k", "")), 1),
            // The `end` tool still does not run when only a skip leads there.
            (wf(&no_match, &(step("k", "") + &*step("end", ""))), 0),
            // Two empty loops in a row.
            (
                wf(
                    &to(&["f"]),
                    &(step("f", &empty(&no_match)) + &*step("k", "")),
                ),
                0,
            ),
        ] {
            let sim = Sim::new(&wf).finish(&["start"]);
            assert_eq!(sim.log.last().unwrap(), "COMPLETED", "{wf}{:?}", sim.log);
            assert_eq!(sim.count("run(k)"), k_runs, "{wf}{:?}", sim.log);
            assert_eq!(sim.count("run(end)"), 0);
        }
    });
}

#[test]
fn join_skipped_after_the_wait_still_completes_the_playbook() {
    // `j` no longer starts before `b`, so its guard now sees `b` and is false.
    // Every other branch ends in skips too: no last step ever runs.
    let wf = |b_next: &str, join: &str, rest: &str| {
        step("start", &to(&["a", "b"]))
            + &*skipped("a", &to(&["j"]))
            + &*step("b", b_next)
            + &*step("u", &to(&["j"]))
            + &*step(
                "j",
                &format!("    when: \"{{{{ b is undefined }}}}\"\n{join}"),
            )
            + rest
    };
    let no_match = |to: &str| {
        router(
            "exclusive",
            &format!("{{step: {to}, when: \"{{{{ false }}}}\"}}"),
        )
    };
    let leaves = takes("c", "u");
    let tail = skipped("d", "");
    let empty = format!("    loop: {{in: \"[]\", iterator: n}}\n{}", to(&["d"]));
    repeat(|| {
        for wf in [
            wf(&no_match("u"), "", ""),
            wf(&no_match("u"), &to(&["d"]), &tail),
            wf(&no_match("u"), &no_match("d"), &step("d", "")),
            // Work goes on when `j` is skipped: a command, or an empty loop.
            wf(&leaves, "", &(step("c", &to(&["d"])) + &*tail)),
            wf(&leaves, "", &(step("c", &empty) + &*tail)),
            wf(&leaves, &to(&["end"]), &(step("c", &to(&["d"])) + &*tail)),
        ] {
            let sim = Sim::new(&wf).finish(&["start", "b"]);
            assert_eq!((sim.count("skip(j)"), sim.count("run(j)")), (1, 0));
            assert_eq!(sim.log.last().unwrap(), "COMPLETED", "{wf}{:?}", sim.log);
        }
    });
}

#[test]
fn sibling_failure_while_parked_fails_the_playbook() {
    repeat(|| {
        let mut sim = Sim::new(&skip_into_join(""));
        sim.done("start");
        sim.settle("b", "command.failed");
        sim.drive();
        assert_eq!(sim.log.last().unwrap(), "FAILED");
        assert_eq!(sim.count("run(j)"), 0);
    });
}

// ---- unchanged behaviour ----

#[test]
fn plain_joins_and_linear_skips_are_unchanged() {
    let join = step("start", &to(&["a", "b"]))
        + &*step("a", &to(&["j"]))
        + &*step("b", &to(&["j"]))
        + &*step("j", "");
    let linear = step("start", &to(&["a"])) + &*skipped("a", &to(&["j"])) + &*step("j", "");
    // A defined `end` reached only through a skip completes without running.
    let to_end = step("start", &to(&["a"])) + &*skipped("a", &to(&["end"]));
    let to_defined_end = to_end.clone() + &*step("end", "");
    repeat(|| {
        for order in [["start", "a", "b"], ["start", "b", "a"]] {
            let sim = Sim::new(&join).finish(&order);
            sim.ran_once_after("j", &["a", "b"]);
            assert!(!sim.log.iter().any(|l| l.starts_with("skip")));
        }
        let sim = Sim::new(&linear).finish(&["start"]);
        assert_eq!(
            sim.log,
            [
                "done(start)",
                "skip(a)",
                "enter(j)",
                "run(j)",
                "done(j)",
                "COMPLETED"
            ]
        );
        for wf in [&to_end, &to_defined_end] {
            let sim = Sim::new(wf).finish(&["start"]);
            assert_eq!(sim.log, ["done(start)", "skip(a)", "COMPLETED"]);
        }
    });
}

#[test]
fn workflow_loop_exits_through_a_skip_into_an_outer_join() {
    // `h -> g -> h` runs twice, then leaves through the skipped `x`.
    let wf = step("start", &to(&["h", "b"]))
        + &*step("h", &to(&["g"]))
        + &*step(
            "g",
            &format!(
                "    set: {{ctx.n: \"{{{{ (n | default(0) | int) + 1 }}}}\"}}\n{}",
                router(
                    "exclusive",
                    "{step: h, when: \"{{ n | int < 2 }}\"}, {step: x}"
                )
            ),
        )
        + &*skipped("x", &to(&["j"]))
        + &*step("b", &to(&["j"]))
        + &*step("j", "");
    repeat(|| {
        for order in [
            ["start", "b", "h", "g", "h", "g"],
            ["start", "h", "g", "h", "g", "b"],
        ] {
            let sim = Sim::new(&wf).finish(&order);
            assert_eq!((sim.count("run(h)"), sim.count("run(g)")), (2, 2));
            sim.ran_once_after("j", &["b"]);
        }
    });
}

// ---- workflow loops ----

/// `h` counts its runs in `ctx.n`.
fn counting(next: &str) -> String {
    format!("    set: {{ctx.n: \"{{{{ (n | default(0) | int) + 1 }}}}\"}}\n{next}")
}

const AGAIN: &str = "{step: work, when: \"{{ n | int < 2 }}\"}, {step: exit}";

#[test]
fn looped_skip_chain_passes_steps_finished_in_an_earlier_iteration() {
    // `h -> s1 -> s2 -> work -> h` twice, then `exit`.
    for s1 in [SKIP, "    when: \"{{ n | int < 2 }}\"\n"] {
        let wf = step("start", &to(&["h"]))
            + &*step("h", &counting(&to(&["s1"])))
            + &*step("s1", &format!("{s1}{}", to(&["s2"])))
            + &*skipped("s2", &router("exclusive", AGAIN))
            + &*step("work", &to(&["h"]))
            + &*step("exit", "");
        repeat(|| {
            let sim = Sim::new(&wf).finish(&["start"]);
            assert_eq!((sim.count("run(h)"), sim.count("run(work)")), (2, 1));
            sim.ran_once_after("exit", &["work"]);
        });
    }
}

#[test]
fn looped_skip_chain_exits_through_two_skips_into_an_outer_join() {
    let wf = step("start", &to(&["h", "b"]))
        + &*step("h", &counting(&to(&["s1"])))
        + &*skipped("s1", &to(&["s2"]))
        + &*skipped("s2", &router("exclusive", AGAIN))
        + &*step("work", &to(&["h"]))
        + &*skipped("exit", &to(&["x"]))
        + &*skipped("x", &to(&["j"]))
        + &*step("b", &to(&["j"]))
        + &*step("j", "");
    repeat(|| {
        for order in [
            ["start", "b", "h", "work", "h"],
            ["start", "h", "work", "h", "b"],
            ["start", "h", "b", "work", "h"],
        ] {
            let sim = Sim::new(&wf).finish(&order);
            assert_eq!((sim.count("run(h)"), sim.count("run(work)")), (2, 1));
            sim.ran_once_after("j", &["b", "work"]);
        }
    });
}

#[test]
fn walk_does_not_wait_at_a_step_finished_in_an_earlier_iteration() {
    // `t` was skipped in the first iteration. In the second, `w` gets there
    // through `x` while `g`, the other way into `t`, is running again.
    let back = |arc: &str| {
        router(
            "inclusive",
            &format!("{arc}, {{step: h, when: \"{{{{ false }}}}\"}}"),
        )
    };
    let wf = step("start", &to(&["h"]))
        + &*step("h", &counting(&to(&["g", "w"])))
        + &*step("g", &back("{step: t}"))
        + &*step(
            "w",
            &router(
                "inclusive",
                "{step: x}, {step: h, when: \"{{ n | int < 2 }}\"}",
            ),
        )
        + &*skipped("x", &back("{step: t}"))
        + &*skipped(
            "t",
            &router("exclusive", "{step: y, when: \"{{ n | int >= 2 }}\"}"),
        )
        + &*step("y", "");
    repeat(|| {
        let sim = Sim::new(&wf).finish(&["start", "h", "g", "w", "h", "w"]);
        sim.ran_once_after("y", &["g", "w"]);
    });
}

/// `h` runs twice. The first time `s` is skipped into the join `j`, which waits
/// for `b`. The second time `s` is visited again, before `b` is done.
fn revisited_holder(s_guard: &str) -> String {
    step("start", &to(&["h", "b"]))
        + &*step(
            "h",
            &counting(&router(
                "inclusive",
                "{step: s}, {step: work, when: \"{{ n | int < 2 }}\"}",
            )),
        )
        + &*step(
            "s",
            &format!(
                "{s_guard}{}",
                router(
                    "exclusive",
                    "{step: j, when: \"{{ n | int < 2 }}\"}, {step: exit}"
                )
            ),
        )
        + &*step("work", &to(&["h"]))
        + &*step(
            "exit",
            &router(
                "exclusive",
                "{step: h, when: \"{{ n | int > 9 }}\"}, {step: z}",
            ),
        )
        + &*step("z", "")
        + &*sibling_leaves()
        + &*step("j", "")
}

fn reskipped_holder() -> String {
    revisited_holder(SKIP)
}

const REVISITS: [&str; 6] = ["start", "h", "work", "h", "exit", "z"];

#[test]
fn parked_walk_survives_another_visit_to_the_skipped_step() {
    let entered = revisited_holder("    when: \"{{ n | int >= 2 }}\"\n");
    let skipped_again = reskipped_holder();
    repeat(|| {
        let order = ["start", "h", "work", "h", "s", "exit", "z", "b", "k"];
        let sim = Sim::new(&entered).finish(&order);
        sim.ran_once_after("j", &["b", "s"]);
        let sim = Sim::new(&skipped_again).finish(&[&REVISITS[..], &["b", "k"]].concat());
        sim.ran_once_after("j", &["b", "z"]);
    });
}

// ---- a routing decision is made once ----

/// `r` runs itself again once, then leaves for `k`. `b` may choose `j`.
fn shared_exit() -> String {
    let arcs = "{step: r, when: \"{{ n | int < 2 }}\"}, \
                {step: j, when: \"{{ b is defined }}\"}, {step: k}";
    step("start", &to(&["r", "b"]))
        + &*step("r", &counting(&router("exclusive", arcs)))
        + &*step("b", &takes("other", "j"))
        + &*step("k", "")
        + &*step("other", "")
        + &*step("j", "")
}

#[test]
fn loop_router_keeps_its_choice_until_it_runs_again() {
    // `j -> r` closes a loop, but `r` does not run again.
    let arcs = "{step: j, when: \"{{ b is defined }}\"}, {step: k}";
    for r in [
        router("exclusive", arcs),
        router("inclusive", arcs),
        format!("    next: [{arcs}]\n"),
    ] {
        let wf = step("start", &to(&["r", "b"]))
            + &*step("r", &r)
            + &*step("b", &takes("other", "j"))
            + &*step("k", "")
            + &*step("other", "")
            + &*step("j", &to(&["r"]));
        repeat(|| {
            for order in [&["start", "r", "b"][..], &["start", "r", "k", "b"]] {
                let sim = Sim::new(&wf).finish(order);
                assert_eq!((sim.count("run(k)"), sim.count("run(other)")), (1, 1));
                assert_eq!((sim.count("run(j)"), sim.count("skip(j)")), (0, 1));
            }
        });
    }

    repeat(|| {
        // The choice of the first run must not decide the second one.
        let sim = Sim::new(&shared_exit()).finish(&["start", "r", "r", "b"]);
        assert_eq!((sim.count("run(r)"), sim.count("run(k)")), (2, 1));
        assert_eq!((sim.count("run(j)"), sim.count("run(other)")), (0, 1));
        assert_eq!(sim.routes("r"), [[0], [2]]);
    });
}

#[test]
fn a_skip_that_leads_back_to_a_router_runs_it_again() {
    // `h -> s -> h`, with `s` skipped: an ordinary loop around `h`.
    let arcs = "{step: s, when: \"{{ n | int < 3 }}\"}, {step: j}";
    let wf = step("start", &to(&["h", "b"]))
        + &*step("h", &counting(&router("exclusive", arcs)))
        + &*skipped("s", &to(&["h"]))
        + &*step("b", &to(&["j"]))
        + &*step("j", "");
    for order in [
        ["start", "h", "h", "h", "b"],
        ["start", "b", "h", "h", "h"],
        ["start", "h", "b", "h", "h"],
    ] {
        let sim = Sim::new(&wf).finish(&order);
        assert_eq!(sim.routes("h"), [[0], [0], [1]]);
        sim.ran_once_after("j", &["h", "b"]);
    }
}

#[test]
fn loop_router_does_not_leave_late() {
    // `r` is in a loop with `j`. When `b` is done `r`'s first condition holds,
    // but `r` has already left for `k`.
    let wf = step("start", &to(&["r", "b"]))
        + &*step(
            "r",
            &router(
                "exclusive",
                "{step: j, when: \"{{ b is defined }}\"}, {step: k}",
            ),
        )
        + &*step("b", "")
        + &*step("k", "")
        + &*step(
            "j",
            &router("exclusive", "{step: r, when: \"{{ false }}\"}, {step: z}"),
        )
        + &*step("z", "")
        + &*step("never", &to(&["j"]));
    repeat(|| {
        let sim = Sim::new(&wf).finish(&["start", "r", "b"]);
        assert_eq!((sim.count("run(k)"), sim.count("run(j)")), (1, 0));
        assert_eq!(sim.routes("r"), [[1]]);
        assert_eq!(sim.log.last().unwrap(), "COMPLETED");
    });
}

#[test]
fn loop_router_decides_again_on_every_run() {
    // `gate` leaves `j` in the first run and takes it in the second.
    let wf = step("start", &to(&["h", "b"]))
        + &*step("h", &counting(&to(&["gate"])))
        + &*step(
            "gate",
            &router(
                "exclusive",
                "{step: h, when: \"{{ n | int < 2 }}\"}, {step: j}",
            ),
        )
        + &*step("b", &takes("k", "j"))
        + &*step("k", "")
        + &*step("j", "");
    let plain = step("start", &to(&["h", "b"]))
        + &*step(
            "h",
            &counting(&router(
                "exclusive",
                "{step: h, when: \"{{ n | int < 2 }}\"}, {step: exit}",
            )),
        )
        + &*step("b", "")
        + &*step("exit", "");
    repeat(|| {
        let sim = Sim::new(&wf).finish(&["start", "h", "gate", "h", "gate", "b"]);
        assert_eq!((sim.count("run(h)"), sim.count("run(gate)")), (2, 2));
        sim.ran_once_after("j", &["h", "gate"]);
        let sim = Sim::new(&plain).finish(&["start", "h", "h"]);
        sim.ran_once_after("exit", &["h"]);
        assert_eq!(sim.routes("h"), [[0], [1]]);
    });
}

#[test]
fn router_does_not_take_an_arc_it_left_when_it_completed() {
    // `r` leaves `j` while `b` may still select it. Once `b` is done, the
    // condition on `r`'s arc holds, but `r` has already chosen `k`.
    let arcs = "{step: j, when: \"{{ b is defined }}\"}, {step: k}";
    let targets = "    next: [{step: j, when: \"{{ b is defined }}\"}, {step: k}]
";
    for r in [
        router("exclusive", arcs),
        router("inclusive", arcs),
        targets.to_string(),
    ] {
        let wf = |b: &str| {
            step("start", &to(&["r", "b"]))
                + &*step("r", &r)
                + &*step("b", b)
                + &*step("k", "")
                + &*step("other", "")
                + &*step("j", "")
        };
        let (leaves, selects) = (wf(&takes("other", "j")), wf(&takes("j", "other")));
        repeat(|| {
            for order in [&["start", "r", "b"][..], &["start", "r", "k", "b"]] {
                let sim = Sim::new(&leaves).finish(order);
                assert_eq!((sim.count("run(k)"), sim.count("run(other)")), (1, 1));
                assert_eq!((sim.count("run(j)"), sim.count("skip(j)")), (0, 1));

                let sim = Sim::new(&selects).finish(order);
                sim.ran_once_after("j", &["r", "b"]);
                assert_eq!((sim.count("run(k)"), sim.count("run(other)")), (1, 0));
            }
        });
    }
}

#[test]
fn every_completion_routes_exactly_once() {
    // A plain list, a router that matches nothing, and a last step.
    let none = router("exclusive", "{step: k, when: \"{{ false }}\"}");
    let wf =
        step("start", &to(&["r", "b"])) + &*step("r", &none) + &*step("b", "") + &*step("k", "");
    let mut sim = Sim::new(&wf);
    sim.done("start");
    sim.done("r");
    assert_eq!(sim.count("skip(k)"), 1);
    sim.done("b");
    for (step, arcs) in [("start", vec![0, 1]), ("r", vec![]), ("b", vec![])] {
        assert_eq!(sim.routes(step), [arcs]);
    }
    assert_eq!(sim.log.last().unwrap(), "COMPLETED");
}

// ---- random acyclic playbooks ----

/// xorshift, so the playbooks are the same on every run.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as usize % n
    }
    fn percent(&mut self, p: usize) -> bool {
        self.below(100) < p
    }
}

struct Node {
    /// (target, condition holds)
    arcs: Vec<(usize, bool)>,
    exclusive: bool,
    guard: bool,
}

fn name(i: usize) -> String {
    if i == 0 {
        "start".into()
    } else {
        format!("s{i}")
    }
}

fn random_graph(rng: &mut Rng) -> Vec<Node> {
    let n = 4 + rng.below(5);
    (0..n)
        .map(|i| {
            let left = n - 1 - i;
            let wanted = match i {
                0 => 2 + rng.below(2),
                _ if rng.percent(20) => 0,
                _ => 1 + rng.below(2),
            };
            let mut arcs: Vec<(usize, bool)> = vec![];
            for _ in 0..if left > 0 { wanted } else { 0 } {
                let target = i + 1 + rng.below(left);
                if arcs.iter().all(|a| a.0 != target) {
                    arcs.push((target, i == 0 || rng.percent(70)));
                }
            }
            Node {
                arcs,
                exclusive: i > 0 && rng.percent(50),
                guard: i == 0 || !rng.percent(40),
            }
        })
        .collect()
}

fn graph_yaml(graph: &[Node]) -> String {
    let mut wf = String::new();
    for (i, node) in graph.iter().enumerate() {
        let arcs: Vec<String> = node
            .arcs
            .iter()
            .map(|(t, holds)| format!("{{step: {}, when: \"{{{{ {holds} }}}}\"}}", name(*t)))
            .collect();
        let mode = if node.exclusive {
            "exclusive"
        } else {
            "inclusive"
        };
        let next = if arcs.is_empty() {
            String::new()
        } else {
            router(mode, &arcs.join(", "))
        };
        wf += &step(
            &name(i),
            &format!("{}{next}", if node.guard { "" } else { SKIP }),
        );
    }
    wf
}

#[test]
fn random_playbooks_run_every_selected_step_once_and_in_order() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for _ in 0..400 {
        let graph = random_graph(&mut rng);
        let wf = graph_yaml(&graph);

        // What the graph alone says: which steps are selected, and which
        // executed steps each must come after (looking through skips).
        let mut selected = vec![false; graph.len()];
        let mut needs: Vec<Vec<usize>> = vec![vec![]; graph.len()];
        selected[0] = true;
        for (i, node) in graph.iter().enumerate() {
            if !selected[i] {
                continue;
            }
            let first_only = node.exclusive || !node.guard;
            let taken = node.arcs.iter().filter(|a| a.1);
            for arc in taken.take(if first_only { 1 } else { usize::MAX }) {
                selected[arc.0] = true;
                let inherited = if node.guard {
                    vec![i]
                } else {
                    needs[i].clone()
                };
                needs[arc.0].extend(inherited);
            }
        }

        for _ in 0..3 {
            let mut sim = Sim::new(&wf);
            while !sim.running.is_empty() {
                // Once a terminal step is done the playbook may not end
                // before the rest has run.
                assert!(!sim.terminal, "{wf}{:?}", sim.log);
                let at = rng.below(sim.running.len());
                let next = sim.running[at].0.clone();
                sim.done(&next);
            }
            for (i, node) in graph.iter().enumerate().skip(1) {
                // A last step that ran ends the playbook.
                if selected[i] && node.guard && node.arcs.is_empty() {
                    assert_eq!(sim.log.last().unwrap(), "COMPLETED", "{wf}{:?}", sim.log);
                }
                let run = format!("run({})", name(i));
                let want = usize::from(selected[i] && node.guard);
                assert_eq!(sim.count(&run), want, "{run}\n{wf}{:?}", sim.log);
                if want == 1 {
                    for up in &needs[i] {
                        assert!(
                            sim.at(&format!("done({})", name(*up))) < sim.at(&run),
                            "{run} too early\n{wf}{:?}",
                            sim.log
                        );
                    }
                }
            }
        }
    }
}

/// Conditions that change while the playbook runs: three routers side by side,
/// whose arcs may ask whether another router is done, over shared targets.
/// Whatever runs was selected by a router when that router completed or was
/// skipped, not by a later look at its conditions.
#[test]
fn random_routers_start_nothing_they_left() {
    /// Target, and the router it asks about.
    type Arc = (usize, Option<usize>);
    const ROUTERS: [&str; 3] = ["a", "b", "c"];
    const TARGETS: [&str; 4] = ["w", "x", "y", "z"];
    let mut rng = Rng(0xD1B5_4A32_D192_ED03);
    for _ in 0..300 {
        // Per router: guard, exclusive, arcs.
        let routers: Vec<(bool, bool, Vec<Arc>)> = (0..3)
            .map(|i| {
                let first = rng.below(4);
                let arcs = (0..2 + rng.below(2)).map(|k| {
                    let other = (i + 1 + rng.below(2)) % 3;
                    ((first + k) % 4, rng.percent(60).then_some(other))
                });
                let arcs = arcs.collect();
                (rng.percent(80), rng.percent(60), arcs)
            })
            .collect();
        let mut wf = step("start", &to(&ROUTERS));
        for (i, (guard, exclusive, arcs)) in routers.iter().enumerate() {
            let arcs: Vec<String> = arcs
                .iter()
                .map(|(t, asks)| {
                    let when = asks.map_or(String::new(), |r| {
                        format!(", when: \"{{{{ {} is defined }}}}\"", ROUTERS[r])
                    });
                    format!("{{step: {}{when}}}", TARGETS[*t])
                })
                .collect();
            let mode = if *exclusive { "exclusive" } else { "inclusive" };
            let guard = if *guard { "" } else { SKIP };
            let next = router(mode, &arcs.join(", "));
            wf += &step(ROUTERS[i], &format!("{guard}{next}"));
        }
        for target in TARGETS {
            wf += &step(target, "");
        }

        for _ in 0..3 {
            let mut sim = Sim::new(&wf);
            while !sim.running.is_empty() && !sim.terminal {
                let at = rng.below(sim.running.len());
                let next = sim.running[at].0.clone();
                sim.done(&next);
            }
            let mut done = [false; 3];
            let mut selected = [false; 4];
            for entry in &sim.log {
                if let Some(t) = TARGETS.iter().position(|t| *entry == format!("run({t})")) {
                    assert!(selected[t], "{entry}\n{wf}{:?}", sim.log);
                }
                let Some(i) = ROUTERS
                    .iter()
                    .position(|r| *entry == format!("done({r})") || *entry == format!("skip({r})"))
                else {
                    continue;
                };
                let (guard, exclusive, arcs) = &routers[i];
                done[i] = *guard;
                let taken = arcs.iter().filter(|a| a.1.is_none_or(|r| done[r]));
                let first_only = *exclusive || !guard;
                for arc in taken.take(if first_only { 1 } else { usize::MAX }) {
                    selected[arc.0] = true;
                }
            }
        }
    }
}

// ---- random workflow loops ----

/// `h` runs twice, each time followed by a chain `c1 .. ck` whose guards may
/// differ per iteration, and leaves through `exit`, alone or into a join with
/// a parallel branch.
#[test]
fn random_loops_follow_the_chain_in_every_iteration() {
    const GUARDS: [(&str, [bool; 2]); 4] = [
        ("", [true, true]),
        (SKIP, [false, false]),
        ("    when: \"{{ n | int < 2 }}\"\n", [true, false]),
        ("    when: \"{{ n | int >= 2 }}\"\n", [false, true]),
    ];
    let mut rng = Rng(0xA076_1D64_78BD_642F);
    for _ in 0..100 {
        let chain: Vec<usize> = (0..1 + rng.below(4)).map(|_| rng.below(4)).collect();
        let exit = rng.below(2);
        let sibling = rng.below(3); // none, runs, skipped
        let last = if sibling > 0 { "j" } else { "z" };

        let heads: &[&str] = if sibling > 0 { &["h", "b"] } else { &["h"] };
        let mut wf = step("start", &to(heads)) + &*step("h", &counting(&to(&["c1"])));
        for (i, guard) in chain.iter().enumerate() {
            let next = if i + 1 == chain.len() {
                router("exclusive", AGAIN)
            } else {
                to(&[&format!("c{}", i + 2)])
            };
            wf += &step(
                &format!("c{}", i + 1),
                &format!("{}{next}", GUARDS[*guard].0),
            );
        }
        wf += &step("work", &to(&["h"]));
        wf += &step("exit", &format!("{}{}", GUARDS[exit].0, to(&[last])));
        if sibling > 0 {
            let guard = if sibling == 1 { "" } else { SKIP };
            wf += &step("b", &format!("{guard}{}", to(&["j"])));
        }
        wf += &step(last, "");

        let mut want: Vec<String> = vec![];
        for iteration in 0..2 {
            want.push("run(h)".into());
            for (i, guard) in chain.iter().enumerate() {
                if GUARDS[*guard].1[iteration] {
                    want.push(format!("run(c{})", i + 1));
                }
            }
            if iteration == 0 {
                want.push("run(work)".into());
            }
        }
        if exit == 0 {
            want.push("run(exit)".into());
        }
        want.push(format!("run({last})"));

        for _ in 0..4 {
            let mut sim = Sim::new(&wf);
            while !sim.running.is_empty() {
                let at = rng.below(sim.running.len());
                let next = sim.running[at].0.clone();
                sim.done(&next);
            }
            let runs: Vec<&String> = sim
                .log
                .iter()
                .filter(|l| l.starts_with("run(") && *l != "run(b)")
                .collect();
            assert_eq!(runs, want.iter().collect::<Vec<_>>(), "{wf}{:?}", sim.log);
            assert_eq!(sim.log.last().unwrap(), "COMPLETED", "{wf}{:?}", sim.log);
            if sibling == 1 {
                assert!(sim.at("done(b)") < sim.at("run(j)"), "{wf}{:?}", sim.log);
            }
        }
    }
}

// ---- branches inside a loop ----

/// `h` forks into `p` and `q`, which join at `j`; `j` goes back to `h` once.
/// `start` also leads to `b`, which joins at `j` from outside the loop.
fn diamond_in_a_loop() -> String {
    step("start", &to(&["h", "b"]))
        + &*step("h", &counting(&to(&["p", "q"])))
        + &*step("p", &to(&["j"]))
        + &*step("q", &to(&["j"]))
        + &*step("b", &to(&["j"]))
        + &*step(
            "j",
            &router(
                "exclusive",
                "{step: h, when: \"{{ n | int < 2 }}\"}, {step: z}",
            ),
        )
        + &*step("z", "")
}

/// Runs `h` a second time, then leaves for `z`.
const ONCE_MORE: &str = "{step: h, when: \"{{ n | int < 2 }}\"}, {step: z}";

#[test]
fn a_join_in_a_loop_waits_for_all_branches_in_every_iteration() {
    // `side`: `b` arrives from outside the loop, directly or through a skip.
    let direct = step("b", &to(&["j"]));
    let through_skip = step("b", &to(&["a"])) + &*skipped("a", &to(&["j"]));
    for side in [&direct, &through_skip] {
        for j_next in ["{step: h, when: \"{{ false }}\"}, {step: z}", ONCE_MORE] {
            let wf = step("start", &to(&["h", "b"]))
                + side.as_str()
                + &*step("h", &counting(&to(&["p", "q"])))
                + &*step("p", &to(&["j"]))
                + &*step("q", &to(&["j"]))
                + &*step("j", &router("exclusive", j_next))
                + &*step("z", "");
            for order in [
                ["h", "b", "p", "q"],
                ["h", "b", "q", "p"],
                ["b", "h", "p", "q"],
                ["h", "p", "b", "q"],
                ["h", "p", "q", "b"],
                ["h", "q", "p", "b"],
            ] {
                let mut sim = Sim::new(&wf);
                sim.done("start");
                for (i, step) in order.iter().enumerate() {
                    assert_eq!(sim.count("run(j)"), 0, "{order:?}: {:?}", sim.log);
                    sim.done(step);
                    if i == 3 {
                        assert_eq!(sim.count("run(j)"), 1, "{order:?}: {:?}", sim.log);
                    }
                }
                let again = j_next == ONCE_MORE;
                if again {
                    for (step, runs) in [("j", 1), ("h", 1), ("q", 1), ("p", 2)] {
                        sim.done(step);
                        assert_eq!(sim.count("run(j)"), runs, "{order:?}: {:?}", sim.log);
                    }
                }
                let sim = sim.finish(&["j"]);
                for step in ["h", "p", "q", "j"] {
                    let runs = if again { 2 } else { 1 };
                    assert_eq!(sim.count(&format!("run({step})")), runs, "{:?}", sim.log);
                }
                sim.ran_once_after("z", &["b"]);
            }
        }
    }
}

/// `h` forks into `p` and `q`, each of which goes back to `h` by itself.
fn sibling_returns() -> String {
    let arcs = "{step: p, when: \"{{ n | int < 2 }}\"}, {step: q, when: \"{{ n | int < 2 }}\"}, \
                {step: z, when: \"{{ n | int >= 2 }}\"}";
    step("start", &to(&["h"]))
        + &*step("h", &counting(&router("inclusive", arcs)))
        + &*step("p", &to(&["h"]))
        + &*step("q", &to(&["h"]))
        + &*step("z", "")
}

#[test]
fn all_returns_of_one_iteration_start_the_next_one_together() {
    for order in [["p", "q"], ["q", "p"]] {
        let mut sim = Sim::new(&sibling_returns());
        sim.done("start");
        sim.done("h");
        sim.done(order[0]);
        // A join at the head of the loop: one return does not open it.
        assert_eq!(sim.count("run(h)"), 1, "{:?}", sim.log);
        sim.done(order[1]);
        assert_eq!(sim.count("run(h)"), 2, "{:?}", sim.log);
        let last = sim.events.len();
        let mut sim = sim.finish(&["h", "z"]);
        assert_eq!(sim.count("run(h)"), 2, "{:?}", sim.log);
        // Redelivered after the loop was left, under new ids.
        let old: Vec<Event> = sim.events[..last].to_vec();
        for event in old.iter().filter(|e| e.event_type == "command.completed") {
            let (step, meta) = (event.node_name.as_deref(), event.meta.clone());
            sim.push("command.completed", step, json!({}), meta.unwrap());
        }
        let result = sim.evaluate(Some("command.completed")).unwrap();
        assert!(result.commands.is_empty() && result.events_to_emit.is_empty());
    }
}

/// `o` forks into an inner loop around `h` and a branch `x`. Both inner
/// iterations belong to one turn of `o`, and `oj` joins them with `x`.
#[test]
fn nested_loops_join_their_own_iterations_only() {
    let counted = |var: &str, next: String| {
        format!("    set: {{ctx.{var}: \"{{{{ ({var} | default(0) | int) + 1 }}}}\"}}\n{next}")
    };
    let wf = step("start", &to(&["o"]))
        + &*step("o", &to(&["h", "x"]))
        + &*step("h", &counted("n", to(&["p", "q"])))
        + &*step("p", &to(&["j"]))
        + &*step("q", &to(&["j"]))
        + &*step(
            "j",
            &router(
                "exclusive",
                "{step: h, when: \"{{ n | int % 2 == 1 }}\"}, {step: oj}",
            ),
        )
        + &*step("x", &to(&["oj"]))
        + &*step(
            "oj",
            &counted(
                "m",
                router(
                    "exclusive",
                    "{step: o, when: \"{{ m | int < 2 }}\"}, {step: z}",
                ),
            ),
        )
        + &*step("z", "");
    let mut rng = Rng(0x5851_F42D_4C95_7F2D);
    for _ in 0..40 {
        let mut sim = Sim::new(&wf);
        while let Some(at) = (!sim.running.is_empty()).then(|| rng.below(sim.running.len())) {
            let next = sim.running[at].0.clone();
            sim.done(&next);
        }
        let runs = |step: &str| sim.count(&format!("run({step})"));
        let all = ["o", "h", "p", "q", "j", "x", "oj", "z"].map(runs);
        assert_eq!(all, [2, 4, 4, 4, 4, 2, 2, 1], "{:?}", sim.log);
        assert_eq!(sim.log.last().unwrap(), "COMPLETED");
        // Each `oj` after both its branches.
        let nth = |entry: &str, n: usize| {
            let mut all = (0..sim.log.len()).filter(|i| sim.log[*i] == entry);
            all.nth(n).unwrap()
        };
        for turn in 0..2 {
            let join = nth("run(oj)", turn);
            assert!(nth("done(x)", turn) < join && nth("done(j)", 2 * turn + 1) < join);
        }
    }
}

/// A loop `u <-> v` with two ways in. Whoever comes first is its head.
#[test]
fn a_loop_can_be_entered_at_either_step() {
    let wf = |x: &str| {
        step("start", &to(&["x", "y"]))
            + &*step("x", x)
            + &*step("y", &to(&["v"]))
            + &*step("u", &to(&["v"]))
            + &*step(
                "v",
                &counting(&router(
                    "exclusive",
                    "{step: u, when: \"{{ n | int < 2 }}\"}, {step: z}",
                )),
            )
            + &*step("out", "")
            + &*step("z", "")
    };
    for order in [["start", "x", "y"], ["start", "y", "x"]] {
        // `x` selects `u`: the first `v` waits for it.
        let mut sim = Sim::new(&wf(&to(&["u"])));
        order.iter().for_each(|step| sim.done(step));
        assert_eq!((sim.count("run(u)"), sim.count("run(v)")), (1, 0));
        let sim = sim.finish(&["u", "v", "u", "v"]);
        assert_eq!((sim.count("run(u)"), sim.count("run(v)")), (2, 2));
        sim.ran_once_after("z", &["x", "y"]);
        // `x` leaves, so the loop begins at `v`, and its return is a real one.
        let sim = Sim::new(&wf(&takes("out", "u"))).finish(&order);
        assert_eq!((sim.count("run(u)"), sim.count("run(v)")), (1, 2));
        sim.ran_once_after("z", &["y", "u"]);
    }
}

/// `b` waits at `out` for a loop that may still choose it, also while a new
/// iteration runs.
#[test]
fn a_join_after_a_loop_waits_for_the_loop_to_finish() {
    let arcs = "{step: h, when: \"{{ n | int < 3 }}\"}, {step: out}";
    let wf = step("start", &to(&["b", "h"]))
        + &*step("b", &to(&["out"]))
        + &*step("h", &counting(&router("exclusive", arcs)))
        + &*step("out", "");
    for before in 0..=3 {
        let mut order = vec!["h"; 3];
        order.insert(before, "b");
        let sim = Sim::new(&wf).finish(&[&["start"], &order[..]].concat());
        assert_eq!(sim.count("run(h)"), 3);
        sim.ran_once_after("out", &["b", "h"]);
        assert!(sim.log.iter().rposition(|l| l == "done(h)") < Some(sim.at("run(out)")));
    }
}

#[test]
fn two_arcs_to_one_step_run_it_once() {
    for next in [to(&["j", "j"]), router("inclusive", "{step: j}, {step: j}")] {
        let wf = step("start", &next) + &*step("j", "");
        Sim::new(&wf)
            .finish(&["start"])
            .ran_once_after("j", &["start"]);
    }
}

// ---- a step in a loop that chose nothing ----

#[test]
fn an_empty_choice_in_a_loop_stays_open_while_others_run() {
    let wf = |b: &str, j: &str| {
        step("start", &to(&["r", "b"]))
            + &*step(
                "r",
                &router("exclusive", "{step: j, when: \"{{ b is defined }}\"}"),
            )
            + &*step("b", b)
            + &*step("other", "")
            + &*step("j", j)
            + &*step("z", "")
    };
    let looped = router("exclusive", "{step: r, when: \"{{ false }}\"}, {step: z}");
    let mut sim = Sim::new(&wf(&to(&["other"]), &looped));
    sim.done("start");
    sim.done("r");
    assert!(sim.routes("r").is_empty());
    let sim = sim.finish(&["b"]);
    assert_eq!(sim.routes("r"), [[0]]);
    sim.ran_once_after("z", &["j"]);
    // Nothing can change the mind of a step outside any loop.
    let sim = Sim::new(&wf(&to(&["other"]), "")).finish(&["start", "r", "b"]);
    assert_eq!(sim.routes("r"), [[0; 0]]);
    assert_eq!(sim.count("run(j)"), 0);
}

#[test]
fn an_empty_choice_in_a_loop_is_final_when_nothing_else_runs() {
    let wf = step("start", &to(&["r", "b"]))
        + &*step(
            "r",
            &router("exclusive", "{step: r, when: \"{{ false }}\"}"),
        )
        + &*step("b", &to(&["j"]))
        + &*step("j", "");
    let sim = Sim::new(&wf).finish(&["start", "r", "b"]);
    sim.ran_once_after("j", &["b"]);
    assert_eq!(sim.routes("r"), [[0; 0]]);

    // Executed steps that match no arc do not complete a playbook.
    for arcs in [
        "{step: z, when: \"{{ false }}\"}",
        "{step: r, when: \"{{ false }}\"}",
    ] {
        let wf =
            step("start", &to(&["r"])) + &*step("r", &router("exclusive", arcs)) + &*step("z", "");
        let mut sim = Sim::new(&wf);
        sim.done("start");
        sim.done("r");
        assert!(!sim.terminal && sim.running.is_empty(), "{:?}", sim.log);
    }
}

#[test]
fn two_routers_do_not_leave_late() {
    let asks_c = |to: &str| {
        let arcs = format!("{{step: j, when: \"{{{{ c is defined }}}}\"}}, {{step: {to}}}");
        router("exclusive", &arcs)
    };
    let wf = step("start", &to(&["r", "b", "c"]))
        + &*step("r", &asks_c("k"))
        + &*step("b", &asks_c("other"))
        + &*step("c", &takes("z", "u"))
        + &*step("u", &to(&["j"]))
        + &*step(
            "j",
            &router("exclusive", "{step: r, when: \"{{ false }}\"}, {step: z}"),
        )
        + &*step("other", "")
        + &*step("k", "")
        + &*step("z", "");
    let sim = Sim::new(&wf).finish(&["start", "r", "b", "c"]);
    assert_eq!((sim.count("run(j)"), sim.count("run(z)")), (0, 1));
}

// ---- loops of skipped steps ----

#[test]
fn a_ring_of_constant_skips_ends_beside_real_work() {
    let wf = step("start", &to(&["a", "b"]))
        + &*skipped("a", &to(&["x"]))
        + &*skipped("x", &to(&["a"]))
        + &*step("b", "");
    let sim = Sim::new(&wf).finish(&["start", "b"]);
    assert_eq!((sim.count("skip(a)"), sim.count("skip(x)")), (1, 1));
    assert_eq!(sim.log.last().unwrap(), "COMPLETED");
}

#[test]
fn a_skip_loop_that_makes_progress_runs_and_others_are_reported() {
    // Once it has run, `a` leaves the ring.
    let leaves = "{step: x, when: \"{{ a is undefined }}\"}, {step: z}";
    let ring = |guard: &str, arc: &str| {
        let a = format!("    when: \"{guard}\"\n{}", router("exclusive", leaves));
        step("start", &to(&["a"]))
            + &*step("a", &a)
            + &*skipped("x", &router("exclusive", arc))
            + &*step("z", "")
    };
    let counts = "{step: a, set: {ctx.i: \"{{ (i | default(0) | int) + 1 }}\"}}";
    let sim = Sim::new(&ring("{{ (i | default(0) | int) >= 5 }}", counts)).finish(&["start"]);
    assert_eq!(sim.count("skip(a)"), 5);
    for (arc, complaint) in [("{step: a}", "a -> x -> a"), (counts, "keeps coming round")] {
        let mut sim = Sim::new(&ring("{{ missing | default(false) }}", arc));
        sim.settle("start", "command.completed");
        let error = sim.evaluate(Some("command.completed")).unwrap_err();
        assert!(error.contains(complaint), "{error}");
    }
}

// ---- interrupted drives and late events ----

/// Store only part of what a drive decided, then let the next one go on. The
/// rest has to come out the same. A step that was entered without its command
/// is another matter, so the cut is somewhere before the first `step.enter`.
#[test]
fn an_interrupted_drive_is_continued() {
    let chained_joins = step("start", &to(&["a", "b", "c"]))
        + &*skipped("a", &to(&["j1"]))
        + &*step("b", &to(&["j1"]))
        + &*skipped("j1", &to(&["j2"]))
        + &*step("c", &takes("k", "u"))
        + &*step("u", &to(&["j2"]))
        + &*step("k", "")
        + &*step("j2", "");
    let delayed = step("start", &to(&["fan", "b"]))
        + &*step("fan", &to(&["a"]))
        + &*skipped("a", &to(&["j"]))
        + &*sibling_leaves()
        + &*step("j", "");
    for (wf, order) in [
        (skip_into_join(""), &["start", "b"][..]),
        (chained_joins, &["start", "b", "c", "k"]),
        (delayed, &["start", "fan", "b", "k"]),
        (reskipped_holder(), &REVISITS[..]),
        (diamond_in_a_loop(), &["start", "b", "h", "q", "p", "j"]),
    ] {
        let whole = Sim::new(&wf).finish(order);
        let mut cuts = 0;
        for (at, _) in order.iter().enumerate() {
            for keep in 1.. {
                let mut sim = Sim::new(&wf);
                order[..at].iter().for_each(|step| sim.done(step));
                sim.settle(order[at], "command.completed");
                let result = sim.evaluate(Some("command.completed")).unwrap();
                let events = &result.events_to_emit;
                let safe = events.iter().position(|e| e.event_type == "step.enter");
                if keep > safe.unwrap_or(events.len()) {
                    break;
                }
                events[..keep].iter().for_each(|event| sim.store(event));
                sim.drive();
                let sim = sim.finish(&order[at + 1..]);
                assert_eq!(sim.log, whole.log, "{wf}cut after {keep} of {}", order[at]);
                assert_eq!(
                    sim.state().flow.map(|f| f.facts),
                    whole.state().flow.map(|f| f.facts)
                );
                cuts += 1;
            }
        }
        assert!(cuts > order.len(), "{cuts}");
    }
}

/// An empty loop's exit that was not stored is written by the next drive.
#[test]
fn a_lost_exit_of_an_empty_loop_is_repeated() {
    let wf = step("start", &to(&["e"]))
        + &*step(
            "e",
            &format!("    loop: {{in: \"[]\", iterator: n}}\n{}", to(&["k"])),
        )
        + &*step("k", "");
    let mut sim = Sim::new(&wf);
    sim.settle("start", "command.completed");
    let result = sim.evaluate(Some("command.completed")).unwrap();
    let kinds: Vec<&str> = result
        .events_to_emit
        .iter()
        .map(|e| e.event_type.as_str())
        .collect();
    assert_eq!(kinds, ["ctx.updated", "step.enter", "step.exit"]);
    result.events_to_emit[..2].iter().for_each(|e| sim.store(e));
    sim.drive();
    assert_eq!(sim.state().steps["e"].result, Some(json!([])));
    sim.finish(&["k"]).ran_once_after("k", &["start"]);
}

/// Events of an earlier visit that arrive late do not touch the current one.
#[test]
fn late_events_of_an_earlier_visit_change_nothing() {
    let mut sim = Sim::new(&sibling_returns());
    for step in ["start", "h", "p", "q"] {
        sim.done(step);
    }
    let first = |kind: &str| {
        let mut all = sim.events.iter();
        let found = all.find(|e| e.event_type == kind && e.node_name.as_deref() == Some("h"));
        found.unwrap().meta.clone().unwrap()
    };
    let old = first("command.issued");
    assert_eq!(sim.state().steps["h"].visit, Some(8));
    let before = sim.state().steps["h"].clone();
    for kind in [
        "command.issued",
        "call.done",
        "command.completed",
        "command.failed",
    ] {
        sim.push(kind, Some("h"), json!({"old": true}), old.clone());
    }
    let after = sim.state().steps["h"].clone();
    assert_eq!(
        serde_json::to_value(before).unwrap(),
        serde_json::to_value(after).unwrap()
    );
    assert!(!sim.drive());
    sim.finish(&["h"]).ran_once_after("z", &["p", "q"]);
}

/// A log may hold a command's outcome before the rows that started it.
#[test]
fn rows_that_overtake_each_other_are_folded_in_their_order() {
    let mut sim = Sim::new(&sibling_returns());
    for step in ["start", "h", "p", "q"] {
        sim.done(step);
    }
    let expected = canonical_state_digest(&sim.state());
    let routed = sim
        .events
        .iter()
        .position(|e| e.event_type == "ctx.updated");
    for at in routed.unwrap()..sim.events.len() - 1 {
        let mut events = sim.events.clone();
        events.swap(at, at + 1);
        let state = WorkflowState::from_events(&events).unwrap();
        assert_eq!(state.flow_fault(), None, "{at}");
        assert_eq!(canonical_state_digest(&state), expected, "{at}");
    }
    // One that never comes is reported.
    let mut events = sim.events.clone();
    events.remove(routed.unwrap());
    let state = WorkflowState::from_events(&events).unwrap();
    assert!(state.flow_fault().is_some());
}

// ---- completion ----

#[test]
fn branches_that_end_in_skips_complete_the_playbook() {
    let falls_off = router("exclusive", "{step: u, when: \"{{ false }}\"}");
    let early_only = "    when: \"{{ b is undefined }}\"\n";
    let start = step("start", &to(&["a", "b"])) + &*skipped("a", &to(&["j"]));
    for (wf, runs_j) in [
        // Nobody is left to run the join.
        (
            start.clone()
                + &*step("b", &falls_off)
                + &*step("u", &to(&["j"]))
                + &*step("j", early_only),
            0,
        ),
        (
            start.clone()
                + &*step("b", &to(&["u"]))
                + &*step(
                    "u",
                    &router("exclusive", "{step: j, when: \"{{ false }}\"}"),
                )
                + &*step("j", ""),
            1,
        ),
        // `end` by a skip, beside a branch that is skipped later.
        (
            step("start", &to(&["a", "b"]))
                + &*skipped("a", &to(&["end"]))
                + &*step("b", &to(&["c"]))
                + &*skipped("c", "")
                + &*step("end", "")
                + &*step("j", ""),
            0,
        ),
        // The join is over, and its successor skipped, after `end` was reached.
        (
            start
                + &*step("b", &to(&["j", "x"]))
                + &*skipped("x", &to(&["end"]))
                + &*step("j", &to(&["c"]))
                + &*skipped("c", "")
                + &*step("end", ""),
            1,
        ),
    ] {
        let sim = Sim::new(&wf).finish(&["start", "b"]);
        assert_eq!(sim.count("run(j)"), runs_j, "{wf}{:?}", sim.log);
        assert_eq!(sim.count("run(end)"), 0);
        assert_eq!(sim.log.last().unwrap(), "COMPLETED");
    }
    // Chosen by a step that ran, `end` runs.
    let wf = step("start", &to(&["a"])) + &*step("a", &to(&["end"])) + &*step("end", "");
    Sim::new(&wf)
        .finish(&["start", "a"])
        .ran_once_after("end", &["a"]);
}

#[test]
fn a_failure_drains_the_running_siblings_first() {
    let wf = step("start", &to(&["a", "b", "c"]))
        + &*skipped("a", &to(&["j"]))
        + &*step("b", &to(&["j"]))
        + &*step("c", &to(&["j"]))
        + &*step("j", "");
    let mut sim = Sim::new(&wf);
    sim.done("start");
    sim.settle("b", "command.failed");
    sim.drive();
    assert!(!sim.terminal);
    sim.done("c");
    assert_eq!(sim.log.last().unwrap(), "FAILED");
    assert_eq!(sim.count("run(j)"), 0);
}

// ---- random cyclic playbooks ----

/// Any arcs at all, also back and into the middle of a loop. Every run of a
/// step counts in `ctx.n`, and arcs that go back stop holding at a limit.
/// However the steps finish, each playbook ends with nothing left behind, and
/// no step runs twice at a time.
#[test]
fn random_cyclic_playbooks_come_to_an_end() {
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    let mut reentered = 0;
    for _ in 0..500 {
        let n = 4 + rng.below(5);
        let limit = 3 + rng.below(8);
        let mut wf = String::new();
        for i in 0..n {
            let mut arcs: Vec<String> = vec![];
            for _ in 0..1 + rng.below(3) {
                let target = 1 + rng.below(n - 1);
                let when = match target > i {
                    true if rng.percent(75) => String::new(),
                    true => ", when: \"{{ n | int % 2 == 0 }}\"".into(),
                    false => format!(", when: \"{{{{ n | int < {limit} }}}}\""),
                };
                arcs.push(format!("{{step: {}{when}}}", name(target)));
            }
            let mode = ["exclusive", "inclusive"][rng.below(2)];
            let next = match i + 1 == n || (i > 0 && rng.percent(10)) {
                true => String::new(),
                false => router(mode, &arcs.join(", ")),
            };
            let guard = match rng.below(5) {
                0 if i > 0 => "    when: \"{{ n | int % 3 != 0 }}\"\n",
                1 if i > 0 => SKIP,
                _ => "",
            };
            wf += &step(&name(i), &format!("{guard}{}", counting(&next)));
        }
        let mut sim = Sim::new(&wf);
        let mut stuck_skips = false;
        while !sim.running.is_empty() {
            assert!(!sim.terminal, "{wf}{:?}", sim.log);
            assert!(sim.log.len() < 2000, "{wf}{:?}", sim.log);
            let at = rng.below(sim.running.len());
            let next = sim.running[at].0.clone();
            sim.settle(&next, "command.completed");
            match sim.evaluate(Some("command.completed")) {
                Ok(_) => drop(sim.drive()),
                // Only steps that run count, so a loop of skips cannot end.
                Err(e) => {
                    assert!(
                        e.contains("is skipped and nothing"),
                        "{e}\n{wf}{:?}",
                        sim.log
                    );
                    stuck_skips = true;
                    break;
                }
            }
            let mut names: Vec<&String> = sim.running.iter().map(|r| &r.0).collect();
            names.sort();
            names.dedup();
            assert_eq!(names.len(), sim.running.len(), "{wf}{:?}", sim.log);
        }
        let most = (1..n).map(|i| sim.count(&format!("run({})", name(i))));
        reentered += usize::from(most.max() > Some(1) && !stuck_skips);
    }
    assert!(reentered > 100, "{reentered}");
}
