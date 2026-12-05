//! The DSL knowledge base over the API (ai-meta RFC `docs/rfc/dsl-knowledge-base.md`,
//! Phase 1).
//!
//! - `GET /api/dsl/version`: the version stamp (grammar `apiVersion`, schema digest,
//!   server + orchestrate-core versions, gate states).
//! - `GET /api/dsl/schema`: the playbook JSON Schema this process accepts, with
//!   `ETag: "<digest>"` and `If-None-Match` → 304.
//! - `GET /api/dsl/tools`: the tool-kind manifest under this process's gates.
//! - `POST /api/dsl/validate` (Phase 2): dry-run registration plus `parse_playbook`,
//!   with rule-tagged findings. No DB access, no event, no insert.
//!
//! Everything is a **projection of code that is already linked in**: the schema
//! is derived from `noetl_orchestrate_core::playbook` (the same types
//! `parse_playbook` deserialises) and narrowed to [`ToolKindGates::current`] (the
//! same gates `ToolSpec.kind` applies). So it answers "what does THIS server
//! accept", not "what did the docs say".
//!
//! # Off by default
//!
//! Mounted only when `NOETL_DSL_KB=true` (strict, like the tool-kind gates). With
//! it unset the routes do not exist and nothing else changes.
//!
//! # Exposure
//!
//! Read-only, stateless (no DB, no events), and carries no tenant data or
//! credential material: it reflects compiled grammar. It is therefore in the
//! same class as `/api/health` and is listed in `tests/auth_gate_wiring.rs`'s
//! `PUBLIC_BY_DESIGN` with that reason.
//!
//! # What it does not claim
//!
//! `executable` is `"not_reported"`: this process does not know which kinds a
//! worker has registered until workers report capabilities (RFC Phase 3).

use std::sync::OnceLock;

use axum::{
    body::Bytes,
    extract::DefaultBodyLimit,
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use noetl_orchestrate_core::dsl;
use noetl_orchestrate_core::playbook::{ToolKind, ToolKindGates};
use serde_json::{json, Value};

/// The arming flag. Strict `== "true"`, read per call to [`dsl_kb_enabled`]
/// (which `main` calls once while building the router).
pub const DSL_KB_ENV: &str = "NOETL_DSL_KB";

/// Is the knowledge base mounted on this server?
pub fn dsl_kb_enabled() -> bool {
    dsl_kb_enabled_from(|k| std::env::var(k).ok())
}

/// [`dsl_kb_enabled`] from a lookup, so tests never touch the process env.
pub fn dsl_kb_enabled_from(get: impl Fn(&str) -> Option<String>) -> bool {
    get(DSL_KB_ENV).as_deref() == Some("true")
}

/// Everything the endpoints serve, computed once per process.
///
/// The gates are read once per process too ([`ToolKindGates::current`]), so the
/// schema and its digest are fixed for the life of the process; they change
/// only on a rollout or a flag flip, both of which restart it.
#[derive(Debug, Clone)]
pub struct DslKb {
    pub schema: Value,
    pub schema_digest: String,
    pub manifest: Value,
    pub version: Value,
}

impl DslKb {
    /// Build the knowledge base for `gates`, stamped with `server_version`.
    pub fn build(gates: ToolKindGates, server_version: &str) -> Self {
        let schema = dsl::playbook_schema(gates);
        let schema_digest = dsl::digest(&schema);
        let gate_states: serde_json::Map<String, Value> = ToolKind::ALL
            .iter()
            .filter_map(|k| {
                k.gate_env()
                    .map(|env| (env.to_string(), Value::Bool(gates.allows(k))))
            })
            .collect();
        let version = json!({
            "api_version": dsl::API_VERSION,
            "document_kind": dsl::PLAYBOOK_KIND,
            "schema_digest": schema_digest,
            "schema_id": dsl::SCHEMA_ID,
            "server_version": server_version,
            "orchestrate_core_version": dsl::CORE_VERSION,
            "gates": gate_states,
            "executable": "not_reported",
        });
        let mut manifest = dsl::manifest(gates);
        if let Some(m) = manifest.as_object_mut() {
            m.insert("schema_digest".into(), Value::String(schema_digest.clone()));
            m.insert(
                "server_version".into(),
                Value::String(server_version.to_string()),
            );
        }
        DslKb {
            schema,
            schema_digest,
            manifest,
            version,
        }
    }

    /// This process's knowledge base.
    pub fn current() -> &'static DslKb {
        static KB: OnceLock<DslKb> = OnceLock::new();
        KB.get_or_init(|| DslKb::build(ToolKindGates::current(), env!("CARGO_PKG_VERSION")))
    }

    fn etag(&self) -> HeaderValue {
        HeaderValue::from_str(&format!("\"{}\"", self.schema_digest))
            .expect("a sha256 digest is a valid header value")
    }
}

/// The `/api/dsl/*` routes over `kb`.
pub fn routes_for(kb: &'static DslKb) -> Router {
    Router::new()
        .route(
            "/api/dsl/version",
            get(move || async move { Json(kb.version.clone()) }),
        )
        .route(
            "/api/dsl/schema",
            get(move |headers: HeaderMap| async move { schema_response(kb, &headers) }),
        )
        .route(
            "/api/dsl/tools",
            get(move || async move { Json(kb.manifest.clone()) }),
        )
        .route(
            "/api/dsl/validate",
            post(move |headers: HeaderMap, body: Bytes| async move {
                validate_response(kb, &headers, &body)
            }),
        )
        .layer(DefaultBodyLimit::max(VALIDATE_MAX_BYTES))
}

/// The `/api/dsl/*` routes over this process's knowledge base.
pub fn routes() -> Router {
    routes_for(DslKb::current())
}

fn schema_response(kb: &DslKb, headers: &HeaderMap) -> Response {
    let etag = kb.etag();
    let not_modified = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(',')
                .any(|t| t.trim() == etag.to_str().unwrap_or(""))
        });
    if not_modified {
        return (StatusCode::NOT_MODIFIED, [(header::ETAG, etag)]).into_response();
    }
    (
        [
            (header::ETAG, etag),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-cache")),
        ],
        Json(kb.schema.clone()),
    )
        .into_response()
}

/// Largest document `POST /api/dsl/validate` accepts.
pub const VALIDATE_MAX_BYTES: usize = 1024 * 1024;

/// One problem the validator found, tagged with a stable rule id.
fn finding(rule: &str, message: String, step: Option<String>, path: Option<String>) -> Value {
    let mut f = json!({ "rule": rule, "message": message });
    if let Some(s) = step {
        f["step"] = Value::String(s);
    }
    if let Some(p) = path {
        f["path"] = Value::String(p);
    }
    f
}

/// Turn a request body into the YAML text registration would see.
///
/// - `{"content": "<yaml or base64>"}`: the `POST /api/catalog/register` shape.
/// - any other JSON object: the playbook itself, as JSON.
/// - anything else: the body is the YAML text.
fn validate_input(headers: &HeaderMap, body: &[u8]) -> Result<String, String> {
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("json"));
    let text = std::str::from_utf8(body).map_err(|_| "body is not UTF-8".to_string())?;
    if !is_json {
        return Ok(text.to_string());
    }
    let v: Value = serde_json::from_str(text).map_err(|e| format!("invalid JSON body: {e}"))?;
    if let Some(c) = v.get("content").and_then(Value::as_str) {
        // Mirrors `CatalogService::decode_content`: base64 when it decodes to UTF-8.
        use base64::Engine;
        if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(c) {
            if let Ok(s) = String::from_utf8(bytes) {
                return Ok(s);
            }
        }
        return Ok(c.to_string());
    }
    serde_yaml::to_string(&v).map_err(|e| format!("could not convert JSON body: {e}"))
}

/// Validate one document exactly as registration and execute would see it.
///
/// - `register_verdict` comes from the SAME functions `CatalogService::register`
///   calls (`registration_identity` + `registration_checks`), so it cannot
///   disagree with registration.
/// - `findings` lists every problem, each check run independently, so a
///   generator can repair them all in one round instead of one per call.
/// - `execute_verdict` adds `parse_playbook`, which registration does not run
///   today (it runs at execute): a document can register and still be
///   unexecutable, and the validator says so.
pub fn validate_document(kb: &DslKb, content: &str) -> Value {
    use crate::services::catalog as cat;
    let mut findings: Vec<Value> = Vec::new();
    // Retry advice that does not change either verdict (and so does not affect `valid`).
    let mut retry_warnings: Vec<Value> = Vec::new();

    let (register_verdict, kind, path) = match cat::registration_identity(content, "playbook") {
        Err(e) => {
            let rule = if e.to_string().contains("Invalid YAML") {
                "yaml"
            } else {
                "metadata"
            };
            findings.push(finding(rule, e.to_string(), None, None));
            ("reject", None, None)
        }
        Ok((yaml, path, kind)) => {
            let verdict = match cat::registration_checks(&yaml, &kind) {
                Ok(()) => "accept",
                Err(_) => "reject",
            };
            if kind == "subscription" {
                if let Err(e) = cat::validate_subscription_spec(&yaml) {
                    findings.push(finding("subscription_spec", e.to_string(), None, None));
                }
            }
            for o in cat::tool_kind_offenders(&yaml) {
                // Gated and retired messages are the registration error's, verbatim.
                let (rule, msg) = match o.refusal {
                    cat::ToolKindRefusal::Gated(_) => ("gated_tool_kind", o.message),
                    cat::ToolKindRefusal::Retired(_) => ("retired_tool_kind", o.message),
                    cat::ToolKindRefusal::Unknown => (
                        "unknown_tool_kind",
                        format!(
                            "unknown tool kind '{}'. Valid kinds: {}",
                            o.kind,
                            ToolKind::valid_set()
                        ),
                    ),
                };
                findings.push(finding(rule, msg, Some(o.step), None));
            }
            for f in cat::tool_retry_findings(&yaml) {
                let item = finding(f.rule, f.message, Some(f.step), None);
                match f.severity {
                    cat::RetrySeverity::Error => findings.push(item),
                    cat::RetrySeverity::Warning => retry_warnings.push(item),
                }
            }
            for f in crate::services::secret_material::scan(&yaml).findings {
                findings.push(finding(
                    "inline_secret",
                    format!(
                        "inline secret material ({}); reference a keychain entry instead",
                        f.marker.as_str()
                    ),
                    None,
                    Some(f.path),
                ));
            }
            (verdict, Some(kind), Some(path))
        }
    };

    let mut execute_verdict = register_verdict;
    if let Some(k) = kind.as_deref() {
        if let Some((rule, msg)) = cat::parse_verdict(k, content) {
            findings.push(finding(rule, msg, None, None));
            execute_verdict = "reject";
        }
    }
    // Non-fatal: keys the grammar does not define and fields the engine ignores
    // (step `vars`, router-arc `args`, list-form `next[].set`). Reported from the
    // shared core parser so the CLI shows the same list; they never change
    // `valid` or either verdict. This is the only warning walk for the request:
    // `parse_verdict` goes through `parse_playbook`, which does no warning work.
    // The tool-retry advice (e.g. retry on an append transfer) is listed first.
    let mut warnings: Vec<Value> = retry_warnings;
    if let (Some("playbook"), Ok(doc)) = (kind.as_deref(), serde_yaml::from_str(content)) {
        warnings.extend(
            noetl_orchestrate_core::parse::playbook_warnings(&doc)
                .into_iter()
                .map(|w| finding(w.rule, w.message, w.step, Some(w.path))),
        );
    }
    json!({
        "valid": findings.is_empty(),
        "register_verdict": register_verdict,
        "execute_verdict": execute_verdict,
        "kind": kind,
        "path": path,
        "findings": findings,
        "warnings": warnings,
        "schema_digest": kb.schema_digest,
        "api_version": dsl::API_VERSION,
        "note": "Dry run: nothing was registered, stored or executed.",
    })
}

fn validate_response(kb: &DslKb, headers: &HeaderMap, body: &[u8]) -> Response {
    let content = match validate_input(headers, body) {
        Ok(c) => c,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "bad_request", "message": e })),
            )
                .into_response()
        }
    };
    let mut report = validate_document(kb, &content);
    if let Some(client) = headers
        .get("x-noetl-schema-digest")
        .and_then(|v| v.to_str().ok())
    {
        if client != kb.schema_digest {
            report["schema_drift"] = json!({
                "client_digest": client,
                "server_digest": kb.schema_digest,
                "message": "the schema you generated against is not the one this server serves; refetch GET /api/dsl/schema",
            });
        }
    }
    (StatusCode::OK, Json(report)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    fn kb(gates: ToolKindGates) -> &'static DslKb {
        Box::leak(Box::new(DslKb::build(gates, "0.0.0-test")))
    }

    async fn get_json(app: Router, uri: &str) -> (StatusCode, HeaderMap, Value) {
        let resp = app
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        };
        (status, headers, v)
    }

    #[test]
    fn flag_is_strict_and_off_by_default() {
        assert!(!dsl_kb_enabled_from(|_| None));
        for v in ["1", "TRUE", "yes", "on", " true", ""] {
            assert!(!dsl_kb_enabled_from(|_| Some(v.to_string())), "{v:?}");
        }
        assert!(dsl_kb_enabled_from(
            |k| (k == DSL_KB_ENV).then(|| "true".into())
        ));
    }

    #[tokio::test]
    async fn version_is_stamped_with_the_schema_digest() {
        let kb = kb(ToolKindGates::OFF);
        let (status, _, v) = get_json(routes_for(kb), "/api/dsl/version").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(v["api_version"], "noetl.io/v2");
        assert_eq!(v["schema_digest"], kb.schema_digest);
        assert_eq!(v["server_version"], "0.0.0-test");
        assert_eq!(v["orchestrate_core_version"], dsl::CORE_VERSION);
        assert_eq!(v["gates"]["NOETL_TOOL_KIND_MCP"], false);
        assert_eq!(v["gates"]["NOETL_TOOL_KIND_AGENT"], false);
        assert_eq!(v["executable"], "not_reported");
    }

    #[tokio::test]
    async fn schema_carries_an_etag_and_honours_if_none_match() {
        let kb = kb(ToolKindGates::OFF);
        let (status, headers, schema) = get_json(routes_for(kb), "/api/dsl/schema").await;
        assert_eq!(status, StatusCode::OK);
        let etag = headers
            .get(header::ETAG)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert_eq!(etag, format!("\"{}\"", kb.schema_digest));
        assert_eq!(
            dsl::digest(&schema),
            kb.schema_digest,
            "digest is of the body served"
        );

        let resp = routes_for(kb)
            .oneshot(
                Request::builder()
                    .uri("/api/dsl/schema")
                    .header(header::IF_NONE_MATCH, &etag)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
    }

    /// The served vocabulary is the registration validator's vocabulary.
    #[tokio::test]
    async fn tools_agree_with_the_registration_oracle_under_each_gate() {
        for gates in [ToolKindGates::OFF, ToolKindGates::ALL_ON] {
            let kb = kb(gates);
            let (_, _, m) = get_json(routes_for(kb), "/api/dsl/tools").await;
            let enabled: Vec<String> = m["enabled_tool_kinds"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_string())
                .collect();
            let mut want: Vec<String> = ToolKind::valid_set_with(gates)
                .split(", ")
                .map(str::to_string)
                .collect();
            want.sort();
            assert_eq!(enabled, want, "under {gates:?}");
            assert_eq!(m["schema_digest"], kb.schema_digest);
        }
    }

    #[test]
    fn opening_a_gate_changes_the_digest() {
        assert_ne!(
            DslKb::build(ToolKindGates::OFF, "x").schema_digest,
            DslKb::build(ToolKindGates::ALL_ON, "x").schema_digest
        );
    }

    /// The default-gates schema this server would serve is the committed artifact,
    /// so docs and release assets built from the artifact describe this binary.
    #[test]
    fn served_default_schema_is_the_committed_artifact() {
        let committed: Value = serde_json::from_str(include_str!(
            "../../orchestrate-core/schema/playbook.schema.json"
        ))
        .unwrap();
        assert_eq!(
            dsl::digest(&committed),
            DslKb::build(ToolKindGates::OFF, "x").schema_digest
        );
    }

    // ---- Phase 2: POST /api/dsl/validate ----

    const GOOD: &str = "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata:\n  name: demo\n  path: demo/ok\nworkflow:\n- step: start\n  tool:\n    kind: python\n    code: \"result = 1\"\n  next: end\n- step: end\n  tool:\n    kind: noop\n";

    fn rules(report: &Value) -> Vec<String> {
        report["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["rule"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn a_valid_playbook_is_valid_everywhere() {
        let r = validate_document(kb(ToolKindGates::OFF), GOOD);
        assert_eq!(r["valid"], true, "{r}");
        assert_eq!(r["register_verdict"], "accept");
        assert_eq!(r["execute_verdict"], "accept");
        assert_eq!(r["kind"], "playbook");
        assert_eq!(r["path"], "demo/ok");
    }

    /// The gap the validator exists to expose: registration accepts it, execute would not.
    #[test]
    fn missing_start_registers_but_cannot_execute() {
        let doc = GOOD.replace("step: start", "step: begin");
        let r = validate_document(kb(ToolKindGates::OFF), &doc);
        assert_eq!(r["register_verdict"], "accept", "{r}");
        assert_eq!(r["execute_verdict"], "reject");
        assert_eq!(rules(&r), vec!["playbook_rule"]);
    }

    #[test]
    fn warnings_are_reported_without_changing_validity() {
        let doc = GOOD.replace(
            "  next: end\n",
            "  vars: { total: 1 }\n  retries: 3\n  next: end\n",
        );
        let r = validate_document(kb(ToolKindGates::OFF), &doc);
        assert_eq!(r["valid"], true, "{r}");
        assert_eq!(r["execute_verdict"], "accept");
        let w: Vec<(String, String)> = r["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| {
                (
                    w["rule"].as_str().unwrap().to_string(),
                    w["path"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        assert!(
            w.contains(&("unknown_key".into(), "workflow[0].retries".into())),
            "{r}"
        );
        assert!(
            w.contains(&("ignored_field".into(), "workflow[0].vars".into())),
            "{r}"
        );
        assert_eq!(
            validate_document(kb(ToolKindGates::OFF), GOOD)["warnings"],
            json!([])
        );
    }

    /// noetl/server#617: the parsed-but-not-enforced loop/frame numeric fields
    /// keep their `ignored_field` warning whether the value is a literal or a
    /// template, and a template does not change validity.
    #[test]
    fn unenforced_loop_numerics_warn_for_literals_and_templates() {
        let unenforced = [
            "workflow[0].loop.spec.max_in_flight",
            "workflow[0].loop.spec.frame.max_seconds",
            "workflow[0].loop.spec.frame.max_bytes",
            "workflow[0].loop.spec.frame.lease_seconds",
            "workflow[0].loop.spec.frame.heartbeat_seconds",
        ];
        for value in ["3", "\"{{ workload.n }}\""] {
            let doc = GOOD.replace(
                "  tool:\n    kind: python\n",
                &format!(
                    "  loop:\n    iterator: row\n    cursor: {{ claim: \"select 1\" }}\n    \
                     spec:\n      mode: cursor\n      max_in_flight: {value}\n      frame:\n        \
                     max_rows: {value}\n        max_seconds: {value}\n        max_bytes: {value}\n        \
                     lease_seconds: {value}\n        heartbeat_seconds: {value}\n  \
                     tool:\n    kind: python\n"
                ),
            );
            assert_ne!(doc, GOOD);
            let r = validate_document(kb(ToolKindGates::OFF), &doc);
            assert_eq!(r["valid"], true, "{value}: {r}");
            assert_eq!(r["execute_verdict"], "accept", "{value}: {r}");
            let ignored: Vec<&str> = r["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|w| w["rule"] == "ignored_field")
                .map(|w| w["path"].as_str().unwrap())
                .collect();
            assert_eq!(ignored, unenforced, "{value}: {r}");
        }
    }

    #[test]
    fn a_shape_error_is_playbook_parse() {
        let doc = GOOD.replace("  tool:\n    kind: noop\n", "");
        let r = validate_document(kb(ToolKindGates::OFF), &doc);
        assert_eq!(rules(&r), vec!["playbook_parse"], "{r}");
    }

    /// Review r3: a malformed `next` list used to decode positionally into an
    /// empty router and validate clean; it is now a parse error.
    #[test]
    fn a_malformed_next_sequence_is_playbook_parse() {
        for bad in ["[{}, []]", "[{}]", "[{mode: exclusive}, []]", "[1, 2]"] {
            let doc = GOOD.replace("  next: end\n", &format!("  next: {bad}\n"));
            let r = validate_document(kb(ToolKindGates::OFF), &doc);
            assert_eq!(r["valid"], false, "{bad}: {r}");
            assert_eq!(r["execute_verdict"], "reject", "{bad}: {r}");
            assert!(
                rules(&r).contains(&"playbook_parse".to_string()),
                "{bad}: {r}"
            );
        }
    }

    /// Reviews r9/r10: a target-shaped `next` map (`step` and no `arcs`, with
    /// or without `spec`, including `spec: null`) used to decode as an empty
    /// router and validate clean, ending the run without dispatching `end`;
    /// it is now a parse error that says how to migrate.
    #[test]
    fn a_target_shaped_next_map_is_playbook_parse_with_guidance() {
        for bad in [
            "{step: end}",
            "{step: end, when: \"{{ true }}\"}",
            "{step: end, spec: {mode: exclusive}}",
            "{step: end, spec: null}",
        ] {
            let doc = GOOD.replace("  next: end\n", &format!("  next: {bad}\n"));
            let r = validate_document(kb(ToolKindGates::OFF), &doc);
            // `register_verdict` is not pinned: registration only parses with
            // `parse_on_register`, as for the r3 shapes above.
            assert_eq!(r["valid"], false, "{bad}: {r}");
            assert_eq!(r["execute_verdict"], "reject", "{bad}: {r}");
            assert_eq!(rules(&r), vec!["playbook_parse"], "{bad}: {r}");
            let msg = r["findings"][0]["message"].as_str().unwrap();
            assert!(msg.contains("next: [{step: end}]"), "{bad}: {r}");
            assert!(msg.contains("next: {arcs: [{step: end}]}"), "{bad}: {r}");
        }
        for good in ["[{step: end}]", "{arcs: [{step: end}]}"] {
            let doc = GOOD.replace("  next: end\n", &format!("  next: {good}\n"));
            let r = validate_document(kb(ToolKindGates::OFF), &doc);
            assert_eq!(r["valid"], true, "{good}: {r}");
        }
    }

    /// Review r15: a key or shape the decoder hard-rejects is a parse finding
    /// only. It must not also show up in `warnings` as an "ignored" key: the
    /// complex or custom-tagged key directly on a list target, arc or router
    /// spec (owner decision), and a target-shaped `next` map. Router-level
    /// keys of any shape, and plain unknown keys on a target, still warn.
    #[test]
    fn hard_rejected_next_keys_are_not_also_ignored_warnings() {
        let next_warnings = |r: &Value| -> Vec<String> {
            r["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|w| w["path"].as_str())
                .filter(|p| p.contains(".next"))
                .map(str::to_owned)
                .collect()
        };
        for bad in [
            "[{step: end, !custom ext: 1}]",
            "[{step: end, ? [a, b]: 1}]",
            "{arcs: [{step: end, !custom ext: 1}]}",
            "{arcs: [{step: end, ? [a, b]: 1}]}",
            "{spec: {mode: exclusive, !custom ext: 1}, arcs: [{step: end}]}",
            "{spec: {mode: exclusive, ? [a, b]: 1}, arcs: [{step: end}]}",
            "{step: end}",
            "{step: end, when: \"{{ true }}\", ext: 1}",
        ] {
            let doc = GOOD.replace("  next: end\n", &format!("  next: {bad}\n"));
            let r = validate_document(kb(ToolKindGates::OFF), &doc);
            assert_eq!(r["valid"], false, "{bad}: {r}");
            assert_eq!(r["execute_verdict"], "reject", "{bad}: {r}");
            assert_eq!(rules(&r), vec!["playbook_parse"], "{bad}: {r}");
            assert_eq!(next_warnings(&r), Vec::<String>::new(), "{bad}: {r}");
        }
        // Contrasts that stay warnings: router-level complex/tagged keys, and
        // a plain unknown key on a list target.
        for (warn, path) in [
            ("{arcs: [{step: end}], !custom ext: 1}", "next.!custom ext"),
            ("{arcs: [{step: end}], ? [a, b]: 1}", "next.- a\n- b"),
            ("[{step: end, ext: 1}]", "next[0].ext"),
        ] {
            let doc = GOOD.replace("  next: end\n", &format!("  next: {warn}\n"));
            let r = validate_document(kb(ToolKindGates::OFF), &doc);
            assert_eq!(r["valid"], true, "{warn}: {r}");
            let got = next_warnings(&r);
            assert_eq!(got.len(), 1, "{warn}: {r}");
            assert!(got[0].ends_with(path), "{warn}: {got:?}");
        }
    }

    /// noetl/server#622: a complex key on a closed struct outside `next`
    /// (playbook, step, `step.spec`) is a parse finding only, never also an
    /// `unknown_key` warning that calls it ignored. A custom-tagged scalar key
    /// there is an unknown key: valid, with the warning.
    #[test]
    fn complex_keys_outside_next_are_playbook_parse_without_warnings() {
        let start = "- step: start\n";
        for bad in [
            format!("? [a, b]\n: 1\n{GOOD}"),
            GOOD.replace(start, &format!("{start}  ? [a, b]\n  : 1\n")),
            GOOD.replace(start, &format!("{start}  ? {{k: v}}\n  : 1\n")),
            GOOD.replace(
                start,
                &format!("{start}  spec: {{next_mode: exclusive, ? [a, b]: 1}}\n"),
            ),
        ] {
            let r = validate_document(kb(ToolKindGates::OFF), &bad);
            assert_eq!(r["valid"], false, "{bad}: {r}");
            assert_eq!(r["execute_verdict"], "reject", "{bad}: {r}");
            assert_eq!(rules(&r), vec!["playbook_parse"], "{bad}: {r}");
            assert_eq!(r["warnings"], json!([]), "{bad}: {r}");
        }
        let ok = GOOD.replace(start, &format!("{start}  !custom zz: 1\n"));
        let r = validate_document(kb(ToolKindGates::OFF), &ok);
        assert_eq!(r["valid"], true, "{r}");
        let w = r["warnings"].as_array().unwrap();
        assert_eq!(w.len(), 1, "{r}");
        assert_eq!(w[0]["rule"], "unknown_key", "{r}");
        assert_eq!(w[0]["path"], "workflow[0].zz", "{r}");
    }

    /// noetl/server#622 review r2: a custom-tagged scalar key in a `tool.eval`
    /// entry (or its `else` map) is a hard parse error (a tool decodes through
    /// serde's untagged buffer, which refuses custom tags), so validate reports
    /// `playbook_parse` and no `unknown_key` warning calling it ignored. The
    /// same tagged key on the step itself parses and warns.
    #[test]
    fn tagged_scalar_keys_in_tool_eval_are_playbook_parse_without_unknown_key() {
        let end = "  tool:\n    kind: noop\n";
        let with_eval = |entries: &str| {
            GOOD.replace(
                end,
                &format!("  tool:\n    kind: noop\n    eval: {entries}\n"),
            )
        };
        let unknown_keys = |r: &Value| -> Vec<Value> {
            r["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|w| w["rule"] == "unknown_key")
                .cloned()
                .collect()
        };
        for bad in [
            with_eval("[{expr: \"{{ x }}\", do: continue, !custom ext: 1}]"),
            with_eval("[{else: {do: continue}, !custom ext: 1}]"),
            with_eval("[{else: {do: continue, !custom ext: 1}}]"),
        ] {
            let r = validate_document(kb(ToolKindGates::OFF), &bad);
            assert_eq!(r["valid"], false, "{bad}: {r}");
            assert_eq!(r["execute_verdict"], "reject", "{bad}: {r}");
            assert_eq!(rules(&r), vec!["playbook_parse"], "{bad}: {r}");
            assert_eq!(unknown_keys(&r), Vec::<Value>::new(), "{bad}: {r}");
        }

        let ok = with_eval("[{expr: \"{{ x }}\", do: continue}]")
            .replace("- step: end\n", "- step: end\n  !custom zz: 1\n");
        let r = validate_document(kb(ToolKindGates::OFF), &ok);
        assert_eq!(r["valid"], true, "{r}");
        let w = unknown_keys(&r);
        assert_eq!(w.len(), 1, "{r}");
        assert_eq!(w[0]["path"], "workflow[1].zz", "{r}");
        assert!(
            w[0]["message"].as_str().unwrap().contains("is ignored"),
            "{r}"
        );
    }

    /// Review r3: `$schema` is known at the top level, so validate reports no warning.
    #[test]
    fn a_top_level_schema_key_does_not_warn() {
        for url in [
            "https://noetl.io/schema/playbook.schema.json",
            "https://noetl.ai/schema/v2/playbook.schema.json",
        ] {
            let doc = format!("$schema: {url}\n{GOOD}");
            let r = validate_document(kb(ToolKindGates::OFF), &doc);
            assert_eq!(r["valid"], true, "{r}");
            assert_eq!(r["warnings"], json!([]), "{url}: {r}");
        }
    }

    #[test]
    fn unknown_and_gated_kinds_are_named_per_step_and_reject_registration() {
        let doc = GOOD
            .replace("kind: python", "kind: totally_bogus_kind")
            .replace("kind: noop", "kind: mcp");
        let r = validate_document(kb(ToolKindGates::OFF), &doc);
        assert_eq!(r["register_verdict"], "reject", "{r}");
        let f = r["findings"].as_array().unwrap();
        let unknown = f
            .iter()
            .find(|x| x["rule"] == "unknown_tool_kind")
            .expect("unknown");
        assert_eq!(unknown["step"], "start");
        let gated = f
            .iter()
            .find(|x| x["rule"] == "gated_tool_kind")
            .expect("gated");
        assert_eq!(gated["step"], "end");
        assert!(gated["message"]
            .as_str()
            .unwrap()
            .contains("NOETL_TOOL_KIND_MCP=true"));
    }

    /// product-fix plan #7: a retired kind is an offender with the replacement named,
    /// and registration always refuses it.
    #[test]
    fn retired_kinds_are_named_per_step_and_reject_registration() {
        let doc = GOOD.replace("kind: python\n    code: \"result = 1\"", "kind: iterator");
        let r = validate_document(kb(ToolKindGates::OFF), &doc);
        assert_eq!(r["register_verdict"], "reject", "{r}");
        let f = r["findings"].as_array().unwrap();
        let retired = f
            .iter()
            .find(|x| x["rule"] == "retired_tool_kind")
            .expect("retired finding");
        assert_eq!(retired["step"], "start");
        let msg = retired["message"].as_str().unwrap();
        assert_eq!(
            msg,
            "step 'start' uses tool kind 'iterator', which no worker executes (retired); \
             use `loop:` on the step."
        );
    }

    /// product-fix plan #7: retired kinds hidden in a nested (label-as-key) pipeline
    /// item or in a top-level `workbook[].tool` reached through `kind: workbook` are
    /// findings too, and the register verdict agrees.
    #[test]
    fn retired_kinds_in_nested_pipelines_and_workbook_tools_are_findings() {
        let nested = GOOD.replace(
            "  tool:\n    kind: python\n    code: \"result = 1\"",
            "  tool:\n  - fetch:\n      kind: gcs\n  - shape:\n      kind: python\n      code: \"result = 1\"",
        );
        let workbook = GOOD
            .replace(
                "workflow:\n",
                "workbook:\n- name: load\n  tool:\n    kind: gateway\nworkflow:\n",
            )
            .replace(
                "kind: python\n    code: \"result = 1\"",
                "kind: workbook\n    name: load",
            );
        let workbook_item = GOOD
            .replace(
                "workflow:\n",
                "workbook:\n- name: load\n  tool:\n    kind: snowflake_transfer\nworkflow:\n",
            )
            .replace(
                "  tool:\n    kind: python\n    code: \"result = 1\"",
                "  tool:\n  - name: load\n    kind: workbook",
            );
        for (doc, step, kind) in [
            (&nested, "fetch", "gcs"),
            (&workbook, "workbook.load", "gateway"),
            (&workbook_item, "workbook.load", "snowflake_transfer"),
        ] {
            let r = validate_document(kb(ToolKindGates::OFF), doc);
            assert_eq!(r["register_verdict"], "reject", "{kind}: {r}");
            let f = r["findings"].as_array().unwrap();
            let retired: Vec<&Value> = f
                .iter()
                .filter(|x| x["rule"] == "retired_tool_kind")
                .collect();
            assert_eq!(retired.len(), 1, "{kind}: {r}");
            assert_eq!(retired[0]["step"], step, "{kind}");
            let msg = retired[0]["message"].as_str().unwrap();
            assert!(
                msg.contains(&format!("tool kind '{kind}'")) && msg.contains("(retired)"),
                "{msg}"
            );
        }
        let retired_msg = |doc: &str| {
            let r = validate_document(kb(ToolKindGates::OFF), doc);
            r["findings"]
                .as_array()
                .unwrap()
                .iter()
                .find(|x| x["rule"] == "retired_tool_kind")
                .unwrap()["message"]
                .as_str()
                .unwrap()
                .to_string()
        };
        // gcs names no replacement: there is no admissible one.
        let msg = retired_msg(&nested);
        assert!(msg.contains("no direct replacement"), "{msg}");
        assert!(
            !msg.contains("provider") && !msg.contains("output.store"),
            "{msg}"
        );
        // gateway points at `kind: http`, which is admitted.
        let msg = retired_msg(&workbook);
        assert!(msg.contains("use `kind: http`"), "{msg}");
        assert!(!msg.contains("no direct replacement"), "{msg}");
    }

    #[tokio::test]
    async fn tools_mark_retired_kinds_with_their_replacement() {
        let (_, _, m) = get_json(routes_for(kb(ToolKindGates::ALL_ON)), "/api/dsl/tools").await;
        let kinds = m["tool_kinds"].as_array().unwrap();
        let mut retired: Vec<&str> = kinds
            .iter()
            .filter(|k| k["retired"] == true)
            .map(|k| k["name"].as_str().unwrap())
            .collect();
        retired.sort();
        assert_eq!(
            retired,
            [
                "gateway",
                "gcs",
                "iterator",
                "playbooks",
                "secrets",
                "snowflake_transfer"
            ]
        );
        for k in kinds {
            if k["retired"] == true {
                assert_eq!(k["enabled"], false, "{k}");
                assert!(k["replacement"].as_str().is_some(), "{k}");
            } else {
                assert!(k.get("replacement").is_none(), "{k}");
            }
        }
        let it = kinds.iter().find(|k| k["name"] == "iterator").unwrap();
        assert_eq!(it["replacement"], "use `loop:` on the step");
        let enabled = m["enabled_tool_kinds"].as_array().unwrap();
        assert!(!enabled.iter().any(|e| e == "iterator"));
    }

    /// product-fix plan #8: a malformed tool `retry:` is a finding that rejects
    /// registration; a legacy shape is accepted.
    #[test]
    fn tool_retry_shape_is_validated() {
        let ok = GOOD.replace(
            "    code: \"result = 1\"\n",
            "    code: \"result = 1\"\n    retry:\n      max_attempts: 2\n      retry_on: [\"timeout\"]\n      backoff: 5\n",
        );
        let r = validate_document(kb(ToolKindGates::OFF), &ok);
        assert_eq!(r["valid"], true, "{r}");
        assert_eq!(r["warnings"], json!([]));

        let bad = GOOD.replace(
            "    code: \"result = 1\"\n",
            "    code: \"result = 1\"\n    retry:\n      max_attempts: 2\n      max_retries: 1\n      retry_onn: [\"timeout\"]\n",
        );
        let r = validate_document(kb(ToolKindGates::OFF), &bad);
        assert_eq!(r["register_verdict"], "reject", "{r}");
        let f = r["findings"].as_array().unwrap();
        let unknown = f
            .iter()
            .find(|x| x["rule"] == "retry_unknown_key")
            .expect("unknown key");
        assert_eq!(unknown["step"], "start");
        assert!(unknown["message"].as_str().unwrap().contains("retry_onn"));
        assert!(f.iter().any(|x| x["rule"] == "retry_count_conflict"), "{r}");
    }

    /// The shared parser's warnings and the tool-retry advice are both listed
    /// (a shadowed binding once dropped the retry advice).
    #[test]
    fn retry_advice_and_parser_warnings_coexist() {
        let doc = GOOD
            .replace(
                "    kind: python\n    code: \"result = 1\"\n",
                "    kind: transfer\n    retry:\n      max_attempts: 2\n",
            )
            .replace("  next: end\n", "  vars: { total: 1 }\n  next: end\n");
        let r = validate_document(kb(ToolKindGates::OFF), &doc);
        let rules: Vec<&str> = r["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w["rule"].as_str().unwrap())
            .collect();
        assert!(rules.contains(&"retry_on_append_transfer"), "{r}");
        assert!(rules.contains(&"ignored_field"), "{r}");
        assert_eq!(r["valid"], true, "{r}");
    }

    /// `retry:` on an append transfer is advice, not a rejection.
    #[test]
    fn retry_on_append_transfer_is_a_warning() {
        let doc = GOOD.replace(
            "    kind: python\n    code: \"result = 1\"\n",
            "    kind: transfer\n    retry:\n      max_attempts: 2\n",
        );
        let r = validate_document(kb(ToolKindGates::OFF), &doc);
        assert_eq!(r["register_verdict"], "accept", "{r}");
        assert!(!rules(&r).iter().any(|x| x.starts_with("retry")), "{r}");
        let w = r["warnings"].as_array().unwrap();
        assert_eq!(w.len(), 1, "{r}");
        assert_eq!(w[0]["rule"], "retry_on_append_transfer");
        assert_eq!(w[0]["step"], "start");
    }

    /// A `kind: workbook` step runs the named workbook task's tool, so a
    /// `workbook[].tool` `retry:` is validated like one on the step: malformed
    /// shapes and child kinds reject, an append transfer warns, each named
    /// `workbook.<task>`.
    #[test]
    fn workbook_tool_retry_is_validated() {
        let doc = GOOD.replace(
            "workflow:\n",
            "workbook:\n\
             - name: fetch\n\
             \x20 tool:\n\
             \x20   kind: http\n\
             \x20   url: https://example.invalid\n\
             \x20   retry: true\n\
             - name: child\n\
             \x20 tool:\n\
             \x20   kind: playbook\n\
             \x20   path: x/y\n\
             \x20   retry:\n\
             \x20     max_attempts: 2\n\
             - name: load\n\
             \x20 tool:\n\
             \x20   kind: transfer\n\
             \x20   retry:\n\
             \x20     max_attempts: 2\n\
             workflow:\n",
        );
        let r = validate_document(kb(ToolKindGates::OFF), &doc);
        assert_eq!(r["register_verdict"], "reject", "{r}");
        let f = r["findings"].as_array().unwrap();
        let shape = f
            .iter()
            .find(|x| x["rule"] == "retry_value")
            .expect("malformed retry");
        assert_eq!(shape["step"], "workbook.fetch", "{r}");
        let child = f
            .iter()
            .find(|x| x["rule"] == "retry_on_child_kind")
            .expect("child kind");
        assert_eq!(child["step"], "workbook.child", "{r}");
        let w = r["warnings"].as_array().unwrap();
        assert_eq!(w.len(), 1, "{r}");
        assert_eq!(w[0]["rule"], "retry_on_append_transfer");
        assert_eq!(w[0]["step"], "workbook.load");
    }

    #[test]
    fn inline_secret_material_is_flagged_by_path_never_by_value() {
        let token = format!("ghp_{}", "a".repeat(36));
        let doc = GOOD.replace("code: \"result = 1\"", &format!("code: \"{token}\""));
        let r = validate_document(kb(ToolKindGates::OFF), &doc);
        assert_eq!(r["register_verdict"], "reject", "{r}");
        let f = r["findings"].as_array().unwrap();
        let s = f
            .iter()
            .find(|x| x["rule"] == "inline_secret")
            .expect("secret finding");
        assert!(s["path"].as_str().is_some());
        assert!(
            !r.to_string().contains(&token),
            "the report must never echo the value"
        );
    }

    #[test]
    fn invalid_yaml_and_missing_metadata_have_their_own_rules() {
        let r = validate_document(kb(ToolKindGates::OFF), "a: [unclosed");
        assert_eq!(rules(&r), vec!["yaml"]);
        let r = validate_document(
            kb(ToolKindGates::OFF),
            "apiVersion: noetl.io/v2\nkind: Playbook\nworkflow: []\n",
        );
        assert_eq!(rules(&r), vec!["metadata"]);
        assert_eq!(r["register_verdict"], "reject");
    }

    #[test]
    fn a_broken_subscription_spec_is_reported() {
        let doc = "apiVersion: noetl.io/v2\nkind: Subscription\nmetadata:\n  name: s\nspec:\n  source: carrier_pigeon\n  mode: pull\n";
        let r = validate_document(kb(ToolKindGates::OFF), doc);
        assert_eq!(r["register_verdict"], "reject", "{r}");
        assert!(rules(&r).contains(&"subscription_spec".to_string()));
    }

    #[tokio::test]
    async fn validate_route_accepts_yaml_json_and_register_shaped_bodies() {
        let kb = kb(ToolKindGates::OFF);
        let pb: Value = serde_yaml::from_str(GOOD).unwrap();
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(GOOD);
        let bodies: Vec<(&str, String)> = vec![
            ("application/yaml", GOOD.to_string()),
            ("application/json", pb.to_string()),
            ("application/json", json!({ "content": GOOD }).to_string()),
            ("application/json", json!({ "content": b64 }).to_string()),
        ];
        for (ct, body) in bodies {
            let resp = routes_for(kb)
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/dsl/validate")
                        .header(header::CONTENT_TYPE, ct)
                        .header("x-noetl-schema-digest", "sha256:stale")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let r: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(r["valid"], true, "{ct}: {r}");
            assert_eq!(r["schema_drift"]["server_digest"], kb.schema_digest);
        }
    }

    #[test]
    fn parse_on_register_is_strictly_shadow_or_off() {
        use crate::services::catalog::ParseOnRegister as P;
        assert_eq!(P::from_value(None), P::Off);
        assert_eq!(P::from_value(Some("shadow")), P::Shadow);
        for v in ["enforce", "SHADOW", "true", "on", ""] {
            assert_eq!(
                P::from_value(Some(v)),
                P::Off,
                "{v:?} must not arm anything"
            );
        }
    }
}
