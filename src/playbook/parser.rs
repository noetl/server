//! Playbook YAML parser (Canonical Format).
//!
//! Thin wrapper over `noetl_orchestrate_core::parse`, the shared parser and
//! validator (noetl/server is the canonical dialect; the CLI links the same
//! code). It validates the canonical format:
//! - step.when for transition enable guards
//! - next[].when for conditional routing
//! - loop.spec.mode for iteration configuration
//! - tool.eval (deprecated: validated but never evaluated; use spec.policy.rules)
//! - No case/when/then blocks (deprecated)

use crate::error::{AppError, AppResult};
use crate::playbook::types::Playbook;
use noetl_orchestrate_core::parse::{self as core_parse, ParseError};

/// Map the core parser's error onto the server's, message for message.
fn to_app_error(e: ParseError) -> AppError {
    match e {
        ParseError::Parse(m) => AppError::Parse(m),
        ParseError::Validation(m) => AppError::Validation(m),
    }
}

/// Parse a YAML string into a Playbook (process-wide tool-kind gates).
///
/// The implementation lives in `noetl_orchestrate_core::parse` so the CLI and
/// the wasm32 plug-ins accept exactly the language this server accepts. Warnings
/// (unknown keys, ignored fields) are not acted on here; `POST /api/dsl/validate`
/// reports them.
pub fn parse_playbook(yaml_content: &str) -> AppResult<Playbook> {
    core_parse::parse_playbook(yaml_content).map_err(to_app_error)
}

/// Validate a parsed playbook.
pub fn validate_playbook(playbook: &Playbook) -> AppResult<()> {
    core_parse::validate_playbook(playbook).map_err(to_app_error)
}

/// Extract kind from YAML content without full parsing.
/// Useful for determining resource type before full parse.
pub fn extract_kind(yaml_content: &str) -> AppResult<String> {
    // Quick parse to get just the kind field
    let value: serde_yaml::Value =
        serde_yaml::from_str(yaml_content).map_err(|e| AppError::Parse(e.to_string()))?;

    value
        .get("kind")
        .and_then(|k| k.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| AppError::Validation("Missing 'kind' field".to_string()))
}

/// Extract metadata from YAML content.
pub fn extract_metadata(yaml_content: &str) -> AppResult<(String, Option<String>, Option<String>)> {
    let value: serde_yaml::Value =
        serde_yaml::from_str(yaml_content).map_err(|e| AppError::Parse(e.to_string()))?;

    let metadata = value
        .get("metadata")
        .ok_or_else(|| AppError::Validation("Missing 'metadata' field".to_string()))?;

    let name = metadata
        .get("name")
        .and_then(|n| n.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| AppError::Validation("Missing 'metadata.name' field".to_string()))?;

    let path = metadata
        .get("path")
        .and_then(|p| p.as_str())
        .map(|s| s.to_string());

    let description = metadata
        .get("description")
        .and_then(|d| d.as_str())
        .map(|s| s.to_string());

    Ok((name, path, description))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_workbook_reference_resolves_to_inline_action() {
        // noetl/ai-meta#59 — `tool.kind: workbook` with a `name:`
        // referring to a playbook.workbook[] entry must rewrite
        // the step's tool to the inline action's tool spec, merging
        // the step's input over the workbook's defaults.  Without
        // this resolution the worker errors with "Tool not found:
        // workbook" and the orchestrator stalls.
        let yaml = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: workbook_ref_test
workload:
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
"#;
        let playbook = parse_playbook(yaml).expect("workbook ref must parse");
        let start = playbook.get_step("start").expect("start step present");
        match &start.tool {
            crate::playbook::types::ToolDefinition::Single(spec) => {
                assert_eq!(
                    spec.kind,
                    crate::playbook::types::ToolKind::Python,
                    "workbook ref should be rewritten to the inline action's tool kind"
                );
                assert_eq!(
                    spec.code.as_deref(),
                    Some("result = {'is_hot': float(temperature_c) >= 25.0}"),
                    "workbook ref should carry the inline action's code"
                );
                let args = spec.args.as_ref().expect("merged input present");
                let temp = args.get("temperature_c").and_then(|v| v.as_str());
                assert_eq!(
                    temp,
                    Some("{{ temperature_c }}"),
                    "step's input overrides workbook's default"
                );
            }
            other => panic!("expected ToolDefinition::Single, got {:?}", other),
        }
    }

    #[test]
    fn test_workbook_reference_unknown_action_errors() {
        let yaml = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: workbook_unknown
workbook:
  - name: compute_flag
    tool:
      kind: python
      code: "result = {}"
workflow:
  - step: start
    tool:
      kind: workbook
      name: missing_action
"#;
        let err = parse_playbook(yaml).expect_err("missing workbook action should be rejected");
        let msg = format!("{:?}", err);
        assert!(
            msg.contains("missing_action"),
            "error must name the missing action: {}",
            msg
        );
        assert!(
            msg.contains("compute_flag"),
            "error must list available actions: {}",
            msg
        );
    }

    #[test]
    fn test_workbook_reference_missing_name_errors() {
        let yaml = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: workbook_no_name
workbook:
  - name: x
    tool:
      kind: python
      code: "result = {}"
workflow:
  - step: start
    tool:
      kind: workbook
"#;
        let err = parse_playbook(yaml).expect_err("workbook ref without name must error");
        assert!(format!("{:?}", err).contains("requires a 'name'"));
    }

    #[test]
    fn test_parse_valid_playbook() {
        let yaml = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: test
workflow:
  - step: start
    tool:
      kind: python
      code: return {}
"#;

        let result = parse_playbook(yaml);
        assert!(result.is_ok());
    }

    #[test]
    fn test_parse_invalid_api_version() {
        let yaml = r#"
apiVersion: noetl.io/v1
kind: Playbook
metadata:
  name: test
workflow:
  - step: start
    tool:
      kind: python
      code: return {}
"#;

        let result = parse_playbook(yaml);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Unsupported API version"));
    }

    #[test]
    fn test_parse_missing_start_step() {
        let yaml = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: test
workflow:
  - step: process
    tool:
      kind: python
      code: return {}
"#;

        let result = parse_playbook(yaml);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("start"));
    }

    #[test]
    fn test_parse_duplicate_step_names() {
        let yaml = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: test
workflow:
  - step: start
    tool:
      kind: python
      code: return {}
  - step: start
    tool:
      kind: python
      code: return {}
"#;

        let result = parse_playbook(yaml);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("Duplicate"));
    }

    #[test]
    fn test_parse_invalid_next_reference() {
        let yaml = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: test
workflow:
  - step: start
    tool:
      kind: python
      code: return {}
    next:
      - step: nonexistent
"#;

        let result = parse_playbook(yaml);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("unknown step"));
    }

    #[test]
    fn test_reject_case_blocks() {
        let yaml = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: test
workflow:
  - step: start
    tool:
      kind: python
      code: return {}
    case:
      - when: "{{ result.value > 5 }}"
        then:
          - next:
              step: high
"#;

        let result = parse_playbook(yaml);
        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(err_msg.contains("case"));
        assert!(err_msg.contains("not allowed"));
    }

    #[test]
    fn test_parse_canonical_next_when() {
        let yaml = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: test
workflow:
  - step: start
    tool:
      kind: python
      code: |
        result = {"value": 10}
    next:
      - step: high
        when: "{{ start.value > 5 }}"
      - step: low
        when: "{{ start.value <= 5 }}"
  - step: high
    tool:
      kind: noop
  - step: low
    tool:
      kind: noop
"#;

        let result = parse_playbook(yaml);
        assert!(result.is_ok());
    }

    #[test]
    fn test_parse_step_when_guard() {
        let yaml = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: test
workflow:
  - step: start
    when: "{{ workload.enabled }}"
    tool:
      kind: python
      code: return {}
"#;

        let result = parse_playbook(yaml);
        assert!(result.is_ok());
    }

    #[test]
    fn test_parse_pipeline_format() {
        let yaml = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: test
workflow:
  - step: start
    tool:
      - fetch:
          kind: http
          url: "https://api.example.com"
          method: GET
      - transform:
          kind: python
          code: |
            result = {"processed": True}
"#;

        let result = parse_playbook(yaml);
        assert!(result.is_ok());
    }

    #[test]
    fn test_parse_loop_spec_mode() {
        let yaml = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: test
workflow:
  - step: start
    loop:
      in: "{{ workload.items }}"
      iterator: item
      spec:
        mode: parallel
        max_in_flight: 5
    tool:
      kind: python
      code: return {}
"#;

        let result = parse_playbook(yaml);
        assert!(result.is_ok());
    }

    #[test]
    fn test_extract_kind() {
        let yaml = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: test
"#;

        let kind = extract_kind(yaml).unwrap();
        assert_eq!(kind, "Playbook");
    }

    #[test]
    fn test_extract_metadata() {
        let yaml = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: my_playbook
  path: test/path
  description: A test playbook
"#;

        let (name, path, desc) = extract_metadata(yaml).unwrap();
        assert_eq!(name, "my_playbook");
        assert_eq!(path, Some("test/path".to_string()));
        assert_eq!(desc, Some("A test playbook".to_string()));
    }
}
