//! Real e2e playbooks with templated loop numerics parse on both paths
//! (noetl/server#617, PR #628).
//!
//! The fixtures under `tests/fixtures/issue_617/` are byte-identical copies of
//! playbooks from `noetl/e2e` @ `9cc5dda7` (see tests/fixtures/issue_617/README.md). They write
//! numeric `loop.spec` / `loop.spec.frame` fields as Jinja templates, e.g.
//! `lease_seconds: "{{ frame_lease_seconds }}"`, which the parser refused
//! before #617. This test pins that they parse through:
//!
//! - the server path, `noetl_server::playbook::parse_playbook` (execute time);
//! - the CLI path, `noetl_orchestrate_core::parse::parse_playbook_with` with
//!   warnings collected and the production default gates
//!   (`ToolKindGates::OFF`, every gated tool kind closed),
//!
//! that templates and literals land in the right `NumberOrTemplate` variant,
//! and that a non-template string in a numeric field is still rejected.
//!
//! `state_report_synthetic_load_worker` has no `loop:` (so no `loop.spec`):
//! it is the child playbook `run_batch_workers` dispatches, and is only a
//! load-only smoke check that it parses on both paths.

use noetl_orchestrate_core::parse::{
    parse_playbook_with, ParseError, ParseOptions, RULE_IGNORED_FIELD, RULE_UNKNOWN_KEY,
};
use noetl_orchestrate_core::playbook::{
    FrameSpec, LoopSpec, NumberOrTemplate, Playbook, ToolKindGates,
};

const FRAME_HEARTBEAT_REGRESSION: &str =
    include_str!("fixtures/issue_617/frame_heartbeat_regression.yaml");
const STATE_REPORT_SYNTHETIC_LOAD: &str =
    include_str!("fixtures/issue_617/state_report_synthetic_load.yaml");
const STATE_REPORT_SYNTHETIC_LOAD_WORKER: &str =
    include_str!("fixtures/issue_617/state_report_synthetic_load_worker.yaml");

const FIXTURES: &[(&str, &str)] = &[
    ("frame_heartbeat_regression", FRAME_HEARTBEAT_REGRESSION),
    ("state_report_synthetic_load", STATE_REPORT_SYNTHETIC_LOAD),
    (
        "state_report_synthetic_load_worker",
        STATE_REPORT_SYNTHETIC_LOAD_WORKER,
    ),
];

/// The authored lease/heartbeat templates in `frame_heartbeat_regression`.
const LEASE_TEMPLATE: &str = "{{ frame_lease_seconds }}";
const HEARTBEAT_TEMPLATE: &str = "{{ frame_heartbeat_seconds }}";

/// The authored `max_in_flight` template in `state_report_synthetic_load`.
const MAX_IN_FLIGHT_TEMPLATE: &str = "{{ (concurrent_batches | default(1) | int) or 1 }}";

/// What the CLI runs: warnings collected, gates fixed to the production default
/// instead of whatever `NOETL_TOOL_KIND_*` the test process happens to have.
fn cli_options() -> ParseOptions {
    ParseOptions::default().with_gates(ToolKindGates::OFF)
}

fn parse_cli(name: &str, yaml: &str) -> Playbook {
    parse_playbook_with(yaml, &cli_options())
        .unwrap_or_else(|e| panic!("{name}: CLI path must parse: {e}"))
        .playbook
}

fn loop_spec<'a>(playbook: &'a Playbook, step: &str) -> &'a LoopSpec {
    playbook
        .get_step(step)
        .unwrap_or_else(|| panic!("step '{step}' present"))
        .r#loop
        .as_ref()
        .unwrap_or_else(|| panic!("step '{step}' has a loop"))
        .spec
        .as_ref()
        .unwrap_or_else(|| panic!("step '{step}' has loop.spec"))
}

fn frame<'a>(playbook: &'a Playbook, step: &str) -> &'a FrameSpec {
    loop_spec(playbook, step)
        .frame
        .as_ref()
        .unwrap_or_else(|| panic!("step '{step}' has loop.spec.frame"))
}

#[test]
fn fixtures_parse_on_the_server_path() {
    for (name, yaml) in FIXTURES {
        if let Err(e) = noetl_server::playbook::parse_playbook(yaml) {
            panic!("{name}: server path must parse: {e}");
        }
    }
}

#[test]
fn fixtures_parse_on_the_cli_path() {
    for (name, yaml) in FIXTURES {
        parse_cli(name, yaml);
    }
}

#[test]
fn frame_heartbeat_lease_and_heartbeat_are_templates() {
    for playbook in [
        noetl_server::playbook::parse_playbook(FRAME_HEARTBEAT_REGRESSION)
            .expect("server path parses"),
        parse_cli("frame_heartbeat_regression", FRAME_HEARTBEAT_REGRESSION),
    ] {
        let frame = frame(&playbook, "run_slow_frame_cursor");
        assert_eq!(
            frame.lease_seconds,
            Some(NumberOrTemplate::Template(LEASE_TEMPLATE.to_string()))
        );
        assert_eq!(
            frame.heartbeat_seconds,
            Some(NumberOrTemplate::Template(HEARTBEAT_TEMPLATE.to_string()))
        );
    }
}

#[test]
fn frame_heartbeat_literals_stay_numbers() {
    for playbook in [
        noetl_server::playbook::parse_playbook(FRAME_HEARTBEAT_REGRESSION)
            .expect("server path parses"),
        parse_cli("frame_heartbeat_regression", FRAME_HEARTBEAT_REGRESSION),
    ] {
        let spec = loop_spec(&playbook, "run_slow_frame_cursor");
        assert_eq!(spec.max_in_flight, Some(NumberOrTemplate::Number(1)));
        let frame = frame(&playbook, "run_slow_frame_cursor");
        assert_eq!(frame.max_rows, Some(NumberOrTemplate::Number(1)));
        assert_eq!(frame.max_bytes, Some(NumberOrTemplate::Number(1_048_576)));
        assert_eq!(frame.row_concurrency, Some(NumberOrTemplate::Number(1)));
        assert_eq!(frame.max_seconds, Some(NumberOrTemplate::Number(30.0)));
        assert_eq!(frame.process.as_deref(), Some("frame"));
    }
}

#[test]
fn state_report_max_in_flight_is_a_template() {
    for playbook in [
        noetl_server::playbook::parse_playbook(STATE_REPORT_SYNTHETIC_LOAD)
            .expect("server path parses"),
        parse_cli("state_report_synthetic_load", STATE_REPORT_SYNTHETIC_LOAD),
    ] {
        assert_eq!(
            loop_spec(&playbook, "run_batch_workers").max_in_flight,
            Some(NumberOrTemplate::Template(
                MAX_IN_FLIGHT_TEMPLATE.to_string()
            ))
        );
    }
}

/// The parser's warnings over the real fixtures: only the two soft rules, and
/// no `unknown_key` under `loop.spec` except the one `policy:` block that
/// `state_report_synthetic_load` writes there (not a `LoopSpec` key).
#[test]
fn fixture_warnings_are_only_known_soft_rules() {
    for (name, yaml) in FIXTURES {
        let parsed = parse_playbook_with(yaml, &cli_options())
            .unwrap_or_else(|e| panic!("{name}: warnings never fail a parse: {e}"));
        let mut known_loop_spec_unknowns = 0;
        for w in &parsed.warnings {
            assert!(
                [RULE_IGNORED_FIELD, RULE_UNKNOWN_KEY].contains(&w.rule),
                "{name}: unexpected warning rule {:?} at {}: {}",
                w.rule,
                w.path,
                w.message
            );
            if w.rule != RULE_UNKNOWN_KEY || !w.path.contains("loop.spec") {
                continue;
            }
            let known = *name == "state_report_synthetic_load"
                && w.step.as_deref() == Some("run_batch_workers")
                && w.path.ends_with("loop.spec.policy");
            assert!(
                known,
                "{name}: unexpected unknown_key under loop.spec at {} (step {:?}): {}",
                w.path, w.step, w.message
            );
            known_loop_spec_unknowns += 1;
        }
        let expected = usize::from(*name == "state_report_synthetic_load");
        assert_eq!(
            known_loop_spec_unknowns, expected,
            "{name}: loop.spec unknown_key warnings: {:?}",
            parsed.warnings
        );
    }
}

/// A templated advisory frame field warns exactly as a literal one does:
/// `ignored_field`, never `unknown_key`.
#[test]
fn templated_frame_fields_warn_as_ignored_not_unknown() {
    let parsed = parse_playbook_with(FRAME_HEARTBEAT_REGRESSION, &cli_options())
        .expect("frame_heartbeat_regression parses");
    for field in ["lease_seconds", "heartbeat_seconds"] {
        let suffix = format!("loop.spec.frame.{field}");
        let rules: Vec<&str> = parsed
            .warnings
            .iter()
            .filter(|w| {
                w.step.as_deref() == Some("run_slow_frame_cursor") && w.path.ends_with(&suffix)
            })
            .map(|w| w.rule)
            .collect();
        assert_eq!(
            rules,
            vec![RULE_IGNORED_FIELD],
            "run_slow_frame_cursor {suffix}: {:?}",
            parsed.warnings
        );
    }
}

#[test]
fn non_template_string_in_lease_seconds_is_rejected() {
    // The full indented line under `loop.spec.frame`; the leading newline and
    // indentation keep it from matching the tool-input key
    // `frame_lease_seconds: "{{ frame_lease_seconds }}"`.
    let authored = format!("\n          lease_seconds: \"{LEASE_TEMPLATE}\"\n");
    assert_eq!(
        FRAME_HEARTBEAT_REGRESSION.matches(&authored).count(),
        1,
        "the loop.spec.frame lease_seconds line occurs exactly once"
    );
    let bad = FRAME_HEARTBEAT_REGRESSION
        .replace(&authored, "\n          lease_seconds: \"not a number\"\n");
    assert_ne!(
        bad, FRAME_HEARTBEAT_REGRESSION,
        "lease_seconds was not substituted"
    );

    const EXPECT: &str = "expected a number or a template string";
    const PATH: &str = "loop.spec.frame.lease_seconds";

    let server = noetl_server::playbook::parse_playbook(&bad)
        .expect_err("server path must reject a non-template string");
    assert!(
        matches!(server, noetl_server::AppError::Parse(_)),
        "server error is a parse error: {server}"
    );
    let server = server.to_string();
    assert!(
        server.contains(EXPECT) && server.contains(PATH),
        "server error names the problem and the path: {server}"
    );

    let cli = parse_playbook_with(&bad, &cli_options())
        .expect_err("CLI path must reject a non-template string");
    assert!(
        matches!(cli, ParseError::Parse(_)),
        "CLI error is a parse error: {cli}"
    );
    let cli = cli.to_string();
    assert!(
        cli.contains(EXPECT) && cli.contains(PATH),
        "CLI error names the problem and the path: {cli}"
    );
}
