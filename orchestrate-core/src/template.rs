//! Jinja2-style template rendering using minijinja.
//!
//! This module provides template rendering for NoETL playbooks,
//! supporting variables, filters, and control structures.

use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use minijinja::{value::ValueKind, Environment, Error, ErrorKind, UndefinedBehavior, Value};
use std::collections::HashMap;

use crate::error::{CoreError, CoreResult};

/// Rendering options for a [`TemplateRenderer`] (noetl/server#623).
///
/// Chosen once by whoever builds the renderer and carried by it; the renderer
/// never reads the environment. The server reads `NOETL_TEMPLATE_STRICT_TYPES`
/// once at startup and passes the result in explicitly (also to the
/// `system/orchestrate` plug-in, which has no environment).
///
/// `#[non_exhaustive]`: build it with [`TemplateOptions::default`] and the
/// `with_*` methods so new options do not break callers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct TemplateOptions {
    /// Type only exact-token leaves in [`TemplateRenderer::render_value`] and
    /// its `render_value_deferring_*` variants (tool configs, headers, params,
    /// body, `set:`). Default `false`: every leaf is typed, as before.
    ///
    /// When `true`, a leaf whose whole text is one `{{ ... }}` expression
    /// (`"{{ n }}"`) is typed (with a structured-value retry that also covers
    /// quoted delimiters, trim markers and `tojson` names, see
    /// `retry_strict_expr_as_json`), and every other leaf, plain
    /// (`"02134"`, `"True"`, `""`) or mixed (`"id-{{ n }}"`), stays a JSON
    /// string with the rendered text.
    ///
    /// Known residual: typing reads the RENDERED text, not the source value, so
    /// `"{{ zip }}"` where `zip` is the string `"02134"` still becomes the number
    /// 2134 in strict mode.
    pub strict_types: bool,
}

impl TemplateOptions {
    /// Turn exact-token-only typing on or off (see [`Self::strict_types`]).
    pub fn with_strict_types(mut self, on: bool) -> Self {
        self.strict_types = on;
        self
    }
}

/// Template renderer with custom filters and context.
pub struct TemplateRenderer {
    env: Environment<'static>,
    options: TemplateOptions,
}

impl Default for TemplateRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl TemplateRenderer {
    /// A renderer with these options. [`Self::new`] is
    /// `with_options(TemplateOptions::default())`.
    pub fn with_options(options: TemplateOptions) -> Self {
        let mut renderer = Self::new();
        renderer.options = options;
        renderer
    }

    /// A renderer with [`TemplateOptions::strict_types`] set to `on`.
    pub fn with_strict_types(on: bool) -> Self {
        Self::with_options(TemplateOptions::default().with_strict_types(on))
    }

    /// The options this renderer was built with.
    pub fn options(&self) -> TemplateOptions {
        self.options
    }

    /// Create a new template renderer with custom filters (default options:
    /// every leaf typed, as before noetl/server#623).
    pub fn new() -> Self {
        let mut env = Environment::new();

        // Allow `{{ undefined.attribute }}` style chains to resolve
        // to undefined rather than throwing.  The default `Lenient`
        // behaviour fails attribute access on an undefined parent —
        // so a template like
        //   `{{ ctx.from_start | default(start.data.executed) }}`
        // throws "undefined value" when `ctx` isn't populated (e.g.
        // arc `set:` block isn't processed), even though the
        // `default()` filter would otherwise catch the missing
        // value.  `Chainable` returns undefined for the missing
        // attribute, lets `default()` see it, and matches the
        // Python reference impl's permissive Jinja2 behavior.
        // See noetl/ai-meta#54 Phase F R5 e2e finding.
        env.set_undefined_behavior(UndefinedBehavior::Chainable);

        // Add custom filters
        env.add_filter("b64encode", filter_b64encode);
        env.add_filter("b64decode", filter_b64decode);
        env.add_filter("tojson", filter_tojson);
        env.add_filter("fromjson", filter_fromjson);
        env.add_filter("default", filter_default);
        env.add_filter("int", filter_int);
        env.add_filter("float", filter_float);
        env.add_filter("string", filter_string);
        env.add_filter("lower", filter_lower);
        env.add_filter("upper", filter_upper);
        env.add_filter("trim", filter_trim);
        env.add_filter("split", filter_split);
        env.add_filter("join", filter_join);
        env.add_filter("first", filter_first);
        env.add_filter("last", filter_last);
        env.add_filter("length", filter_length);
        env.add_filter("keys", filter_keys);
        env.add_filter("values", filter_values);
        env.add_filter("items", filter_items);
        env.add_filter("get", filter_get);
        env.add_filter("safe", filter_safe);

        // Add custom tests
        env.add_test("defined", test_defined);
        env.add_test("undefined", test_undefined);
        env.add_test("none", test_none);
        env.add_test("string", test_string);
        env.add_test("number", test_number);
        env.add_test("sequence", test_sequence);
        env.add_test("mapping", test_mapping);

        Self {
            env,
            options: TemplateOptions::default(),
        }
    }

    /// Render a template string with the given context.
    pub fn render(
        &self,
        template: &str,
        context: &HashMap<String, serde_json::Value>,
    ) -> CoreResult<String> {
        // Quick check for non-template strings
        if !contains_template_syntax(template) {
            return Ok(template.to_string());
        }

        // Convert JSON context to minijinja Value
        let ctx = json_to_value(context);

        let tmpl = self
            .env
            .template_from_str(template)
            .map_err(|e| CoreError::Template(format!("Template parse error: {}", e)))?;

        tmpl.render(ctx)
            .map_err(|e| CoreError::Template(format!("Template render error: {}", e)))
    }

    /// Render a template and return the result as a JSON value.
    /// Attempts to parse the rendered string as JSON if it looks like JSON.
    ///
    /// ⚠ Always types the result, whatever [`TemplateOptions::strict_types`]
    /// says (noetl/server#623). Its direct callers are the loop `in:` paths
    /// (`evaluator::evaluate_loop`, the server's start-step fan-out, the
    /// compiled-playbook drive), where `in` is a string in the grammar and a
    /// literal list is written `in: "[1,2,3]"`. Applying strict typing here
    /// would turn that list into a string and fail the loop. Strict typing is
    /// applied only to the leaves of [`Self::render_value`] and its
    /// `render_value_deferring_*` variants.
    pub fn render_to_value(
        &self,
        template: &str,
        context: &HashMap<String, serde_json::Value>,
    ) -> CoreResult<serde_json::Value> {
        let rendered = self.render(template, context)?;
        let retry = || self.retry_single_expr_as_json(template, context);
        Ok(type_rendered_text(rendered, retry))
    }

    /// When `template` is a single `{{ expr }}` reference whose plain
    /// render produced container-shaped-but-invalid JSON, re-render the
    /// expression with `| tojson` appended and parse the result.
    ///
    /// Returns `None` when the template isn't a lone `{{ expr }}`, when
    /// the expression already pipes through `tojson` (the plain render
    /// would already be valid JSON in that case), or when the retried
    /// render still doesn't parse — callers fall back to their existing
    /// behaviour.  See noetl/ai-meta#89.
    ///
    /// Default mode and [`Self::render_to_value`] (loops) only: its raw
    /// `{{` count, plain slice, `tojson` substring test and unparenthesised
    /// `| tojson` are kept as they were. Strict exact leaves use
    /// [`Self::retry_strict_expr_as_json`] (noetl/server#623).
    fn retry_single_expr_as_json(
        &self,
        template: &str,
        context: &HashMap<String, serde_json::Value>,
    ) -> Option<serde_json::Value> {
        let t = template.trim();
        if !(t.starts_with("{{") && t.ends_with("}}") && t.matches("{{").count() == 1) {
            return None;
        }
        let inner = t[2..t.len() - 2].trim();
        if inner.is_empty() || inner.contains("tojson") {
            return None;
        }
        let json_tmpl = format!("{{{{ {} | tojson }}}}", inner);
        let rendered = self.render(&json_tmpl, context).ok()?;
        serde_json::from_str::<serde_json::Value>(&rendered).ok()
    }

    /// The strict exact-leaf retry (noetl/server#623): render
    /// `{{ (<inner>) | tojson }}` and parse it as JSON. Called on the same
    /// trigger as the legacy retry (the first render looks like a container
    /// but is not valid JSON), without its `tojson` substring test, so
    /// `{{ tojson_obj }}` and `{{ {'marker': 'tojson', 'v': n} }}` are
    /// retried too. The parentheses make `tojson` apply to the whole
    /// expression: `{{ obj if c else 1 }}`, `{{ obj or {} }}`.
    ///
    /// `None` (keep the first render as a string) when `inner` is empty, the
    /// retry fails to render or parse, or it yields a JSON string: that
    /// string is the first render's text, which the caller keeps anyway.
    fn retry_strict_expr_as_json(
        &self,
        inner: &str,
        context: &HashMap<String, serde_json::Value>,
    ) -> Option<serde_json::Value> {
        if inner.is_empty() {
            return None;
        }
        let json_tmpl = format!("{{{{ ({}) | tojson }}}}", inner);
        let rendered = self.render(&json_tmpl, context).ok()?;
        serde_json::from_str::<serde_json::Value>(&rendered)
            .ok()
            .filter(|v| !v.is_string())
    }

    /// Render one string leaf of a structure rendered by [`Self::render_value`]
    /// or a `render_value_deferring_*` variant.
    ///
    /// Default options: [`Self::render_to_value`] (every leaf typed). With
    /// [`TemplateOptions::strict_types`]: only an exact-token leaf
    /// ([`is_exact_template_token`]) is typed; any other leaf is rendered to
    /// text and kept as a JSON string, so `"02134"`, `"True"`, `""` and
    /// `"id-{{ n }}"` stay strings (noetl/server#623).
    ///
    /// A strict exact leaf is typed like [`Self::render_to_value`], but its
    /// structured/null `| tojson` retry ([`Self::retry_strict_expr_as_json`])
    /// takes the expression from the scanner's tag (trim markers stripped),
    /// so `"{{ {'m': '{{', 'v': n} }}"`, `"{{- obj -}}"`, `"{{ tojson_obj }}"`
    /// and `"{{ obj or {} }}"` round-trip a `null` field like `"{{ obj }}"`.
    fn render_leaf(
        &self,
        template: &str,
        context: &HashMap<String, serde_json::Value>,
    ) -> CoreResult<serde_json::Value> {
        if self.options.strict_types {
            return match exact_template_token_expr(template) {
                Some(tag) => {
                    let inner = expr_tag_inner(tag);
                    let rendered = self.render(template, context)?;
                    Ok(type_rendered_text(rendered, || {
                        self.retry_strict_expr_as_json(inner, context)
                    }))
                }
                None => self
                    .render(template, context)
                    .map(serde_json::Value::String),
            };
        }
        self.render_to_value(template, context)
    }

    /// Render a nested structure (dict or list) recursively.
    ///
    /// String leaves are typed per [`TemplateOptions::strict_types`] (see
    /// [`Self::render_leaf`]); object keys are always rendered as text.
    pub fn render_value(
        &self,
        value: &serde_json::Value,
        context: &HashMap<String, serde_json::Value>,
    ) -> CoreResult<serde_json::Value> {
        match value {
            serde_json::Value::String(s) => self.render_leaf(s, context),
            serde_json::Value::Object(map) => {
                let mut result = serde_json::Map::new();
                for (k, v) in map {
                    let rendered_key = self.render(k, context)?;
                    let rendered_value = self.render_value(v, context)?;
                    result.insert(rendered_key, rendered_value);
                }
                Ok(serde_json::Value::Object(result))
            }
            serde_json::Value::Array(arr) => {
                let result: Result<Vec<_>, _> =
                    arr.iter().map(|v| self.render_value(v, context)).collect();
                Ok(serde_json::Value::Array(result?))
            }
            _ => Ok(value.clone()),
        }
    }

    /// Render a nested structure like [`render_value`], but DEFER (return
    /// verbatim) any string template that references a variable path which is
    /// unresolved in `context`.  Used for distributed `task_sequence`
    /// sub-task configs (noetl/ai-meta#124): the server builds the command
    /// against the *step-entry* context, but a later sub-task's `url` /
    /// `params` may reference `{{ iter.* }}` / sibling-result values produced
    /// only at worker runtime by a prior sub-task's `set:` block.  Rendering
    /// those now (under `Chainable`) silently collapses them to empty before
    /// the worker's per-sub-task binding runs.  Deferring the whole template
    /// string lets the worker's task_sequence re-render it against the richer
    /// running context (which is a superset of the build-time context — it
    /// carries the same flattened workload / step-result keys plus prior
    /// sub-tasks' `set:` writes and sibling results).  Fully-resolvable
    /// templates still render now, so non-sequence and already-resolvable
    /// fields are byte-identical to [`render_value`].
    pub fn render_value_deferring_unresolved(
        &self,
        value: &serde_json::Value,
        context: &HashMap<String, serde_json::Value>,
    ) -> CoreResult<serde_json::Value> {
        match value {
            serde_json::Value::String(s) => {
                if self.template_has_unresolved_path(s, context) {
                    Ok(serde_json::Value::String(s.clone()))
                } else {
                    self.render_leaf(s, context)
                }
            }
            serde_json::Value::Object(map) => {
                let mut result = serde_json::Map::new();
                for (k, v) in map {
                    // Keys are rarely templated; defer an unresolved key too.
                    let rendered_key = if self.template_has_unresolved_path(k, context) {
                        k.clone()
                    } else {
                        self.render(k, context)?
                    };
                    result.insert(
                        rendered_key,
                        self.render_value_deferring_unresolved(v, context)?,
                    );
                }
                Ok(serde_json::Value::Object(result))
            }
            serde_json::Value::Array(arr) => {
                let result: Result<Vec<_>, _> = arr
                    .iter()
                    .map(|v| self.render_value_deferring_unresolved(v, context))
                    .collect();
                Ok(serde_json::Value::Array(result?))
            }
            _ => Ok(value.clone()),
        }
    }

    /// True when `s` contains template syntax that references at least one
    /// variable path absent from `context` — meaning a downstream renderer
    /// (the worker's task_sequence) must resolve it instead of collapsing it
    /// to empty here.  Uses minijinja's `undeclared_variables(true)` to get
    /// the nested dotted paths the template references (same mechanism as
    /// [`crate::input_binding`]).  A fragment that won't parse as a standalone
    /// template is deferred conservatively.
    fn template_has_unresolved_path(
        &self,
        s: &str,
        context: &HashMap<String, serde_json::Value>,
    ) -> bool {
        if !contains_template_syntax(s) {
            return false;
        }
        let tmpl = match self.env.template_from_str(s) {
            Ok(t) => t,
            Err(_) => return true,
        };
        for path in tmpl.undeclared_variables(true) {
            if !path_resolves(context, &path) {
                return true;
            }
        }
        false
    }

    /// Render a nested structure like [`render_value`], but DEFER (return
    /// verbatim) any string template that references the `keychain.*`
    /// namespace (noetl/ai-meta#151).
    ///
    /// The `keychain.<alias>.<field>` namespace is populated only at
    /// user-worker dispatch time — resolved transiently so the secret never
    /// lands in the persisted command / event log (the same discipline the
    /// `auth:` alias path follows).  The drive builds tool configs against a
    /// context that has no `keychain`, so rendering `{{ keychain.* }}` here
    /// would collapse it to an empty string and the downstream HTTP/auth step
    /// would send an empty credential → 401.  Deferring the whole template
    /// string lets the worker re-render it against the resolved namespace.
    ///
    /// Every non-keychain template renders exactly as [`render_value`] —
    /// byte-identical for fields that don't reference `keychain`.
    pub fn render_value_deferring_keychain(
        &self,
        value: &serde_json::Value,
        context: &HashMap<String, serde_json::Value>,
    ) -> CoreResult<serde_json::Value> {
        match value {
            serde_json::Value::String(s) => {
                if self.template_references_keychain(s) {
                    Ok(serde_json::Value::String(s.clone()))
                } else {
                    self.render_leaf(s, context)
                }
            }
            serde_json::Value::Object(map) => {
                let mut result = serde_json::Map::new();
                for (k, v) in map {
                    let rendered_key = if self.template_references_keychain(k) {
                        k.clone()
                    } else {
                        self.render(k, context)?
                    };
                    result.insert(
                        rendered_key,
                        self.render_value_deferring_keychain(v, context)?,
                    );
                }
                Ok(serde_json::Value::Object(result))
            }
            serde_json::Value::Array(arr) => {
                let result: Result<Vec<_>, _> = arr
                    .iter()
                    .map(|v| self.render_value_deferring_keychain(v, context))
                    .collect();
                Ok(serde_json::Value::Array(result?))
            }
            _ => Ok(value.clone()),
        }
    }

    /// Render a nested structure like [`Self::render_value_deferring_keychain`],
    /// but ALSO defer (return verbatim) a string leaf whose template reads a
    /// path that is unusable here because its root binding is an externalised
    /// result reference (noetl/server#595).
    ///
    /// A step result over the worker's inline budget is stored in the result
    /// tier; the server context only holds its bounded reference summary
    /// (a `noetl://` `_ref` / `_uri` locator plus a summary of `data`). Rendering
    /// `{{ search.offers | default({}) }}` against that summary silently
    /// yields `{}`. Deferring the whole string lets the worker hydrate the
    /// referenced step (`resolve_context_references`) and re-render the tool
    /// config against the real payload.
    ///
    /// Defer condition for a leaf: [`Self::template_defers_keychain_or_reference`]
    /// (keychain root, or an unresolved path under a reference root per
    /// [`reference_path_unresolved`]). Object KEYS keep exactly the
    /// [`Self::render_value_deferring_keychain`] behaviour (deferred only for
    /// `keychain`, otherwise rendered eagerly): the noetl-tools engine clones
    /// keys unchanged, so a deferred key would never be rendered. Every other
    /// leaf renders exactly as [`Self::render_value_deferring_keychain`] renders
    /// it (same [`Self::render_leaf`] / strict-typing path), so ordinary
    /// unresolved templates keep today's eager behaviour.
    ///
    /// Caveats:
    /// - A deferred string is typed by the noetl-tools template engine on the
    ///   worker, not by [`Self::render_leaf`]: neither `strict_types` nor the
    ///   default JSON-parsing of the rendered text applies to it. Only strings
    ///   with an unresolved reference path are affected, and their old value
    ///   (rendered against the summary) was wrong anyway.
    /// - The `ctx.` / `workload.` / `steps.` aliases (`{{ ctx.search.offers }}`)
    ///   still render eagerly ([`REFERENCE_ALIAS_ROOTS`]): the worker's
    ///   `accessor_paths` ignores step names preceded by `.`, so deferring them
    ///   would fetch nothing (worker follow-up).
    /// - A template is reference-deferred only if every filter it applies has
    ///   verified server/worker parity ([`REFERENCE_PARITY_FILTERS`]) and it
    ///   has no `{% filter %}` block ([`uses_filter_without_worker_parity`]).
    ///   Anything else (`keys`, `split`, `int`, `tojson`, ...) renders eagerly
    ///   against the summary, as before.
    /// - Only an object whose `_ref` / `_uri` is a `noetl://` string counts as
    ///   a reference container ([`is_reference_container`]); an ordinary
    ///   object with such a key renders eagerly, as before (`_store` alone
    ///   never qualifies).
    /// - Only the root's OWN containers count ([`own_reference_containers`]):
    ///   `context["steps"][root]` must give the worker a hydration candidate
    ///   whose locator matches, and the container must be the root, `root.data`
    ///   or (whole result externalised) within the root's summary. A loop
    ///   `item`, a `set:` copy, a workload value or a child ref embedded in an
    ///   inline result can't be hydrated (or would hydrate the wrong payload),
    ///   so they render eagerly, as before.
    /// - End to end this needs the worker fixes: `path_satisfiable` must use
    ///   `object_has_locator` (a composite summary is not a bare stub) and the
    ///   sole task-sequence label must be kept after hydration
    ///   (`flatten_single_tool_result`). Without them the worker renders the
    ///   deferred text against the summary, i.e. the same value as before.
    pub fn render_value_deferring_keychain_and_references(
        &self,
        value: &serde_json::Value,
        context: &HashMap<String, serde_json::Value>,
    ) -> CoreResult<serde_json::Value> {
        match value {
            serde_json::Value::String(s) => {
                if self.template_defers_keychain_or_reference(s, context) {
                    Ok(serde_json::Value::String(s.clone()))
                } else {
                    self.render_leaf(s, context)
                }
            }
            serde_json::Value::Object(map) => {
                let mut result = serde_json::Map::new();
                for (k, v) in map {
                    // Keys: exactly the keychain-only renderer's behaviour.
                    let rendered_key = if self.template_references_keychain(k) {
                        k.clone()
                    } else {
                        self.render(k, context)?
                    };
                    result.insert(
                        rendered_key,
                        self.render_value_deferring_keychain_and_references(v, context)?,
                    );
                }
                Ok(serde_json::Value::Object(result))
            }
            serde_json::Value::Array(arr) => {
                let result: Result<Vec<_>, _> = arr
                    .iter()
                    .map(|v| self.render_value_deferring_keychain_and_references(v, context))
                    .collect();
                Ok(serde_json::Value::Array(result?))
            }
            _ => Ok(value.clone()),
        }
    }

    /// True when `s` is a template that references the `keychain` root OR reads
    /// at least one path that [`reference_path_unresolved`] reports as unusable
    /// under a reference-container root (noetl/server#595). Parses `s` once for
    /// both checks.
    ///
    /// Non-template strings and fragments that won't parse return `false`
    /// (rendered as today). Unresolved paths under a non-reference root return
    /// `false`, keeping their eager (`default(...)` / empty) rendering. A
    /// template applying a filter without verified worker parity
    /// ([`uses_filter_without_worker_parity`]) is deferred only for
    /// `keychain`, exactly like [`Self::template_references_keychain`].
    fn template_defers_keychain_or_reference(
        &self,
        s: &str,
        context: &HashMap<String, serde_json::Value>,
    ) -> bool {
        if !contains_template_syntax(s) {
            return false;
        }
        let tmpl = match self.env.template_from_str(s) {
            Ok(t) => t,
            Err(_) => return false,
        };
        let reference_deferrable = !uses_filter_without_worker_parity(s);
        tmpl.undeclared_variables(true).iter().any(|path| {
            path == "keychain"
                || path.starts_with("keychain.")
                || (reference_deferrable && reference_path_unresolved(context, path))
        })
    }

    /// True when `s` is a template that references the `keychain` root — e.g.
    /// `{{ keychain.openai_token.api_key }}`.  Uses minijinja's
    /// `undeclared_variables(true)` to get the nested dotted paths (same
    /// mechanism as [`Self::template_has_unresolved_path`]); a fragment that
    /// won't parse is treated as non-keychain (rendered normally, matching the
    /// prior behaviour for malformed fragments).
    fn template_references_keychain(&self, s: &str) -> bool {
        if !contains_template_syntax(s) {
            return false;
        }
        let tmpl = match self.env.template_from_str(s) {
            Ok(t) => t,
            Err(_) => return false,
        };
        tmpl.undeclared_variables(true)
            .iter()
            .any(|path| path == "keychain" || path.starts_with("keychain."))
    }

    /// Evaluate a condition expression.
    ///
    /// Unchanged by [`TemplateOptions`]. A mixed guard
    /// ([`is_mixed_template_guard`], e.g. `"{{ a }} == 'false'"`) is rendered
    /// and its TEXT is judged truthy, so it almost always fires; the parser
    /// reports it as `mixed_template_guard` (noetl/server#623) and strict
    /// consumers refuse it at admission. It is deliberately not refused here:
    /// that would fail running executions of stored playbooks mid-flight.
    pub fn evaluate_condition(
        &self,
        condition: &str,
        context: &HashMap<String, serde_json::Value>,
    ) -> CoreResult<bool> {
        // Wrap condition in {{ }} if not already
        let template = if contains_template_syntax(condition) {
            condition.to_string()
        } else {
            format!("{{{{ {} }}}}", condition)
        };

        let rendered = self.render(&template, context)?;
        let trimmed = rendered.trim().to_lowercase();

        // Python-compatible truthiness.  A condition like
        // `{{ (start.error is defined) and request_id }}` renders to the
        // *value* of the truthy operand (e.g. "req-123"), NOT the literal
        // "true" — minijinja's `and`/`or` return the operand, like Python's.
        // The reference Python orchestrator applies `bool(...)` to the
        // rendered value, so any non-empty, non-false-like string is truthy.
        // Treating only "true"/"1"/"yes" as true silently skipped every arc
        // whose `when` resolved to such a value (e.g. the auth0_login routing
        // — noetl/ai-meta#49), stalling the playbook.  The falsy set mirrors
        // Python `bool()` on the stringified value plus the false-like
        // keywords Jinja emits and empty containers.
        Ok(!matches!(
            trimmed.as_str(),
            "" | "false" | "0" | "no" | "none" | "null" | "off" | "{}" | "[]"
        ))
    }
}

/// Type a rendered template's text, as [`TemplateRenderer::render_to_value`]
/// always has: JSON containers, then the engine's booleans, integers, floats,
/// `null`/`None`/empty → null, else the text as a string. `retry` is called
/// only when the text looks like a container but is not valid JSON.
fn type_rendered_text(
    rendered: String,
    retry: impl FnOnce() -> Option<serde_json::Value>,
) -> serde_json::Value {
    // Try to parse as JSON if it looks like JSON
    let trimmed = rendered.trim();
    if (trimmed.starts_with('{') && trimmed.ends_with('}'))
        || (trimmed.starts_with('[') && trimmed.ends_with(']'))
    {
        if let Ok(value) = serde_json::from_str(&rendered) {
            return value;
        }
        // The output looks like a container but isn't valid JSON.
        // minijinja renders maps/lists with Python-style repr — a
        // `null` field surfaces as the token `undefined` (a JSON
        // `null` in the context maps to `Value::UNDEFINED`), and
        // other scalars can carry non-JSON spelling too.  When the
        // template is a single `{{ expr }}` whole-object reference,
        // re-render with `| tojson` so the value round-trips as
        // valid JSON — `minijinja_to_json` maps undefined/none back
        // to JSON `null`, so a `null` field stays `null` instead of
        // corrupting the payload into an unparseable string the
        // downstream step then receives as a raw `str`.  See
        // noetl/ai-meta#89 (cursor pagination's terminal
        // `next_cursor: null`).  Mirrors the `| tojson` retry in the
        // noetl-tools `TemplateEngine::render_value`.
        if let Some(value) = retry() {
            return value;
        }
    }

    // Try to parse as primitive values.
    //
    // noetl/ai-meta#231 — `str::parse::<bool>()` accepts ONLY lowercase
    // `"true"` / `"false"`.  The template engine renders a boolean
    // Python-style, so a JSON `true` in the context came back out as
    // `"True"`, matched nothing here, and fell through to a plain String.
    // `test_issue_89_scalar_renders_unaffected` asserts the intended
    // contract ("a number stays a number, a bool stays a bool").  That test
    // carried no `#[test]` attribute and so never ran; it is enabled and
    // green as of the fix above.
    if let Some(b) = parse_engine_bool(trimmed) {
        return serde_json::Value::Bool(b);
    }
    if let Ok(i) = trimmed.parse::<i64>() {
        return serde_json::Value::Number(i.into());
    }
    if let Ok(f) = trimmed.parse::<f64>() {
        if let Some(n) = serde_json::Number::from_f64(f) {
            return serde_json::Value::Number(n);
        }
    }
    if trimmed == "null" || trimmed == "None" || trimmed.is_empty() {
        return serde_json::Value::Null;
    }

    serde_json::Value::String(rendered)
}

/// Check if a string contains Jinja2 template syntax.
/// Parse the boolean spellings the template engine actually emits.
///
/// minijinja renders a boolean Python-style (`True` / `False`); Rust's
/// `str::parse::<bool>()` accepts only `true` / `false`.  Accept both, and
/// nothing else.
///
/// Deliberately narrower than the truthiness rule in
/// [`TemplateRenderer::evaluate_condition`], which decides whether a `when:`
/// guard fires and treats `no` / `off` / `{}` / `[]` as falsy.  These are two
/// different questions — *what type is this value* versus *does this value mean
/// yes* — and conflating them here would re-type `"1"` away from the number 1
/// and `"off"` away from the string it is.
fn parse_engine_bool(s: &str) -> Option<bool> {
    match s {
        "true" | "True" => Some(true),
        "false" | "False" => Some(false),
        _ => None,
    }
}

pub(crate) fn contains_template_syntax(s: &str) -> bool {
    (s.contains("{{") && s.contains("}}")) || (s.contains("{%") && s.contains("%}"))
}

/// One piece of a template as [`scan_template_segments`] splits it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Segment {
    /// Literal text outside any tag (rendered verbatim by the engine).
    Text,
    /// A `{{ ... }}` expression tag.
    Expr,
    /// A `{% ... %}` statement tag.
    Block,
    /// A `{# ... #}` comment.
    Comment,
}

/// Split `s` into literal text and template tags, the way the template
/// engine's lexer does (noetl/server#623 review).
///
/// - In literal text only the openers `{{`, `{%`, `{#` mean anything; quotes in
///   text are just characters (the engine prints them).
/// - Inside `{{ }}` and `{% %}`, single- and double-quoted strings (with `\`
///   escapes) are skipped, so `{{ x == '}}' }}` is one tag, and `(`/`[`/`{`
///   nesting is tracked, so `{{ {'a': {'b': 1}} }}` closes at the outer `}}`
///   only. The tag ends at the first closing delimiter with nothing open.
/// - A comment ends at the first `#}`.
/// - An opener with no syntactic close (`x == '{{'`, `{{ a`) is not a tag: it
///   and everything after it are text. (The engine would refuse such a template
///   if it rendered it; the runtime wraps a guard without `}}` in `{{ }}`.)
/// - So is a malformed tag: a `)`, `]` or `}` inside it that closes nothing
///   (`{{ ) }}`, `{{ a } }}`) or the wrong opener (`{{ (a] }}`). The engine
///   refuses those too.
///
/// Not modelled: `{% raw %}` blocks and custom delimiters (neither is used by
/// playbooks).
///
/// Every split is at an ASCII `{` or just after an ASCII closer, so each
/// segment is a valid `&str` slice and the segments concatenate back to `s`.
fn scan_template_segments(s: &str) -> Vec<(Segment, &str)> {
    scan_template(s).0
}

/// [`scan_template_segments`] plus whether the scan stopped at an opener that
/// never closes (`"{{ a }} == {{ b"`, `"{{ a }} {# x"`) or at a malformed tag
/// (`"{{ ) }} == 'x'"`). The engine refuses such a template when it renders
/// it, so callers judging the template's SHAPE (the mixed-guard warning) skip
/// it: the runtime error is the finding.
fn scan_template(s: &str) -> (Vec<(Segment, &str)>, bool) {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut text_start = 0;
    let mut i = 0;
    let mut unterminated = false;
    while i + 1 < b.len() {
        let kind = match (b[i], b[i + 1]) {
            (b'{', b'{') => Segment::Expr,
            (b'{', b'%') => Segment::Block,
            (b'{', b'#') => Segment::Comment,
            _ => {
                i += 1;
                continue;
            }
        };
        let Some(end) = template_tag_end(b, i + 2, kind) else {
            unterminated = true;
            break; // unterminated or malformed: the rest is text
        };
        if text_start < i {
            out.push((Segment::Text, &s[text_start..i]));
        }
        out.push((kind, &s[i..end]));
        i = end;
        text_start = end;
    }
    if text_start < s.len() {
        out.push((Segment::Text, &s[text_start..]));
    }
    (out, unterminated)
}

/// Byte index just past the closing delimiter of the `kind` tag whose body
/// starts at `i`, or `None` when it never closes or is malformed (a closer
/// with no matching opener). See [`scan_template_segments`].
fn template_tag_end(b: &[u8], mut i: usize, kind: Segment) -> Option<usize> {
    if kind == Segment::Comment {
        return b[i..]
            .windows(2)
            .position(|w| w == b"#}")
            .map(|p| i + p + 2);
    }
    let close = if kind == Segment::Expr { b'}' } else { b'%' };
    // The closer each open `(`/`[`/`{` expects, innermost last.
    let mut open: Vec<u8> = Vec::new();
    while i < b.len() {
        match b[i] {
            q @ (b'\'' | b'"') => {
                i += 1;
                while i < b.len() && b[i] != q {
                    if b[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
                if i >= b.len() {
                    return None; // unterminated string
                }
            }
            b'(' => open.push(b')'),
            b'[' => open.push(b']'),
            b'{' => open.push(b'}'),
            c @ (b')' | b']' | b'}') if !open.is_empty() => {
                if open.pop() != Some(c) {
                    return None; // mismatched closer: malformed
                }
            }
            c if c == close && open.is_empty() && b.get(i + 1) == Some(&b'}') => return Some(i + 2),
            b')' | b']' | b'}' => return None, // unmatched closer: malformed
            _ => {}
        }
        i += 1;
    }
    None
}

/// True when the whole of `s` is exactly one `{{ ... }}` expression, ignoring
/// whitespace and `{# #}` comments around it (both render as nothing but
/// whitespace): `"{{ n }}"`, `"{{ x == 'y' }}"`, `"{{ x == '{{' }}"`,
/// `"{{ {'a': {'b': 1}} }}"`, `"{{- n -}}"`, `"{{ n }}{# note #}"`. Not
/// `"id-{{ n }}"`, not `"{{ a }}{{ b }}"`, not `"{{ a }} == 'x' }}"` (the tag
/// closes at the first syntactic `}}`, so text follows it), not plain text,
/// not a `{% %}` block.
///
/// Delimiter-aware (`scan_template_segments`): quoted strings and nested
/// brackets inside the tag are skipped. [`TemplateRenderer`]'s default-mode
/// single-expression `| tojson` retry keeps its older substring test on
/// purpose (default behaviour must not change); strict exact leaves use a
/// scanner-aware retry instead.
///
/// Strict typing ([`TemplateOptions::strict_types`]) types only these leaves.
pub fn is_exact_template_token(s: &str) -> bool {
    exact_template_token_expr(s).is_some()
}

/// The one `{{ ... }}` tag (delimiters included) of an exact-token leaf
/// ([`is_exact_template_token`]), or `None`.
fn exact_template_token_expr(s: &str) -> Option<&str> {
    let mut found = None;
    for (kind, text) in scan_template_segments(s) {
        match kind {
            Segment::Comment => {}
            Segment::Text if text.trim().is_empty() => {}
            Segment::Expr if found.is_none() => found = Some(text),
            _ => return None,
        }
    }
    found
}

/// The expression inside one `{{ ... }}` tag from the scanner, without the
/// delimiters, without a whitespace-control marker (`-` or `+`) directly
/// next to either delimiter, and trimmed: `"{{- a -}}"` → `"a"`. A `-` after
/// a space is an operator and is kept: `"{{ -a }}"` → `"-a"`.
fn expr_tag_inner(tag: &str) -> &str {
    // The scanner's Expr segments start with `{{` and end with `}}` (ASCII),
    // so these slices are on char boundaries.
    let body = tag
        .strip_prefix("{{")
        .and_then(|t| t.strip_suffix("}}"))
        .unwrap_or("");
    let is_marker = |c: char| c == '-' || c == '+';
    let body = body.strip_prefix(is_marker).unwrap_or(body);
    let body = body.strip_suffix(is_marker).unwrap_or(body);
    body.trim()
}

/// A `when:` guard that mixes `{{ }}` tokens with other text, so the runtime
/// renders it and tests the rendered TEXT for truthiness: `"{{ a }} == 'false'"`
/// renders `b == 'false'` (truthy), `"prefix {{ false }}"` renders
/// `prefix False` (truthy). The comparison outside the braces is never
/// evaluated. noetl/server#623.
///
/// Mixed: at least one `{{ }}` tag plus non-whitespace text outside the tags
/// (`"{{ a }} == 'x' }}"` included: its tag ends at the first `}}`), or two or
/// more `{{ }}` tags (`"{{ a }}{{ b }}"`, `"{{ a }} {{ b }}"`), which render to
/// concatenated text.
///
/// Not mixed: one whole-string expression (`"{{ x == 'y' }}"`,
/// `"{{ x == '{{' }}"`), plain expression text with no syntactic tag
/// (`"n > 5"`, `"x == '{{'"`: the runtime wraps it in `{{ }}` and evaluates
/// it), and comments (`{# #}`, rendered as nothing).
///
/// Deliberate scope limit: guards containing `{% %}` blocks are not analyzed;
/// no false positives; a later phase can add block analysis. Any guard with a
/// `{% %}` block or statement tag returns `false`, including these, which do
/// render truthy text and are intentionally NOT warned:
/// `"{{ a }}{% if b %}x{% endif %}"`, `"{% if b %}{{ a }} == 'x'{% endif %}"`,
/// `"{% set v = a %}{{ v }} == 'false'"`. The whole-block guard
/// `"{% if a %}true{% endif %}"` (a legitimate way to compute the guard's
/// text) is not warned either.
///
/// Also not warned, for the same reason: a guard with an unterminated or
/// malformed tag (`"{{ a }} == {{ b"`, `"{{ a }} {# x"`, `"{{ ) }} == 'x'"`).
/// The runtime refuses to render it, which is the finding.
///
/// Phase 2: the CLI copy (noetl/cli `executor/src/condition.rs:149`, which
/// still counts raw `{{` substrings) must adopt this core function.
pub fn is_mixed_template_guard(guard: &str) -> bool {
    let (segments, malformed) = scan_template(guard.trim());
    if malformed || segments.iter().any(|(k, _)| *k == Segment::Block) {
        return false;
    }
    let exprs = segments.iter().filter(|(k, _)| *k == Segment::Expr).count();
    let text = segments
        .iter()
        .any(|(k, t)| *k == Segment::Text && !t.trim().is_empty());
    exprs > 1 || (exprs == 1 && text)
}

/// True when the dotted `path` resolves to a present key in `context`.
/// `iter.data_type` resolves only when the `iter` map actually carries a
/// `data_type` key — so a sub-task that references a value a prior sub-task
/// will `set:` at runtime reads as unresolved here (and is deferred to the
/// worker).  Descending into a non-object (array index, scalar) stops the
/// walk and treats the reference as resolvable up to that point — the worker
/// resolves the remainder identically.  A present-but-null value counts as
/// resolved (null is a legitimate build-time value, not a missing one).
/// Is `v` a **summary stub** rather than the value it stands for? — noetl/server#445.
///
/// ⚠⚠ When an upstream step's result goes over the context budget the server
/// summarises it: large strings collapse to `{"_len": N}`, arrays keep only their
/// first element, over-budget/over-depth subtrees become `{"_truncated": …}` /
/// `{"_count": …}` / `{"_keys": …}`. A locator (`_ref` / `_store` / `_uri`) means
/// the real payload lives in the result tier and is not here at all.
///
/// Such a path *resolves* — that is the trap. `{{ fetch.data.filler }}` finds
/// `{"_len": 1500000}` and renders it, so the consuming step received a stub,
/// reported success, and the execution completed with wrong data. Measured in
/// prod-shaped kind runs: 25/25 executions, and a scalar from the SAME object
/// (`{{ fetch.data.n }}` → 1500000) resolved correctly, which is what makes it
/// look like real data.
///
/// The value is present; it is just not the value the template asked for.
fn is_summary_stub(v: &serde_json::Value) -> bool {
    match v {
        serde_json::Value::Object(m) => {
            m.contains_key("_len")
                || m.contains_key("_truncated")
                || m.contains_key("_count")
                || m.contains_key("_keys")
                || m.contains_key("_ref")
                || m.contains_key("_store")
                || m.contains_key("_uri")
        }
        _ => false,
    }
}

/// Scheme of every result-tier locator the worker emits: `_ref` is either the
/// legacy durable ref (`noetl://execution/<eid>/result/<step>/<id>`) or the
/// canonical logical URI, and `_uri` is always the canonical logical URI
/// (`noetl://<tenant>/<project>/results/...`; worker_command.rs
/// `build_call_done_result`, `cycle_logical_uri`).
const RESULT_LOCATOR_SCHEME: &str = "noetl://";

/// Is `v` an externalised result reference: an object whose top-level `_ref`
/// or `_uri` is a STRING starting with `noetl://` (noetl/server#595)? Its real
/// payload is not in the server context, only a bounded summary.
///
/// An ordinary object that merely has such a key (a CMS payload
/// `{"_type": "reference", "_ref": "abc"}`) is not a container, and neither is
/// a `_store`-only object: the worker can only fetch through a `_ref` / `_uri`
/// locator, so those keep eager rendering exactly as before #595.
pub fn is_reference_container(v: &serde_json::Value) -> bool {
    match v {
        serde_json::Value::Object(m) => ["_ref", "_uri"].iter().any(|k| {
            m.get(*k)
                .and_then(serde_json::Value::as_str)
                .is_some_and(|s| s.starts_with(RESULT_LOCATOR_SCHEME))
        }),
        _ => false,
    }
}

/// Depth bound of every locator search, the same as the worker's depth-8
/// `find_locator` walk (worker_command.rs `reference_locators`).
pub(crate) const LOCATOR_SEARCH_DEPTH: usize = 8;

/// Does `v` contain a node matching `hit` at any depth up to `max_depth` (`v`
/// itself is depth 0), through objects and arrays? noetl/server#595.
fn has_within(
    v: &serde_json::Value,
    max_depth: usize,
    hit: &dyn Fn(&serde_json::Value) -> bool,
) -> bool {
    if hit(v) {
        return true;
    }
    if max_depth == 0 {
        return false;
    }
    match v {
        serde_json::Value::Object(m) => m.values().any(|c| has_within(c, max_depth - 1, hit)),
        serde_json::Value::Array(a) => a.iter().any(|c| has_within(c, max_depth - 1, hit)),
        _ => false,
    }
}

/// Every reference container ([`is_reference_container`]) in `v` up to
/// `max_depth` (`v` itself is depth 0), through objects and arrays.
fn collect_reference_containers<'a>(
    v: &'a serde_json::Value,
    max_depth: usize,
    out: &mut Vec<&'a serde_json::Value>,
) {
    if is_reference_container(v) {
        out.push(v);
    }
    if max_depth == 0 {
        return;
    }
    match v {
        serde_json::Value::Object(m) => m
            .values()
            .for_each(|c| collect_reference_containers(c, max_depth - 1, out)),
        serde_json::Value::Array(a) => a
            .iter()
            .for_each(|c| collect_reference_containers(c, max_depth - 1, out)),
        _ => {}
    }
}

/// The hydration candidate the worker derives from a `steps.<name>` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkerLocator {
    /// The legacy `reference.ref` / first `_ref` (the worker's fetch key).
    pub(crate) legacy: String,
    /// The canonical logical URI, when present.
    pub(crate) canonical: Option<String>,
    /// Found through a `reference` block (Shape 1): the step's WHOLE result
    /// was externalised, so the flat root binding is its summary.
    pub(crate) reference_block: bool,
}

/// The worker's Shape 1 lookup: the `reference` object at
/// `/context/result/reference` (or, only when that pointer is absent,
/// `/reference`) and its string `ref`. O(1): no walk of the result.
fn reference_block_ref(entry: &serde_json::Value) -> Option<(&serde_json::Value, &str)> {
    let reference = entry
        .pointer("/context/result/reference")
        .or_else(|| entry.pointer("/reference"))?;
    let legacy = reference.get("ref").and_then(serde_json::Value::as_str)?;
    Some((reference, legacy))
}

/// Port of the worker's `reference_locators` (worker_command.rs), the ONLY
/// source of `resolve_context_references` candidates: Shape 1, a `reference`
/// object with a string `ref` at `/context/result/reference` (or, only when
/// that pointer is absent, `/reference`); otherwise Shape 2, the first string
/// `_ref` at depth <= 8 with its sibling `_uri`. `None` = the worker cannot
/// hydrate this step. Replaces input_binding's former
/// `steps_entry_carries_reference` (which also accepted `/reference` when
/// `/context/result/reference` existed without a `ref`). noetl/server#595.
pub(crate) fn worker_reference_locators(entry: &serde_json::Value) -> Option<WorkerLocator> {
    fn find_locator(v: &serde_json::Value, depth: usize) -> Option<(String, Option<String>)> {
        if depth > LOCATOR_SEARCH_DEPTH {
            return None;
        }
        match v {
            serde_json::Value::Object(o) => {
                if let Some(r) = o.get("_ref").and_then(serde_json::Value::as_str) {
                    let uri = o
                        .get("_uri")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string);
                    return Some((r.to_string(), uri));
                }
                o.values().find_map(|c| find_locator(c, depth + 1))
            }
            serde_json::Value::Array(a) => a.iter().find_map(|c| find_locator(c, depth + 1)),
            _ => None,
        }
    }
    if let Some((reference, legacy)) = reference_block_ref(entry) {
        let canonical = reference
            .get("uri")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .or_else(|| find_locator(entry, 0).and_then(|(_, c)| c));
        return Some(WorkerLocator {
            legacy: legacy.to_string(),
            canonical,
            reference_block: true,
        });
    }
    find_locator(entry, 0).map(|(legacy, canonical)| WorkerLocator {
        legacy,
        canonical,
        reference_block: false,
    })
}

/// Does reference container `c` name the same result as `loc`? Its `noetl://`
/// `_ref` / `_uri` strings must include the worker's legacy ref (the key the
/// worker always may fetch by: with resolve-by-URN off, or as its fallback)
/// or, when the worker knows one, its canonical URI; and none of them may be
/// a locator equal to neither (no contradiction).
///
/// The canonical-only case is the raw `NOETL_RESULT_MINT_AUTHORITATIVE`
/// worker shape (`context.data = {_ref: C, _uri: C}` while `reference.ref`
/// stays legacy and `reference.uri` is `C`), seen wherever the server's
/// `with_ref_accessors` rewrite has not run. When the worker has NO canonical
/// URI for the step (`reference` without `uri` and no `_uri` anywhere in the
/// entry), a container holding only `C` cannot be tied to the legacy fetch
/// key, so it does not match and the leaf stays eager (as before #595).
fn locator_matches(c: &serde_json::Value, loc: &WorkerLocator) -> bool {
    let locators: Vec<&str> = ["_ref", "_uri"]
        .iter()
        .filter_map(|k| c.get(*k).and_then(serde_json::Value::as_str))
        .filter(|s| s.starts_with(RESULT_LOCATOR_SCHEME))
        .collect();
    let canonical = loc.canonical.as_deref();
    let names_candidate = locators.contains(&loc.legacy.as_str())
        || canonical.is_some_and(|canon| locators.contains(&canon));
    names_candidate
        && locators
            .iter()
            .all(|s| *s == loc.legacy || canonical.is_none_or(|canon| canon == *s))
}

/// The reference containers in `context[root]` that ARE step `root`'s own
/// externalised result as the worker will hydrate it (noetl/server#595).
/// Empty (so: eager rendering, as before #595) unless ALL of:
/// - `root` is not a [`REFERENCE_ALIAS_ROOTS`] alias;
/// - `context["steps"][root]` exists and the worker derives a candidate from
///   it ([`worker_reference_locators`]): `resolve_context_references` only
///   hydrates step names, so a loop `item`, a `set:` copy or a workload value
///   holding a locator can never be hydrated;
/// - the container is the root itself or `root.data`, or, only when the
///   candidate comes from a `reference` block (the whole result externalised,
///   so the root binding IS its summary), any container within
///   [`LOCATOR_SEARCH_DEPTH`]. A locator embedded in an inline result (a child
///   ref at `fan.data.report`) is not the step's own result;
/// - its `noetl://` `_ref` / `_uri` matches the candidate ([`locator_matches`]):
///   a mismatched candidate would hydrate a different payload. If the root or
///   `root.data` carries a locator that does NOT match, nothing counts.
///
/// Duplicates (the root found again by the deep walk) are harmless: callers
/// only test membership.
pub(crate) fn own_reference_containers<'a>(
    context: &'a HashMap<String, serde_json::Value>,
    root: &str,
) -> Vec<&'a serde_json::Value> {
    if REFERENCE_ALIAS_ROOTS.contains(&root) {
        return Vec::new();
    }
    let (Some(serde_json::Value::Object(steps)), Some(v)) =
        (context.get("steps"), context.get(root))
    else {
        return Vec::new();
    };
    let Some(entry) = steps.get(root) else {
        return Vec::new();
    };
    // The root's own top-level containers (root or `root.data`): O(1).
    let top: Vec<&serde_json::Value> = std::iter::once(v)
        .chain(v.get("data"))
        .filter(|c| is_reference_container(c))
        .collect();
    // Fast path (behaviour-neutral): with no top-level container, only a
    // `reference`-block candidate can yield deeper containers, and a Shape 2
    // candidate could only qualify through `top`. So an ordinary inline step
    // result is not walked by `worker_reference_locators` for every leaf.
    if top.is_empty() && reference_block_ref(entry).is_none() {
        return Vec::new();
    }
    let Some(loc) = worker_reference_locators(entry) else {
        return Vec::new();
    };
    // The root's own top-level locator, when present, must match: otherwise
    // the candidate names another result and nothing under this root counts.
    if !top.iter().all(|c| locator_matches(c, &loc)) {
        return Vec::new();
    }
    let mut found = top;
    if loc.reference_block {
        collect_reference_containers(v, LOCATOR_SEARCH_DEPTH, &mut found);
    }
    found.retain(|c| locator_matches(c, &loc));
    found
}

/// Context roots that are namespace ALIASES of the whole context (`ctx`,
/// `workload`, the build-time shims) or the `steps` envelope map. A reference
/// below them (`{{ ctx.search.offers }}`) is not recognised: the worker's
/// `accessor_paths` ignores step names preceded by `.`, so deferring would
/// fetch nothing (worker follow-up). They keep eager rendering.
pub(crate) const REFERENCE_ALIAS_ROOTS: [&str; 3] = ["ctx", "workload", "steps"];

/// Filters with VERIFIED server/worker parity (noetl/server#595): a template
/// may be reference-deferred only if every filter it applies is listed here.
/// Any other filter keeps eager rendering exactly as before.
///
/// Both sides resolve minijinja 2.24.0 (server `Cargo.lock`, noetl-tools 6.4.2
/// `Cargo.lock`; both `version = "2.5"` with default features, so `builtins`).
/// - `default`: custom on BOTH sides with identical code (undefined or none ->
///   the argument, else `""`; template.rs `filter_default`, noetl-tools
///   `filter_default`).
/// - `abs`, `round`, `lines`: minijinja builtins that neither engine overrides,
///   so both run the same code, and whose result cannot depend on how a map is
///   represented (the worker wraps every object in `StepResultProxy`: no known
///   length, `.result` fall-through). They accept only numbers / strings; any
///   other input errors on both sides.
///
/// Deliberately excluded:
/// - `d`: server = minijinja builtin `default` (keeps an explicit none), worker
///   = custom `filter_default` (replaces none): different results.
/// - Custom on either side: `int`, `float`, `tojson`, `fromjson`, `length`,
///   `len`, `upper`, `lower`, `trim`, `replace`, `split`, `join`, `first`,
///   `last`, `b64encode`, `b64decode`, `string`, `keys`, `values`, `items`,
///   `get`, `safe` (argument / error / edge-case behaviour differs, or the
///   filter is absent on the worker).
/// - Builtins whose result can observe the proxy representation (iterate,
///   measure, stringify or attribute-walk a map): `count`, `dictsort`,
///   `reverse`, `attr`, `min`, `max`, `sort`, `list`, `bool`, `batch`,
///   `slice`, `sum`, `select`, `reject`, `selectattr`, `rejectattr`, `map`,
///   `groupby`, `unique`, `chain`, `zip`, `pprint`, `format`, `urlencode`,
///   `escape`/`e`, `title`, `capitalize`, `indent`.
pub(crate) const REFERENCE_PARITY_FILTERS: [&str; 4] = ["default", "abs", "round", "lines"];

/// Conservative source scan: does `s` apply a filter outside
/// [`REFERENCE_PARITY_FILTERS`], or contain a `{% filter %}` block? minijinja
/// does not expose a template's filter names (its AST is behind the unstable
/// `unstable_machinery` feature), so this looks at every `|` followed by
/// optional whitespace and an identifier, in expressions and statements alike
/// (`{% set x = a | f %}`). A `|` not followed by an allowlisted identifier
/// (also one inside a string literal) counts as an unverified filter, and any
/// `{% filter ... %}` block is treated as unverified regardless of its name. A
/// false positive only makes the leaf render eagerly, as before #595.
fn uses_filter_without_worker_parity(s: &str) -> bool {
    let ident = |rest: &str| -> usize {
        rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(rest.len())
    };
    let pipe_filter = s.match_indices('|').any(|(i, _)| {
        let rest = s[i + 1..].trim_start();
        !REFERENCE_PARITY_FILTERS.contains(&&rest[..ident(rest)])
    });
    let filter_block = s.match_indices("{%").any(|(i, _)| {
        let rest = s[i + 2..].trim_start_matches(['-', '+', '~']).trim_start();
        &rest[..ident(rest)] == "filter"
    });
    pipe_filter || filter_block
}

/// Is the dotted `path` UNUSABLE on the server because it reads into an
/// externalised result reference ([`is_reference_container`]) — noetl/server#595?
///
/// Only the root's OWN reference containers count
/// ([`own_reference_containers`]: `steps.<root>` is hydratable by the worker
/// and its locator matches); with none, this is `false` and the leaf keeps
/// eager rendering exactly as before #595. Walks the path from its root.
/// `under_ref` is set as soon as any visited object (the root or an
/// intermediate one) is an own container. Then:
/// - a missing segment, or a walk into an array (`search.data.rows[10]` is
///   reported as `search.data.rows`), is unresolved when `under_ref`, otherwise
///   resolved (eager, as before);
/// - a walk past a scalar or null is resolved (`false`): it yields undefined on
///   either side, as in [`path_resolves`] and the worker's `path_satisfiable`;
/// - the bare root (`{{ search }}`, also what `{{ search['x'] }}` reports,
///   since minijinja's `GetItem` breaks the attribute chain) is unresolved
///   when it holds an own container within [`LOCATOR_SEARCH_DEPTH`];
/// - any other landed value is unresolved when `under_ref` and it is or
///   deep-contains collapsed bulk ([`contains_summary_bulk`]: an array, a
///   summariser marker or a locator), or when it is or directly holds an own
///   container (the flat shape `{status, data: {_ref, _uri}}`).
///
/// So scalars present on the summary (`search._ref`, `search._uri`,
/// `search._store`, `search.status`) still render eagerly. Absent roots and the
/// [`REFERENCE_ALIAS_ROOTS`] return `false`. [`path_resolves`], which the
/// pipeline renderer uses, is deliberately left unchanged.
fn reference_path_unresolved(context: &HashMap<String, serde_json::Value>, path: &str) -> bool {
    let mut segs = path.split('.').peekable();
    let root = match segs.next() {
        Some(r) if !r.is_empty() => r,
        _ => return false,
    };
    let own = own_reference_containers(context, root);
    if own.is_empty() {
        return false;
    }
    let is_own = |v: &serde_json::Value| own.iter().any(|o| std::ptr::eq(*o, v));
    let Some(mut cur) = context.get(root) else {
        return false;
    };
    if segs.peek().is_none() {
        return has_within(cur, LOCATOR_SEARCH_DEPTH, &is_own);
    }
    let mut under_ref = is_own(cur);
    for seg in segs {
        match cur {
            serde_json::Value::Object(m) => match m.get(seg) {
                Some(v) => {
                    cur = v;
                    under_ref |= is_own(cur);
                }
                None => return under_ref,
            },
            serde_json::Value::Array(_) => return under_ref,
            _ => return false,
        }
    }
    (under_ref && contains_summary_bulk(cur))
        || is_own(cur)
        || matches!(cur, serde_json::Value::Object(m) if m.values().any(is_own))
}

/// Does `v` contain (at any depth, itself included) data the summariser has
/// collapsed: an array (kept to its head), a marker object (`_len`,
/// `_truncated`, `_count`, `_keys`, the same set as [`is_summary_stub`]) or a
/// result-tier locator (`_ref` / `_store` / `_uri`)? Server-side equivalent of
/// the worker's `contains_summary_bulk`.
fn contains_summary_bulk(v: &serde_json::Value) -> bool {
    match v {
        serde_json::Value::Array(_) => true,
        serde_json::Value::Object(m) => is_summary_stub(v) || m.values().any(contains_summary_bulk),
        _ => false,
    }
}

/// Does `path` resolve to a **usable** value in `context`?
///
/// ⚠ "Usable" excludes a summary stub (noetl/server#445). A path that lands on a
/// stub is reported as NOT resolved, so `render_value_deferring_unresolved`
/// defers the template verbatim and the worker re-renders it after
/// `resolve_context_references` has hydrated the real payload. That worker-side
/// resolution already exists and already decides correctly — it was simply too
/// late, because the server had rendered the stub into the args first.
fn path_resolves(context: &HashMap<String, serde_json::Value>, path: &str) -> bool {
    let mut segs = path.split('.');
    let root = match segs.next() {
        Some(r) if !r.is_empty() => r,
        _ => return false,
    };
    let mut cur = match context.get(root) {
        Some(v) => v,
        None => return false,
    };
    for seg in segs {
        match cur {
            serde_json::Value::Object(m) => match m.get(seg) {
                Some(v) => cur = v,
                None => return false,
            },
            _ => return true,
        }
    }
    // ⚠ Landed on a value — but a stub is not the value the template asked for.
    !is_summary_stub(cur)
}

/// Convert a JSON HashMap to a minijinja Value.
fn json_to_value(json: &HashMap<String, serde_json::Value>) -> Value {
    let converted: HashMap<String, Value> = json
        .iter()
        .map(|(k, v)| (k.clone(), json_value_to_minijinja(v)))
        .collect();
    Value::from_object(converted)
}

/// Convert a serde_json::Value to a minijinja Value.
fn json_value_to_minijinja(value: &serde_json::Value) -> Value {
    match value {
        serde_json::Value::Null => Value::UNDEFINED,
        serde_json::Value::Bool(b) => Value::from(*b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Value::from(i)
            } else if let Some(f) = n.as_f64() {
                Value::from(f)
            } else {
                Value::UNDEFINED
            }
        }
        serde_json::Value::String(s) => Value::from(s.as_str()),
        serde_json::Value::Array(arr) => {
            let items: Vec<Value> = arr.iter().map(json_value_to_minijinja).collect();
            Value::from(items)
        }
        serde_json::Value::Object(map) => {
            let items: HashMap<String, Value> = map
                .iter()
                .map(|(k, v)| (k.clone(), json_value_to_minijinja(v)))
                .collect();
            Value::from_object(items)
        }
    }
}

// ============================================================================
// Custom Filters
// ============================================================================

/// Base64 encode filter.
fn filter_b64encode(value: &Value) -> Result<String, Error> {
    let s = value.to_string();
    Ok(BASE64.encode(s.as_bytes()))
}

/// Base64 decode filter.
fn filter_b64decode(value: &Value) -> Result<String, Error> {
    let s = value.to_string();
    let decoded = BASE64.decode(s.as_bytes()).map_err(|e| {
        Error::new(
            ErrorKind::InvalidOperation,
            format!("b64decode error: {}", e),
        )
    })?;
    String::from_utf8(decoded)
        .map_err(|e| Error::new(ErrorKind::InvalidOperation, format!("utf8 error: {}", e)))
}

/// JSON encode filter.
fn filter_tojson(value: &Value) -> Result<String, Error> {
    // Convert Value back to JSON
    let json_val = minijinja_to_json(value);
    serde_json::to_string(&json_val)
        .map_err(|e| Error::new(ErrorKind::InvalidOperation, format!("tojson error: {}", e)))
}

/// JSON decode filter.
fn filter_fromjson(value: &Value) -> Result<Value, Error> {
    let s = value.to_string();
    let json_val: serde_json::Value = serde_json::from_str(&s).map_err(|e| {
        Error::new(
            ErrorKind::InvalidOperation,
            format!("fromjson error: {}", e),
        )
    })?;
    Ok(json_value_to_minijinja(&json_val))
}

/// Default value filter.
fn filter_default(value: &Value, default: Option<&Value>) -> Value {
    if value.is_undefined() || value.is_none() {
        default.cloned().unwrap_or(Value::from(""))
    } else {
        value.clone()
    }
}

/// Convert to integer filter.
fn filter_int(value: &Value) -> Result<i64, Error> {
    if let Some(i) = value.as_i64() {
        return Ok(i);
    }
    let s = value.to_string();
    // Try parsing as float first then convert to int
    if let Ok(f) = s.parse::<f64>() {
        return Ok(f as i64);
    }
    s.parse::<i64>()
        .map_err(|e| Error::new(ErrorKind::InvalidOperation, format!("int error: {}", e)))
}

/// Convert to float filter.
fn filter_float(value: &Value) -> Result<f64, Error> {
    if let Some(i) = value.as_i64() {
        return Ok(i as f64);
    }
    let s = value.to_string();
    s.parse::<f64>()
        .map_err(|e| Error::new(ErrorKind::InvalidOperation, format!("float error: {}", e)))
}

/// Convert to string filter.
fn filter_string(value: &Value) -> String {
    value.to_string()
}

/// Lowercase filter.
fn filter_lower(value: &Value) -> String {
    value.to_string().to_lowercase()
}

/// Uppercase filter.
fn filter_upper(value: &Value) -> String {
    value.to_string().to_uppercase()
}

/// Trim whitespace filter.
fn filter_trim(value: &Value) -> String {
    value.to_string().trim().to_string()
}

/// Split string filter.
fn filter_split(value: &Value, sep: Option<&Value>) -> Vec<String> {
    let s = value.to_string();
    let separator = sep
        .map(|v| v.to_string())
        .unwrap_or_else(|| " ".to_string());
    s.split(&separator).map(|s| s.to_string()).collect()
}

/// Join list filter.
fn filter_join(value: &Value, sep: Option<&Value>) -> Result<String, Error> {
    let separator = sep.map(|v| v.to_string()).unwrap_or_default();
    let iter = value
        .try_iter()
        .map_err(|_| Error::new(ErrorKind::InvalidOperation, "join requires a sequence"))?;
    let items: Vec<String> = iter.map(|v| v.to_string()).collect();
    Ok(items.join(&separator))
}

/// Get first element filter.
fn filter_first(value: &Value) -> Result<Value, Error> {
    let mut iter = value
        .try_iter()
        .map_err(|_| Error::new(ErrorKind::InvalidOperation, "first requires a sequence"))?;
    iter.next()
        .ok_or_else(|| Error::new(ErrorKind::InvalidOperation, "sequence is empty"))
}

/// Get last element filter.
fn filter_last(value: &Value) -> Result<Value, Error> {
    let iter = value
        .try_iter()
        .map_err(|_| Error::new(ErrorKind::InvalidOperation, "last requires a sequence"))?;
    iter.last()
        .ok_or_else(|| Error::new(ErrorKind::InvalidOperation, "sequence is empty"))
}

/// Length filter.
fn filter_length(value: &Value) -> Result<usize, Error> {
    if let Some(s) = value.as_str() {
        return Ok(s.len());
    }
    if let Some(len) = value.len() {
        return Ok(len);
    }
    Err(Error::new(
        ErrorKind::InvalidOperation,
        "length requires string, sequence, or mapping",
    ))
}

/// Get dict keys filter.
fn filter_keys(value: &Value) -> Result<Vec<String>, Error> {
    if value.kind() != ValueKind::Map {
        return Err(Error::new(
            ErrorKind::InvalidOperation,
            "keys requires a mapping",
        ));
    }
    let iter = value
        .try_iter()
        .map_err(|_| Error::new(ErrorKind::InvalidOperation, "cannot iterate keys"))?;
    Ok(iter.map(|v| v.to_string()).collect())
}

/// Get dict values filter.
fn filter_values(value: &Value) -> Result<Vec<Value>, Error> {
    if value.kind() != ValueKind::Map {
        return Err(Error::new(
            ErrorKind::InvalidOperation,
            "values requires a mapping",
        ));
    }
    let iter = value
        .try_iter()
        .map_err(|_| Error::new(ErrorKind::InvalidOperation, "cannot iterate values"))?;
    let mut result = Vec::new();
    for key in iter {
        if let Ok(val) = value.get_item(&key) {
            result.push(val);
        }
    }
    Ok(result)
}

/// Get dict items filter (as list of [key, value] pairs).
fn filter_items(value: &Value) -> Result<Vec<Vec<Value>>, Error> {
    if value.kind() != ValueKind::Map {
        return Err(Error::new(
            ErrorKind::InvalidOperation,
            "items requires a mapping",
        ));
    }
    let iter = value
        .try_iter()
        .map_err(|_| Error::new(ErrorKind::InvalidOperation, "cannot iterate items"))?;
    let mut result = Vec::new();
    for key in iter {
        if let Ok(val) = value.get_item(&key) {
            result.push(vec![key.clone(), val]);
        }
    }
    Ok(result)
}

/// Get value from dict by key.
fn filter_get(value: &Value, key: &Value) -> Value {
    value.get_item(key).unwrap_or(Value::UNDEFINED)
}

/// Mark as safe (no-op in our implementation).
fn filter_safe(value: &Value) -> Value {
    value.clone()
}

// ============================================================================
// Custom Tests
// ============================================================================

/// Test if value is defined.
fn test_defined(value: &Value) -> bool {
    !value.is_undefined()
}

/// Test if value is undefined.
fn test_undefined(value: &Value) -> bool {
    value.is_undefined()
}

/// Test if value is none/null.
fn test_none(value: &Value) -> bool {
    value.is_none()
}

/// Test if value is a string.
fn test_string(value: &Value) -> bool {
    value.kind() == ValueKind::String
}

/// Test if value is a number.
fn test_number(value: &Value) -> bool {
    value.kind() == ValueKind::Number
}

/// Test if value is a sequence (list).
fn test_sequence(value: &Value) -> bool {
    value.kind() == ValueKind::Seq
}

/// Test if value is a mapping (dict).
fn test_mapping(value: &Value) -> bool {
    value.kind() == ValueKind::Map
}

/// Convert minijinja Value back to serde_json::Value.
fn minijinja_to_json(value: &Value) -> serde_json::Value {
    if value.is_undefined() || value.is_none() {
        return serde_json::Value::Null;
    }
    // Check for bool by testing is_true and kind
    if value.kind() == ValueKind::Bool {
        return serde_json::Value::Bool(value.is_true());
    }
    if let Some(i) = value.as_i64() {
        return serde_json::Value::Number(i.into());
    }
    if let Some(s) = value.as_str() {
        return serde_json::Value::String(s.to_string());
    }
    if value.kind() == ValueKind::Seq {
        if let Ok(iter) = value.try_iter() {
            let arr: Vec<serde_json::Value> = iter.map(|v| minijinja_to_json(&v)).collect();
            return serde_json::Value::Array(arr);
        }
    }
    if value.kind() == ValueKind::Map {
        let mut map = serde_json::Map::new();
        if let Ok(iter) = value.try_iter() {
            for key in iter {
                if let Ok(val) = value.get_item(&key) {
                    map.insert(key.to_string(), minijinja_to_json(&val));
                }
            }
        }
        return serde_json::Value::Object(map);
    }
    // Fallback to string
    serde_json::Value::String(value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_context() -> HashMap<String, serde_json::Value> {
        let mut ctx = HashMap::new();
        ctx.insert("name".to_string(), serde_json::json!("Alice"));
        ctx.insert("age".to_string(), serde_json::json!(30));
        ctx.insert("active".to_string(), serde_json::json!(true));
        ctx.insert(
            "items".to_string(),
            serde_json::json!(["apple", "banana", "cherry"]),
        );
        ctx.insert(
            "user".to_string(),
            serde_json::json!({"email": "alice@example.com", "id": 123}),
        );
        ctx
    }

    #[test]
    fn test_jinja_conditional_short_circuits_on_undefined_else_branch() {
        // noetl/ai-meta#67 — pin the renderer's handling of
        // `{{ A if A else B.x }}` when only A is in the context
        // and B is undefined.  Expected per Chainable undefined +
        // Jinja2 semantics: short-circuit picks `A.x`, never
        // accesses `B.x` → renders to A's value (or attribute).
        // This is the surface symptom of #67 but NOT the root
        // cause — the actual bug was upstream in the orchestrator's
        // R4 fan-in barrier, not the template engine; the renderer
        // itself is well-behaved.  Test kept to defend against
        // regression in Chainable semantics.
        let mut ctx = HashMap::new();
        ctx.insert(
            "process_high".to_string(),
            serde_json::json!({
                "category": "high",
                "processed": 30
            }),
        );
        // NO process_low in ctx.

        let renderer = TemplateRenderer::new();
        let s = renderer
            .render(
                "{{ process_high.category if process_high else process_low.category }}",
                &ctx,
            )
            .expect("render should succeed under Chainable undefined");
        println!("PROBE RENDER OUTPUT: {:?}", s);
        assert_eq!(s, "high", "expected 'high' from short-circuit; got {:?}", s);
    }

    #[test]
    fn test_simple_variable() {
        let renderer = TemplateRenderer::new();
        let ctx = make_context();

        let result = renderer.render("Hello, {{ name }}!", &ctx).unwrap();
        assert_eq!(result, "Hello, Alice!");
    }

    #[test]
    fn test_no_template() {
        let renderer = TemplateRenderer::new();
        let ctx = make_context();

        let result = renderer.render("Plain text", &ctx).unwrap();
        assert_eq!(result, "Plain text");
    }

    #[test]
    fn test_nested_variable() {
        let renderer = TemplateRenderer::new();
        let ctx = make_context();

        let result = renderer.render("Email: {{ user.email }}", &ctx).unwrap();
        assert_eq!(result, "Email: alice@example.com");
    }

    #[test]
    fn test_b64encode_filter() {
        let renderer = TemplateRenderer::new();
        let ctx = make_context();

        let result = renderer.render("{{ name | b64encode }}", &ctx).unwrap();
        assert_eq!(result, "QWxpY2U=");
    }

    #[test]
    fn test_default_filter() {
        let renderer = TemplateRenderer::new();
        let ctx = make_context();

        let result = renderer
            .render("{{ missing | default('fallback') }}", &ctx)
            .unwrap();
        assert_eq!(result, "fallback");
    }

    #[test]
    fn test_lower_upper_filters() {
        let renderer = TemplateRenderer::new();
        let ctx = make_context();

        let result = renderer.render("{{ name | lower }}", &ctx).unwrap();
        assert_eq!(result, "alice");

        let result = renderer.render("{{ name | upper }}", &ctx).unwrap();
        assert_eq!(result, "ALICE");
    }

    #[test]
    fn test_length_filter() {
        let renderer = TemplateRenderer::new();
        let ctx = make_context();

        let result = renderer.render("{{ items | length }}", &ctx).unwrap();
        assert_eq!(result, "3");
    }

    #[test]
    fn test_first_last_filters() {
        let renderer = TemplateRenderer::new();
        let ctx = make_context();

        let result = renderer.render("{{ items | first }}", &ctx).unwrap();
        assert_eq!(result, "apple");

        let result = renderer.render("{{ items | last }}", &ctx).unwrap();
        assert_eq!(result, "cherry");
    }

    #[test]
    fn test_join_filter() {
        let renderer = TemplateRenderer::new();
        let ctx = make_context();

        let result = renderer.render("{{ items | join(', ') }}", &ctx).unwrap();
        assert_eq!(result, "apple, banana, cherry");
    }

    #[test]
    fn test_conditional() {
        let renderer = TemplateRenderer::new();
        let ctx = make_context();

        let result = renderer
            .render("{% if active %}Active{% else %}Inactive{% endif %}", &ctx)
            .unwrap();
        assert_eq!(result, "Active");
    }

    #[test]
    fn test_for_loop() {
        let renderer = TemplateRenderer::new();
        let ctx = make_context();

        let result = renderer
            .render("{% for item in items %}{{ item }} {% endfor %}", &ctx)
            .unwrap();
        assert_eq!(result, "apple banana cherry ");
    }

    #[test]
    fn test_evaluate_condition() {
        let renderer = TemplateRenderer::new();
        let ctx = make_context();

        assert!(renderer.evaluate_condition("age > 25", &ctx).unwrap());
        assert!(!renderer.evaluate_condition("age < 25", &ctx).unwrap());
        assert!(renderer.evaluate_condition("active", &ctx).unwrap());
    }

    #[test]
    fn test_render_to_value_json() {
        let renderer = TemplateRenderer::new();
        let mut ctx = HashMap::new();
        ctx.insert("data".to_string(), serde_json::json!({"key": "value"}));

        let result = renderer
            .render_to_value("{{ data | tojson }}", &ctx)
            .unwrap();
        assert_eq!(result, serde_json::json!({"key": "value"}));
    }

    #[test]
    fn test_render_to_value_number() {
        let renderer = TemplateRenderer::new();
        let ctx = make_context();

        let result = renderer.render_to_value("{{ age }}", &ctx).unwrap();
        assert_eq!(result, serde_json::json!(30));
    }

    #[test]
    fn test_render_value_nested() {
        let renderer = TemplateRenderer::new();
        let ctx = make_context();

        let value = serde_json::json!({
            "greeting": "Hello, {{ name }}!",
            "info": {
                "age_str": "Age: {{ age }}"
            }
        });

        let result = renderer.render_value(&value, &ctx).unwrap();
        assert_eq!(result["greeting"], "Hello, Alice!");
        assert_eq!(result["info"]["age_str"], "Age: 30");
    }

    // -----------------------------------------------------------------
    // noetl/ai-meta#89 — a JSON `null` field in a step result, when the
    // whole envelope is re-injected into a downstream input via the
    // single-expression `{{ step }}` reference, must round-trip as JSON
    // `null` (not the JS token `undefined`) so the consuming step
    // receives a parsed object, not an unparseable `str`.
    // -----------------------------------------------------------------

    #[test]
    fn test_issue_89_null_field_in_whole_object_reference() {
        let renderer = TemplateRenderer::new();
        let mut ctx = HashMap::new();
        ctx.insert(
            "fetch_page".to_string(),
            serde_json::json!({
                "body": {
                    "next_cursor": null,
                    "limit": 10,
                    "events": [{"id": 31}, {"id": 32}]
                },
                "status_code": 200
            }),
        );
        let out = renderer.render_to_value("{{ fetch_page }}", &ctx).unwrap();
        assert!(out.is_object(), "expected parsed object, got: {:?}", out);
        assert!(
            out["body"]["next_cursor"].is_null(),
            "next_cursor must be JSON null, got: {:?}",
            out["body"]["next_cursor"]
        );
        assert_eq!(out["body"]["limit"], serde_json::json!(10));
        assert_eq!(out["body"]["events"][1]["id"], serde_json::json!(32));
        assert_eq!(out["status_code"], serde_json::json!(200));
    }

    #[test]
    fn test_issue_89_top_level_null_field_round_trips() {
        // The terminal cursor page shape: `next_cursor` lives directly
        // on the rendered object, mirroring the real API envelope's
        // `{"events": [...], "next_cursor": null, "limit": 10}`.
        let renderer = TemplateRenderer::new();
        let mut ctx = HashMap::new();
        ctx.insert(
            "page".to_string(),
            serde_json::json!({
                "events": [{"id": 35}],
                "next_cursor": null,
                "limit": 10
            }),
        );
        let out = renderer.render_to_value("{{ page }}", &ctx).unwrap();
        assert!(out.is_object(), "expected parsed object, got: {:?}", out);
        assert!(out["next_cursor"].is_null());
        // Round-trip equality against the original (null preserved).
        assert_eq!(
            out,
            serde_json::json!({
                "events": [{"id": 35}],
                "next_cursor": null,
                "limit": 10
            })
        );
    }

    #[test]
    fn test_issue_89_array_with_null_element_round_trips() {
        let renderer = TemplateRenderer::new();
        let mut ctx = HashMap::new();
        ctx.insert(
            "rows".to_string(),
            serde_json::json!([{"v": 1}, {"v": null}]),
        );
        let out = renderer.render_to_value("{{ rows }}", &ctx).unwrap();
        assert!(out.is_array(), "expected parsed array, got: {:?}", out);
        assert!(out[1]["v"].is_null());
    }

    #[test]
    fn test_issue_89_explicit_tojson_still_parses() {
        // A user who already wrote `| tojson` must not be double-piped;
        // the plain render is already valid JSON and parses directly.
        let renderer = TemplateRenderer::new();
        let mut ctx = HashMap::new();
        ctx.insert(
            "page".to_string(),
            serde_json::json!({"next_cursor": null, "limit": 10}),
        );
        let out = renderer
            .render_to_value("{{ page | tojson }}", &ctx)
            .unwrap();
        assert!(out.is_object());
        assert!(out["next_cursor"].is_null());
    }

    /// noetl/ai-meta#231. The FALSE direction is the one that matters: a
    /// `String("False")` is a non-empty string, so anything doing a bare
    /// truthiness check on it reads it as YES — silently running work that
    /// should have been skipped. The `true` case merely looked odd; this one
    /// flips a branch.
    #[test]
    fn a_python_style_bool_types_back_to_a_json_bool() {
        let renderer = TemplateRenderer::new();
        let mut ctx = HashMap::new();
        ctx.insert("yes".to_string(), serde_json::json!(true));
        ctx.insert("no".to_string(), serde_json::json!(false));
        assert_eq!(
            renderer.render_to_value("{{ yes }}", &ctx).unwrap(),
            serde_json::json!(true)
        );
        assert_eq!(
            renderer.render_to_value("{{ no }}", &ctx).unwrap(),
            serde_json::json!(false),
            "a false bool must not survive as the truthy string \"False\""
        );
    }

    /// The control. Widening the bool parse must NOT swallow values that are
    /// legitimately something else — `render_to_value` types config and loop
    /// values, where `"1"` is the number 1 and `"on"` is a string. This is why
    /// the helper matches two exact spellings rather than lower-casing and
    /// reusing `evaluate_condition`'s much wider falsy set.
    #[test]
    fn only_the_two_bool_spellings_are_re_typed() {
        let renderer = TemplateRenderer::new();
        let mut ctx = HashMap::new();
        for (k, v) in [("one", "1"), ("on", "on"), ("yes", "yes"), ("tru", "TRUE")] {
            ctx.insert(k.to_string(), serde_json::json!(v));
        }
        assert_eq!(
            renderer.render_to_value("{{ one }}", &ctx).unwrap(),
            serde_json::json!(1),
            "a numeric string stays a number, not a bool"
        );
        for k in ["on", "yes", "tru"] {
            let got = renderer
                .render_to_value(&format!("{{{{ {k} }}}}"), &ctx)
                .unwrap();
            assert!(got.is_string(), "{k} must stay a string, got {got:?}");
        }
    }

    #[test]
    fn test_issue_89_scalar_renders_unaffected() {
        // The retry only fires for container-shaped output; scalars keep
        // their existing typed parsing (number stays a number, etc.).
        let renderer = TemplateRenderer::new();
        let ctx = make_context();
        assert_eq!(
            renderer.render_to_value("{{ age }}", &ctx).unwrap(),
            serde_json::json!(30)
        );
        assert_eq!(
            renderer.render_to_value("{{ name }}", &ctx).unwrap(),
            serde_json::json!("Alice")
        );
        assert_eq!(
            renderer.render_to_value("{{ active }}", &ctx).unwrap(),
            serde_json::json!(true)
        );
    }
}

#[cfg(test)]
mod summary_stub_deferral {
    use super::*;
    use serde_json::json;

    fn ctx(v: serde_json::Value) -> HashMap<String, serde_json::Value> {
        let mut m = HashMap::new();
        m.insert("fetch".to_string(), v);
        m
    }

    /// The exact context shape captured from a kind run — noetl/server#445.
    fn observed() -> HashMap<String, serde_json::Value> {
        ctx(json!({
            "_ref": "noetl://execution/358608606267969536/result/fetch/358608619119316992",
            "_store": "db",
            "_uri": "noetl://default/default/results/358608606267969536/fetch/0/0/1",
            "data": { "filler": { "_len": 1500000 }, "n": 1500000 }
        }))
    }

    /// ⭐ The binding that silently received `{"_len": 1500000}` must now be
    /// treated as UNRESOLVED, so the server defers it and the worker hydrates.
    #[test]
    fn a_path_landing_on_a_stub_is_not_resolved() {
        let c = observed();
        assert!(
            !path_resolves(&c, "fetch.data.filler"),
            "a path landing on a `_len` stub must count as unresolved — it \
             resolves, which is the trap: the step gets a placeholder, reports \
             success, and the execution completes with wrong data"
        );
        assert!(
            !path_resolves(&c, "fetch"),
            "a reference container (_ref/_store/_uri) is a stub too — the real \
             payload lives in the result tier, not here"
        );
    }

    /// ⚠⚠ And the scalar from the SAME object must STILL resolve. This is the
    /// half that makes the bug invisible, and over-deferring it would put a
    /// store round-trip on every step that reads a length or an id.
    #[test]
    fn a_real_scalar_beside_the_stub_still_resolves() {
        let c = observed();
        assert!(
            path_resolves(&c, "fetch.data.n"),
            "a genuine scalar must still resolve — the summary keeps every key \
             and collapses only bulk, so reading `n` needs no hydration"
        );
        assert!(
            path_resolves(&c, "fetch.data"),
            "an object with real keys resolves"
        );
    }

    /// Ordinary values are untouched — this must not defer the whole world.
    #[test]
    fn ordinary_values_are_unaffected() {
        let c = ctx(json!({"rows": [1, 2, 3], "name": "x", "nested": {"a": {"b": 1}}}));
        for p in ["fetch.name", "fetch.nested.a.b", "fetch.rows", "fetch"] {
            assert!(path_resolves(&c, p), "{p} must still resolve");
        }
        assert!(
            !path_resolves(&c, "fetch.missing"),
            "a genuinely absent key stays unresolved"
        );
        assert!(
            !path_resolves(&c, "absent_root"),
            "an absent root stays unresolved"
        );
    }

    /// Every marker the summariser can emit is recognised.
    #[test]
    fn every_summariser_marker_counts_as_a_stub() {
        for k in [
            "_len",
            "_truncated",
            "_count",
            "_keys",
            "_ref",
            "_store",
            "_uri",
        ] {
            let mut m = serde_json::Map::new();
            m.insert(k.to_string(), json!(1));
            assert!(
                is_summary_stub(&serde_json::Value::Object(m)),
                "{k} must be recognised as a summariser marker"
            );
        }
        assert!(
            !is_summary_stub(&json!({"a": 1})),
            "an ordinary object is not a stub"
        );
        assert!(!is_summary_stub(&json!("text")), "a scalar is not a stub");
    }
}

/// noetl/server#623 Phase 1: exact-token-only typing behind
/// [`TemplateOptions::strict_types`], and the mixed-guard detector.
#[cfg(test)]
mod strict_types {
    use super::*;
    use serde_json::json;

    fn ctx(pairs: &[(&str, serde_json::Value)]) -> HashMap<String, serde_json::Value> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect()
    }

    fn strict() -> TemplateRenderer {
        TemplateRenderer::with_strict_types(true)
    }

    #[test]
    fn options_default_off_and_builders_set_them() {
        assert!(!TemplateRenderer::new().options().strict_types);
        assert!(!TemplateRenderer::default().options().strict_types);
        assert!(!TemplateOptions::default().strict_types);
        assert!(strict().options().strict_types);
        assert!(
            TemplateRenderer::with_options(TemplateOptions::default().with_strict_types(true))
                .options()
                .strict_types
        );
        assert!(
            !TemplateRenderer::with_strict_types(false)
                .options()
                .strict_types
        );
    }

    /// The acceptance case: a plain leaf keeps its text, leading zero included.
    #[test]
    fn strict_plain_leaves_stay_strings() {
        let r = strict();
        let c = ctx(&[]);
        assert_eq!(r.render_value(&json!("02134"), &c).unwrap(), json!("02134"));
        assert_eq!(r.render_value(&json!("True"), &c).unwrap(), json!("True"));
        assert_eq!(r.render_value(&json!("true"), &c).unwrap(), json!("true"));
        assert_eq!(r.render_value(&json!("1"), &c).unwrap(), json!("1"));
        assert_eq!(r.render_value(&json!("None"), &c).unwrap(), json!("None"));
        assert_eq!(
            r.render_value(&json!(""), &c).unwrap(),
            json!(""),
            "an empty leaf stays the empty string, not null"
        );
        assert_eq!(
            r.render_value(&json!("[1,2]"), &c).unwrap(),
            json!("[1,2]"),
            "plain JSON-looking text is not parsed in a config leaf"
        );
    }

    #[test]
    fn strict_mixed_leaf_stays_a_string() {
        let r = strict();
        let c = ctx(&[("n", json!(3))]);
        assert_eq!(
            r.render_value(&json!("id-{{ n }}"), &c).unwrap(),
            json!("id-3")
        );
        assert_eq!(
            r.render_value(&json!("{{ n }}{{ n }}"), &c).unwrap(),
            json!("33"),
            "two tokens are not one exact token: the text stays a string"
        );
    }

    #[test]
    fn strict_exact_token_is_still_typed() {
        let r = strict();
        let c = ctx(&[
            ("n", json!(3)),
            ("flag", json!(false)),
            ("obj", json!({"a": [1, null]})),
        ]);
        assert_eq!(r.render_value(&json!("{{ n }}"), &c).unwrap(), json!(3));
        assert_eq!(r.render_value(&json!(" {{ n }} "), &c).unwrap(), json!(3));
        assert_eq!(
            r.render_value(&json!("{{ flag }}"), &c).unwrap(),
            json!(false)
        );
        assert_eq!(
            r.render_value(&json!("{{ obj }}"), &c).unwrap(),
            json!({"a": [1, null]})
        );
    }

    /// Documented residual: typing reads the rendered text, so an exact token
    /// over a numeric-looking STRING value is still typed as a number.
    #[test]
    fn strict_exact_token_over_a_numeric_string_is_still_typed() {
        let r = strict();
        let c = ctx(&[("zip", json!("02134"))]);
        assert_eq!(
            r.render_value(&json!("{{ zip }}"), &c).unwrap(),
            json!(2134)
        );
    }

    #[test]
    fn strict_applies_to_nested_object_and_array_leaves() {
        let r = strict();
        let c = ctx(&[("n", json!(3)), ("token", json!("abc"))]);
        let config = json!({
            "headers": {"Authorization": "Bearer {{ token }}", "X-Id": "{{ n }}", "X-Zip": "02134"},
            "params": {"page": "1", "active": "true", "limit": "{{ n }}"},
            "body": {"zip": "02134", "flag": "True", "note": "", "list": ["007", "{{ n }}", 5, true, null]}
        });
        let want = json!({
            "headers": {"Authorization": "Bearer abc", "X-Id": 3, "X-Zip": "02134"},
            "params": {"page": "1", "active": "true", "limit": 3},
            "body": {"zip": "02134", "flag": "True", "note": "", "list": ["007", 3, 5, true, null]}
        });
        assert_eq!(r.render_value(&config, &c).unwrap(), want);
        assert_eq!(
            r.render_value_deferring_keychain(&config, &c).unwrap(),
            want,
            "the keychain-deferring walk types leaves the same way"
        );
        assert_eq!(
            r.render_value_deferring_unresolved(&config, &c).unwrap(),
            want,
            "the unresolved-deferring walk types leaves the same way"
        );
    }

    /// Deferred leaves are returned verbatim in both modes.
    #[test]
    fn strict_keeps_deferred_leaves_verbatim() {
        let r = strict();
        let c = ctx(&[]);
        let v = json!({"k": "{{ keychain.api.key }}", "u": "{{ iter.missing }}"});
        assert_eq!(
            r.render_value_deferring_keychain(&v, &c).unwrap()["k"],
            v["k"]
        );
        assert_eq!(
            r.render_value_deferring_unresolved(&v, &c).unwrap()["u"],
            v["u"]
        );
    }

    /// The default renderer is unchanged: plain leaves are typed as before
    /// (the parity table's `today` rows pin the same cases).
    #[test]
    fn default_mode_still_types_plain_leaves() {
        let r = TemplateRenderer::new();
        let c = ctx(&[("n", json!(3))]);
        assert_eq!(
            r.render_value(&json!({"zip": "02134", "flag": "True", "note": ""}), &c)
                .unwrap(),
            json!({"zip": 2134, "flag": true, "note": null})
        );
        assert_eq!(
            r.render_value(&json!("id-{{ n }}"), &c).unwrap(),
            json!("id-3")
        );
        assert_eq!(r.render_value(&json!("{{ n }}"), &c).unwrap(), json!(3));
    }

    /// Runtime guard evaluation is unchanged in strict mode: mixed guards are
    /// still truthy (the parser warns; strict consumers refuse at admission).
    #[test]
    fn mixed_guards_evaluate_the_same_in_both_modes() {
        let c = ctx(&[("a", json!(false)), ("x", json!("y"))]);
        for r in [TemplateRenderer::new(), strict()] {
            for g in ["{{ a }} == 'false'", "{{ a }} and x", "prefix {{ false }}"] {
                assert!(r.evaluate_condition(g, &c).unwrap(), "{g} stays truthy");
            }
            assert!(r.evaluate_condition("{{ x == 'y' }}", &c).unwrap());
            assert!(!r.evaluate_condition("{{ x == 'z' }}", &c).unwrap());
        }
    }

    #[test]
    fn exact_token_detector() {
        for t in ["{{ n }}", "  {{ n }}\n", "{{ x == 'y' }}", "{{n}}"] {
            assert!(is_exact_template_token(t), "{t:?}");
        }
        for t in [
            "",
            "02134",
            "id-{{ n }}",
            "{{ n }}-id",
            "{{ a }}{{ b }}",
            "{{ a }} == 'x'",
            "{% if a %}1{% endif %}",
            "n > 5",
        ] {
            assert!(!is_exact_template_token(t), "{t:?}");
        }
    }

    /// The CLI executor's `is_mixed_template_guard` cases, plus the issue's.
    #[test]
    fn mixed_guard_detector() {
        for g in [
            "{{ a }} == 'false'",
            "{{ a }} and x",
            "prefix {{ false }}",
            "{{ n }} > 5",
            "{{ a }}{{ b }}",
            "  {{ a }} == 'x'  ",
        ] {
            assert!(is_mixed_template_guard(g), "{g:?} is mixed");
        }
        for g in [
            "{{ x == 'y' }}",
            "  {{ x == 'y' }}  ",
            "n > 5",
            "",
            "{% if a %}true{% endif %}",
        ] {
            assert!(!is_mixed_template_guard(g), "{g:?} is not mixed");
        }
    }

    /// The delimiter-aware scanner (noetl/server#623 review): quoted
    /// delimiters, nested braces, multiline, whitespace, trailing delimiters.
    #[test]
    fn exact_token_detector_is_delimiter_aware() {
        for t in [
            "{{ x == '{{' }}",
            "{{ x == '}}' }}",
            "{{ x == \"}}\" }}",
            "{{ x == 'it\\'s }}' }}",
            "{{ x == \"a \\\" }}\" }}",
            "{{ {'a': 1} }}",
            "{{ {'a': {'b': 1}} }}",
            "{{ [1, [2]] | length }}",
            "{{ f({'k': 'v'}) }}",
            "{{\n  a ==\n  'x'\n}}",
            "\n\t {{ n }} \n",
            "{{- n -}}",
            // Comments and whitespace around the token render as nothing but
            // whitespace (noetl/server#623 review r2).
            "{# c #}{{ n }}",
            "{{ n }}{# note #}",
            " {# a #}\n{{ n }} {# b #} ",
        ] {
            assert!(is_exact_template_token(t), "{t:?} is one exact token");
        }
        for t in [
            "{{ a }} == 'x' }}",
            "{{ a }} }}",
            "{{ a }}}",
            "{{ a }}{{ b }}",
            "{{ a }} {{ b }}",
            "{{ a }}\n{{ b }}",
            "{{ a",
            "{{ 'unterminated }}",
            "x == '{{ n }}'",
            "{# c #}x{{ n }}",
            "{{ n }}{#",
            "{{ n }}{# a #}{{ m }}",
            "{# only a comment #}",
        ] {
            assert!(!is_exact_template_token(t), "{t:?} is not one exact token");
        }
    }

    /// Edge cases of the guard detector, pinned (noetl/server#623 review).
    #[test]
    fn mixed_guard_detector_edge_cases() {
        for g in [
            // Text after the first syntactic `}}`: always fires at runtime.
            "{{ a }} == 'x' }}",
            "{{ a }} }}",
            "{{ a }}{{ b }}",
            "{{ a }} {{ b }}",
            "{{ a }}\n== 'x'",
            // Quotes in literal TEXT are just characters: the engine renders
            // `x == '` + value + `'`, which is truthy text.
            "x == '{{ n }}'",
            "{{ x == '}}' }} and y",
            // Valid nested containers inside a tag, then text.
            "{{ {'a': [1, (2)]} }} == 'x'",
            "{{ f([a], {'k': (b)}) }} and y",
        ] {
            assert!(is_mixed_template_guard(g), "{g:?} is mixed");
        }
        for g in [
            // One whole expression, quoted delimiters inside it.
            "{{ x == '{{' }}",
            "{{ x == '}}' }}",
            "{{ {'a': {'b': 1}}['a'] }}",
            "{{\n  a == 'x'\n  and b\n}}",
            "  \n{{ a }}\n  ",
            // No syntactic tag: the runtime wraps it in `{{ }}` and evaluates.
            "x == '{{'",
            "{{ a",
            // A comment renders as nothing.
            "{# why #}{{ a == 1 }}",
            // A whole block computes the guard's text: legitimate.
            "{% if a %}true{% endif %}",
            "{%- if a -%} true {%- endif -%}",
            // Unterminated after a valid tag: the runtime refuses to render it.
            "{{ a }} == {{ b",
            "{{ a }} {# x",
            "{{ a }} == 'x' {% if b",
            "{{ a }} == '{{'",
            // Malformed: a closer with no (or the wrong) opener (Codex r3 P3).
            "{{ ) }} == 'x'",
            "{{ ] }} == 'x'",
            "{{ a } }} == 'x'",
            "{{ (a] }} == 'x'",
            "x {{ f(a)) }}",
        ] {
            assert!(!is_mixed_template_guard(g), "{g:?} is not mixed");
        }
    }

    /// Deliberate scope limit (noetl/server#623 review r3): a guard with any
    /// `{% %}` block or statement tag is not analyzed, so it is never warned,
    /// even when it renders truthy text. No false positives; a later phase can
    /// add block analysis.
    #[test]
    fn mixed_guard_detector_skips_guards_with_blocks() {
        for g in [
            // Out of scope: these DO render truthy text, but are not warned.
            "{{ a }}{% if b %}x{% endif %}",
            "{% if b %}{{ a }} == 'x'{% endif %}",
            "{% set v = a %}{{ v }} == 'false'",
            "{% if b %}{{ a }} == 'x'{% else %}false{% endif %}",
            "{{ a }} == 'x'{% if b %}{% endif %}",
            "{%- set v = a -%}{{ v }} and x",
            "{% if b %}y{% endif %}{{ a }} == 'x'",
            "{% if a %}x{% endif %} == 'y'",
            // Out of scope: malformed block structure (the runtime refuses).
            "{% if b %}{% endfor %}{{ a }} == 'x'",
            "{% else %}{{ a }} == 'x'",
            "{% raw %}{{ a }}{% endraw %} == 'x'",
            "{% unknown %}{{ a }} == 'x'",
            "{% %}{{ a }} == 'x'",
            "{% if b %}{{ a }} == 'x'",
            // Legitimate whole-block guards.
            "{% if a %}true{% endif %}",
            "{% if a %}true{% elif b %}{{ c }} x{% else %}false{% endif %}",
            "{% for i in xs %}{{ i }},{% endfor %}",
            "{% set v %}{{ a }} b{% endset %}{{ v }}",
            "{% set v = a %}{{ v }}",
        ] {
            assert!(!is_mixed_template_guard(g), "{g:?} is not warned (out of scope)");
        }
        // Comments are not blocks: a guard with one is still analyzed.
        assert!(is_mixed_template_guard("{# c #}{{ a }} == 'x'"));
    }

    /// The scanner reports an opener that never closes (r2), and only then.
    #[test]
    fn scanner_reports_unterminated_tags() {
        for s in [
            "{{ a }} == {{ b",
            "{{ a }} {# x",
            "{% if a",
            "{{ 'x }}",
            "{{",
        ] {
            assert!(scan_template(s).1, "{s:?} is unterminated");
        }
        for s in [
            "",
            "plain",
            "{{ a }}",
            "{{ a }} == 'x' }}",
            "a }} b",
            "%} #}",
        ] {
            assert!(!scan_template(s).1, "{s:?} is terminated");
        }
    }

    /// Codex r3 P3: bracket nesting inside a tag is strict, like the engine's
    /// lexer. A `)`, `]` or `}` that closes nothing, or the wrong opener,
    /// makes the tag malformed; valid nested containers still scan as one tag.
    #[test]
    fn scanner_rejects_unmatched_closers() {
        for s in [
            "{{ ) }}",
            "{{ ] }}",
            "{{ a } }}",
            "{{ ) }} == 'x'",
            "{{ ] }} == 'x'",
            "{{ } }} == 'x'",
            "{{ (a] }}",
            "{{ [a) }}",
            "{{ {'a': 1) }}",
            "{{ f(a)) }}",
            "{% if a) %}",
            "{% set v = } %}",
            "{{ a }} == {{ ) }}",
        ] {
            assert!(scan_template(s).1, "{s:?} is malformed");
            assert!(!is_exact_template_token(s), "{s:?} is not an exact token");
            assert!(!is_mixed_template_guard(s), "{s:?} is not warned");
        }
        for s in [
            "{{ (a) }}",
            "{{ [a, [b]] }}",
            "{{ {'a': {'b': (1)}} }}",
            "{{ f([a], {'k': (b)}) }}",
            "{{ ')' ~ ']' ~ '}' }}",
            "{% set v = {'a': [1]} %}",
        ] {
            let (segments, malformed) = scan_template(s);
            assert!(!malformed, "{s:?} is well formed");
            assert_eq!(segments.len(), 1, "{s:?} is one tag");
        }
        assert!(!scan_template("{% if (a) %}t{% endif %}").1);
        assert!(is_exact_template_token("{{ {'a': [1, (2)]} }}"));
    }

    /// Adversarial and non-ASCII scanner inputs (r2): no panic, the segments
    /// concatenate back to the input, and every split is on a char boundary.
    #[test]
    fn scanner_is_safe_on_adversarial_and_non_ascii_input() {
        let long = "{{".repeat(10_000);
        let inputs: Vec<&str> = vec![
            "é{{ 'ü}}' }}ö",
            "{{ 'ü\\",
            "{#",
            "{%",
            "{{",
            long.as_str(),
            "\u{1F600}{%",
            "\u{1F600}{{ '\u{1F600}' }}\u{1F600}{# \u{1F600} #}\u{1F600}",
            "{{ \"é\\\"}}\" }}ü }}",
            "ü{%- if é -%}ö{% endif %}",
            "}}{{}}{%%}{##}",
            "\\",
            "{",
            "é",
        ];
        for s in inputs {
            let (segments, _) = scan_template(s);
            let joined: String = segments.iter().map(|(_, t)| *t).collect();
            assert_eq!(joined, s, "segments rejoin to the input");
            let mut at = 0usize;
            for (_, t) in &segments {
                assert!(!t.is_empty(), "no empty segment for {s:?}");
                assert!(s.is_char_boundary(at), "split at {at} in {s:?}");
                at += t.len();
            }
            assert_eq!(at, s.len());
            // The detectors built on it do not panic either.
            let _ = is_exact_template_token(s);
            let _ = is_mixed_template_guard(s);
        }
        assert_eq!(
            scan_template_segments("é{{ 'ü}}' }}ö"),
            vec![
                (Segment::Text, "é"),
                (Segment::Expr, "{{ 'ü}}' }}"),
                (Segment::Text, "ö"),
            ]
        );
        let (segments, unterminated) = scan_template(&long);
        assert!(unterminated);
        assert_eq!(segments, vec![(Segment::Text, long.as_str())]);
    }

    #[test]
    fn expr_tag_inner_strips_delimiters_and_trim_markers() {
        for (tag, want) in [
            ("{{ a }}", "a"),
            ("{{- a -}}", "a"),
            ("{{+ a +}}", "a"),
            ("{{-a-}}", "a"),
            ("{{ -a }}", "-a"),
            ("{{ a - 1 }}", "a - 1"),
            ("{{}}", ""),
            ("{{ {'m': '{{'} }}", "{'m': '{{'}"),
        ] {
            assert_eq!(expr_tag_inner(tag), want, "{tag:?}");
        }
    }

    /// Codex r2 P2: a strict exact leaf whose expression holds a quoted `{{`,
    /// or uses trim markers, gets the structured/null `| tojson` retry too.
    #[test]
    fn strict_exact_leaf_retry_is_scanner_aware() {
        let r = strict();
        let c = ctx(&[
            ("n", json!(null)),
            ("obj", json!({"a": null, "b": [1, null]})),
        ]);
        assert_eq!(
            r.render_value(&json!("{{ {'marker': '{{', 'value': n} }}"), &c)
                .unwrap(),
            json!({"marker": "{{", "value": null})
        );
        for t in [
            "{{- obj -}}",
            "{{-obj-}}",
            " {{- obj }}\n",
            "{{ obj }}{# c #}",
        ] {
            assert_eq!(
                r.render_value(&json!(t), &c).unwrap(),
                json!({"a": null, "b": [1, null]}),
                "{t:?}"
            );
        }
        // The plain exact token still round-trips as before.
        assert_eq!(
            r.render_value(&json!("{{ obj }}"), &c).unwrap(),
            json!({"a": null, "b": [1, null]})
        );
    }

    /// Codex r3 P2 / Claude r3 P3-2: the strict exact-leaf retry has no
    /// `tojson` substring test, and wraps the expression in parentheses so
    /// `| tojson` applies to all of it.
    #[test]
    fn strict_exact_leaf_retry_has_no_substring_test_and_parenthesises() {
        let r = strict();
        let c = ctx(&[
            ("n", json!(null)),
            ("c", json!(true)),
            ("tojson_obj", json!({"a": null})),
            ("obj", json!({"a": null, "b": [1, null]})),
        ]);
        assert_eq!(
            r.render_value(&json!("{{ tojson_obj }}"), &c).unwrap(),
            json!({"a": null})
        );
        assert_eq!(
            r.render_value(&json!("{{ {'marker': 'tojson', 'value': n} }}"), &c)
                .unwrap(),
            json!({"marker": "tojson", "value": null})
        );
        for t in ["{{ obj if c else 1 }}", "{{ obj or {} }}"] {
            assert_eq!(
                r.render_value(&json!(t), &c).unwrap(),
                json!({"a": null, "b": [1, null]}),
                "{t:?}"
            );
        }
        // An explicit `| tojson` renders valid JSON: no retry, typed as before.
        assert_eq!(
            r.render_value(&json!("{{ obj | tojson }}"), &c).unwrap(),
            json!({"a": null, "b": [1, null]})
        );
        // A string that only looks like a container stays that string.
        let s = ctx(&[("s", json!("[not json"))]);
        assert_eq!(
            r.render_value(&json!("{{ s ~ ']' }}"), &s).unwrap(),
            json!("[not json]")
        );
    }

    /// Codex r2 P3 / Claude P3-3: comments next to a strict exact token do
    /// not make it a string.
    #[test]
    fn strict_exact_token_with_comments_is_typed() {
        let r = strict();
        let c = ctx(&[("n", json!(7))]);
        assert_eq!(
            r.render_value(&json!("{{ n }}{# note #}"), &c).unwrap(),
            json!(7)
        );
        assert_eq!(
            r.render_value(&json!("{# note #} {{ n }}"), &c).unwrap(),
            json!(7)
        );
        assert_eq!(
            r.render_value(&json!("{# note #}x{{ n }}"), &c).unwrap(),
            json!("x7"),
            "text next to the token keeps the leaf a string"
        );
    }

    /// The default renderer and `render_to_value` (loops) keep the legacy
    /// retry: a quoted `{{` inside a whole-object expression is not retried
    /// there (unchanged behaviour).
    #[test]
    fn default_mode_retry_is_unchanged() {
        let r = TemplateRenderer::new();
        let c = ctx(&[("obj", json!({"a": null}))]);
        assert_eq!(
            r.render_value(&json!("{{ obj }}"), &c).unwrap(),
            json!({"a": null})
        );
        let quoted = r
            .render_value(&json!("{{ {'marker': '{{', 'value': obj.a} }}"), &c)
            .unwrap();
        assert!(quoted.is_string(), "legacy retry skipped: {quoted:?}");
        assert_eq!(
            r.render_to_value("{{ {'marker': '{{', 'value': obj.a} }}", &c)
                .unwrap(),
            quoted
        );
        // Legacy `tojson` substring test and unparenthesised retry, kept
        // (review r3): these stay strings in the default mode.
        let c = ctx(&[
            ("c", json!(true)),
            ("tojson_obj", json!({"a": null})),
            ("obj", json!({"a": null})),
        ]);
        for t in [
            "{{ tojson_obj }}",
            "{{ obj if c else 1 }}",
            "{{ obj or {} }}",
        ] {
            let v = r.render_value(&json!(t), &c).unwrap();
            assert!(v.is_string(), "{t:?} legacy retry: {v:?}");
            assert_eq!(r.render_to_value(t, &c).unwrap(), v, "{t:?}");
        }
    }

    /// The scanner's segments, for the trickiest inputs.
    #[test]
    fn scanner_segments() {
        use super::Segment::{Block, Comment, Expr, Text};
        assert_eq!(
            scan_template_segments("a {{ x == '}}' }} b"),
            vec![(Text, "a "), (Expr, "{{ x == '}}' }}"), (Text, " b")]
        );
        assert_eq!(
            scan_template_segments("{% if a %}t{% endif %}"),
            vec![(Block, "{% if a %}"), (Text, "t"), (Block, "{% endif %}")]
        );
        assert_eq!(
            scan_template_segments("{{ a }}{# c #}x == '{{"),
            vec![(Expr, "{{ a }}"), (Comment, "{# c #}"), (Text, "x == '{{")]
        );
        assert!(scan_template_segments("").is_empty());
    }

    /// Strict typing follows the scanner: an exact token with a quoted `{{`
    /// inside is typed (it used to be counted as two tokens and kept as the
    /// string "True"); text after the first `}}` keeps the leaf a string.
    #[test]
    fn strict_typing_uses_the_delimiter_aware_scanner() {
        let r = strict();
        let c = ctx(&[("x", json!("{{")), ("a", json!(1))]);
        assert_eq!(
            r.render_value(&json!("{{ x == '{{' }}"), &c).unwrap(),
            json!(true)
        );
        assert_eq!(
            r.render_value(&json!("{{ {'k': a} }}"), &c).unwrap(),
            json!({"k": 1})
        );
        assert_eq!(
            r.render_value(&json!("{{ a }} }}"), &c).unwrap(),
            json!("1 }}")
        );
    }
}

/// noetl/server#595: reference-backed template paths in single-tool configs.
#[cfg(test)]
mod reference_path_deferral {
    use super::*;
    use serde_json::json;

    /// `search` is the bounded reference summary of an externalised result.
    fn ctx() -> HashMap<String, serde_json::Value> {
        let mut c = HashMap::new();
        c.insert(
            "search".to_string(),
            json!({
                "status": "success",
                "data": {
                    "offers": {"content": {"_len": 300000}},
                    "rows": [{"id": 1}],
                    "n": 7
                },
                "_ref": "noetl://execution/1/result/search/9",
                "_store": "db",
                "_uri": "noetl://default/default/results/1/search/0/0/1"
            }),
        );
        c.insert("plain".to_string(), json!({"a": 1}));
        c.insert("steps".to_string(), steps_search_reference());
        c
    }

    /// The `steps` map with a hydratable `search` entry (Shape 1 `reference`
    /// block) whose `ref` matches the summary's `_ref`.
    fn steps_search_reference() -> serde_json::Value {
        json!({"search": {"context": {"result": {"reference": {
            "ref": "noetl://execution/1/result/search/9",
            "uri": "noetl://default/default/results/1/search/0/0/1"
        }}}}})
    }

    #[test]
    fn is_reference_container_needs_a_top_level_locator() {
        assert!(is_reference_container(
            &json!({"_ref": "noetl://execution/1/result/s/9"})
        ));
        assert!(is_reference_container(
            &json!({"_uri": "noetl://default/default/results/1/s/0/0/1"})
        ));
        assert!(is_reference_container(
            &json!({"_ref": "abc", "_uri": "noetl://d/d/results/1/s/0/0/1"})
        ));
        // Not a `noetl://` string: an ordinary object, not a container.
        assert!(!is_reference_container(&json!({"_ref": "r"})));
        assert!(!is_reference_container(&json!({"_uri": "u"})));
        assert!(!is_reference_container(&json!({"_ref": 7})));
        assert!(!is_reference_container(
            &json!({"_ref": {"a": "noetl://x"}})
        ));
        // `_store` alone carries no fetchable locator.
        assert!(!is_reference_container(&json!({"_store": "db"})));
        assert!(!is_reference_container(&json!({"_len": 3})));
        assert!(!is_reference_container(
            &json!({"data": {"_ref": "noetl://execution/1/result/s/9"}})
        ));
        assert!(!is_reference_container(&json!("_ref")));
        assert!(!is_reference_container(&json!(null)));
    }

    /// The leaf deferral predicate (keychain or unresolved reference path).
    fn defers(s: &str) -> bool {
        TemplateRenderer::new().template_defers_keychain_or_reference(s, &ctx())
    }

    #[test]
    fn unresolved_reference_path_true_cases() {
        // Missing under a reference root.
        assert!(defers("{{ search.offers | default({}) }}"));
        // Present, but lands on a summary stub (`{"_len": ...}`).
        assert!(defers("{{ search.data.offers.content }}"));
        // Present, but deep-contains a summary marker (`{content: {_len}}`).
        assert!(defers("{{ search.data.offers }}"));
        assert!(defers("{{ search.data }}"));
        // Lands on a (head-only) summary array.
        assert!(defers("{{ search.data.rows }}"));
        // Index access: `GetItem` breaks the chain, so these are reported as
        // `search.data.offers` / `search.data.rows`, both bulk.
        assert!(defers("{{ search.data.offers[0].content }}"));
        assert!(defers("{{ search.data.rows[10] }}"));
        // Bracket access on the root is reported as the bare root: deferred
        // (conservative, pinned).
        assert!(defers("{{ search['offers'] }}"));
        // Bare root: the reference container itself.
        assert!(defers("{{ search }}"));
        // One unresolved reference path is enough in a mixed string.
        assert!(defers("{{ search.status }}-{{ search.offers }}"));
        // Keychain is deferred by the same (single-parse) predicate.
        assert!(defers("{{ keychain.api.token }}"));
    }

    #[test]
    fn unresolved_reference_path_false_cases() {
        // Scalars present on the summary keep the eager fast path.
        assert!(!defers("{{ search._ref }}"));
        assert!(!defers("{{ search._uri }}"));
        assert!(!defers("{{ search._store }}"));
        assert!(!defers("{{ search.status }}"));
        assert!(!defers("{{ search.data.n }}"));
        // Walking past a scalar yields undefined on either side (same as
        // `path_resolves` and the worker's `path_satisfiable`): eager.
        assert!(!defers("{{ search.status.x | default('fallback') }}"));
        assert!(!defers("{{ search._ref.x }}"));
        // Non-reference roots, present or absent.
        assert!(!defers("{{ plain.missing | default({}) }}"));
        assert!(!defers("{{ nothere.x }}"));
        // Aliases are not recognised (worker `accessor_paths` follow-up).
        assert!(!defers("{{ ctx.search.offers | default({}) }}"));
        // Not a template.
        assert!(!defers("search.offers"));
        // Unparseable: rendered as today, not deferred.
        assert!(!defers("{{ search.offers "));
    }

    #[test]
    fn reference_path_unresolved_ignores_non_reference_roots() {
        let c = ctx();
        assert!(!reference_path_unresolved(&c, "plain.missing"));
        assert!(!reference_path_unresolved(&c, "nothere"));
        assert!(!reference_path_unresolved(&c, ""));
        // `path_resolves` (pipeline renderer) is unchanged: it still accepts a
        // parent that only deep-contains a marker.
        assert!(path_resolves(&c, "search.data.offers"));
        assert!(reference_path_unresolved(&c, "search.data.offers"));
    }

    #[test]
    fn renderer_defers_reference_and_keychain_leaves() {
        let r = TemplateRenderer::new();
        let c = ctx();
        let v = json!({
            "deferred": "{{ search.offers | default({}) }}",
            "ref": "{{ search._ref }}",
            "plain": "{{ plain.missing | default({}) }}",
            "kc": "{{ keychain.a.b }}",
            "list": ["{{ search.offers }}", "{{ plain.a }}"]
        });
        let out = r
            .render_value_deferring_keychain_and_references(&v, &c)
            .unwrap();
        assert_eq!(out["deferred"], json!("{{ search.offers | default({}) }}"));
        assert_eq!(out["ref"], json!("noetl://execution/1/result/search/9"));
        assert_eq!(out["plain"], json!({}));
        assert_eq!(out["kc"], json!("{{ keychain.a.b }}"));
        assert_eq!(out["list"], json!(["{{ search.offers }}", 1]));
    }

    /// Keys keep the keychain-only renderer's behaviour: the noetl-tools engine
    /// never renders keys, so a reference-backed key renders eagerly here.
    #[test]
    fn object_keys_render_like_keychain_renderer() {
        let r = TemplateRenderer::new();
        let c = ctx();
        let v = json!({
            "k-{{ search.offers }}": 1,
            "{{ search.status }}": 2,
            "{{ keychain.a.b }}": 3
        });
        let out = r
            .render_value_deferring_keychain_and_references(&v, &c)
            .unwrap();
        assert_eq!(out, r.render_value_deferring_keychain(&v, &c).unwrap());
        assert!(out.get("k-{{ search.offers }}").is_none());
        assert_eq!(out["success"], json!(2));
        assert_eq!(out["{{ keychain.a.b }}"], json!(3));
    }

    /// A mixed string is deferred whole, never half-rendered, and an exact
    /// deferred leaf stays a string under strict typing.
    #[test]
    fn mixed_and_exact_deferred_leaves_come_back_verbatim() {
        let v = json!({
            "mixed": "prefix {{ search.offers }}",
            "exact": "{{ search.offers }}"
        });
        for r in [
            TemplateRenderer::new(),
            TemplateRenderer::with_strict_types(true),
        ] {
            let out = r
                .render_value_deferring_keychain_and_references(&v, &ctx())
                .unwrap();
            assert_eq!(out["mixed"], json!("prefix {{ search.offers }}"));
            assert_eq!(out["exact"], json!("{{ search.offers }}"));
        }
    }

    /// Templates using a filter the worker engine lacks (`keys`, `values`,
    /// `get`) are not reference-deferred: they render eagerly against the
    /// summary, exactly like `render_value_deferring_keychain`. Keychain
    /// deferral still applies to them.
    #[test]
    fn worker_unsupported_filters_render_eagerly() {
        let r = TemplateRenderer::new();
        let c = ctx();
        let v = json!({
            "keys": "{{ search.data | keys }}",
            "get": "{{ search.data.rows | get(0) }}",
            "values": "{{ search.data|values }}",
            "kc": "{{ keychain.a.b }}-{{ search.data | keys }}"
        });
        let out = r
            .render_value_deferring_keychain_and_references(&v, &c)
            .unwrap();
        let old = r.render_value_deferring_keychain(&v, &c).unwrap();
        // `keys` / `values` order follows the (HashMap-backed) context
        // conversion, so compare them as sets / lengths.
        let sorted = |x: &serde_json::Value| {
            let mut k: Vec<String> = x
                .as_array()
                .expect("eagerly rendered to an array")
                .iter()
                .map(|s| s.as_str().unwrap().to_string())
                .collect();
            k.sort();
            k
        };
        assert_eq!(sorted(&out["keys"]), vec!["n", "offers", "rows"]);
        assert_eq!(sorted(&out["keys"]), sorted(&old["keys"]));
        assert_eq!(out["values"].as_array().map(Vec::len), Some(3));
        assert_eq!(out["get"], json!({"id": 1}));
        assert_eq!(out["get"], old["get"]);
        assert_eq!(out["kc"], v["kc"]);
        assert_eq!(old["kc"], v["kc"]);
        // Without the filter the same paths are deferred.
        assert!(defers("{{ search.data }}"));
        assert!(defers("{{ search.data.rows | default([]) }}"));
    }

    /// Filter parity allowlist: a reference-backed template applying any
    /// filter outside `REFERENCE_PARITY_FILTERS` (here `split`, `int`, `get`,
    /// `keys`, `tojson`, `first`, `d`, and a `{% filter %}` block) renders
    /// exactly like `render_value_deferring_keychain`; allowlisted filters
    /// still defer.
    #[test]
    fn filters_without_worker_parity_render_like_keychain_renderer() {
        let c = ctx();
        let eager = [
            "{{ search.offers | default('a b') | split }}",
            "{{ search.offers | default('a,b') | split(',') }}",
            "{{ search.offers | default('7') | int }}",
            "{{ search.data.rows | get(0) }}",
            "{{ search.data | keys }}",
            "{{ search.offers | tojson }}",
            "{{ search.offers | default({}) | tojson }}",
            "{{ search.data.rows | first }}",
            "{{ search.offers | d('x') }}",
            "{% filter get(0) %}{{ search.offers | default('x') }}{% endfilter %}",
            "{%- filter upper -%}{{ search.offers | default('x') }}{%- endfilter -%}",
            "{% set o = search.offers | length %}{{ o }}",
        ];
        for r in [
            TemplateRenderer::new(),
            TemplateRenderer::with_strict_types(true),
        ] {
            for t in eager {
                assert!(
                    !r.template_defers_keychain_or_reference(t, &c),
                    "must not defer: {t}"
                );
                let v = json!({ "v": t });
                let new = r.render_value_deferring_keychain_and_references(&v, &c);
                let old = r.render_value_deferring_keychain(&v, &c);
                match (new, old) {
                    (Ok(new), Ok(old)) => {
                        // `keys` order follows the HashMap-backed context
                        // conversion; compare it as a set.
                        if t.contains("keys") {
                            let set = |x: &serde_json::Value| {
                                let mut a = x["v"].as_array().unwrap().clone();
                                a.sort_by_key(|e| e.to_string());
                                a
                            };
                            assert_eq!(set(&new), set(&old), "{t}");
                        } else {
                            assert_eq!(new, old, "{t}");
                        }
                        assert_ne!(new["v"], json!(t), "rendered eagerly: {t}");
                    }
                    (Err(_), Err(_)) => {}
                    (new, old) => panic!("{t}: new={new:?} old={old:?}"),
                }
            }
        }
        // Allowlisted filters still defer.
        assert!(defers("{{ search.offers | default({}) }}"));
        assert!(defers("{{ search.offers|default({}) }}"));
        assert!(defers("{{ search.data.n_missing | default(0) | abs }}"));
        assert!(defers("{{ search.offers | default(1.5) | round(1) }}"));
        assert!(defers("{{ search.offers | default('') | lines }}"));
    }

    #[test]
    fn filter_parity_scan() {
        let f = uses_filter_without_worker_parity;
        assert!(f("{{ a | keys }}"));
        assert!(f("{{ a|get(0) }}"));
        assert!(f("{{ a |\n values }}"));
        assert!(f("{{ a | keyset }}"));
        assert!(f("{{ a | items }}"));
        assert!(f("{{ a | split }}"));
        assert!(f("{{ a | int }}"));
        assert!(f("{{ a | tojson }}"));
        assert!(f("{{ a | d('x') }}"));
        assert!(f("{{ a | default('x') | length }}"));
        // Not followed by an identifier: unverified.
        assert!(f("{{ a | }}"));
        // A `|` inside a literal is a false positive: eager, as before.
        assert!(f("{{ a | default('x|y') }}"));
        // Filter blocks are always unverified, whatever their name.
        assert!(f("{% filter get(0) %}x{% endfilter %}"));
        assert!(f("{%- filter default %}x{% endfilter %}"));
        assert!(f("{%filter upper%}x{%endfilter%}"));
        assert!(f("{% set x = a | upper %}{{ x }}"));
        // Allowlisted only.
        assert!(!f("{{ a.keys }}"));
        assert!(!f("{{ a | default('x') }}"));
        assert!(!f("{{ a|default({}) | abs | round(2) }}"));
        assert!(!f("{{ a | lines }}"));
        assert!(!f("{% if a %}{{ a | default(1) }}{% endif %}"));
        assert!(!f("{% for x in a %}{{ x }}{% endfor %}"));
        assert!(!f("{% set filtered = a %}{{ filtered }}"));
    }

    /// The flat binding shape with the locator one level below the root
    /// (`{status, data: {_ref, _uri}}`, worker_command.rs "data._ref must be
    /// found").
    fn nested_ctx() -> HashMap<String, serde_json::Value> {
        let mut c = HashMap::new();
        c.insert(
            "search".to_string(),
            json!({
                "status": "success",
                "data": {
                    "_ref": "noetl://execution/1/result/search/9",
                    "_uri": "noetl://default/default/results/1/search/0/0/1"
                }
            }),
        );
        c.insert("steps".to_string(), steps_search_reference());
        c
    }

    #[test]
    fn locator_below_the_root_is_recognised() {
        let c = nested_ctx();
        let r = TemplateRenderer::new();
        let d = |s: &str| r.template_defers_keychain_or_reference(s, &c);
        assert!(d("{{ search.data.offers | default({}) }}"));
        assert!(d("{{ search.data }}"));
        // The landed value carries a shallow locator.
        assert!(d("{{ search }}"));
        assert!(!d("{{ search.status }}"));
        assert!(!d("{{ search.data._ref }}"));
        assert!(!d("{{ search.missing | default(1) }}"));
        // Aliases stay eager.
        let mut with_ctx = c.clone();
        with_ctx.insert("ctx".to_string(), json!({"search": c["search"].clone()}));
        assert!(!r.template_defers_keychain_or_reference(
            "{{ ctx.search.data.offers | default({}) }}",
            &with_ctx
        ));
        let out = r
            .render_value_deferring_keychain_and_references(
                &json!({"o": "{{ search.data.offers | default({}) }}", "s": "{{ search.status }}"}),
                &c,
            )
            .unwrap();
        assert_eq!(out["o"], json!("{{ search.data.offers | default({}) }}"));
        assert_eq!(out["s"], json!("success"));
    }

    #[test]
    fn has_within_is_bounded() {
        let r = "noetl://execution/1/result/s/9";
        let f = |v: serde_json::Value, d: usize| has_within(&v, d, &is_reference_container);
        assert!(f(json!({ "_ref": r }), 0));
        assert!(f(json!({"a": {"b": {"_ref": r}}}), 8));
        assert!(f(json!({"a": [{"b": {"_uri": r}}]}), 8));
        assert!(!f(json!({"a": {"b": {"_ref": r}}}), 1));
        assert!(f(json!({"a": {"b": {"_ref": r}}}), 2));
        assert!(!f(json!({"a": {"b": {"_ref": "abc"}}}), 8));
        // Deeper than 8 levels: not found.
        let mut deep = json!({ "_ref": r });
        for _ in 0..9 {
            deep = json!({ "x": deep });
        }
        assert!(!f(deep, LOCATOR_SEARCH_DEPTH));
    }

    /// `worker_reference_locators` follows the worker's `reference_locators`.
    #[test]
    fn worker_reference_locators_mirrors_the_worker() {
        let loc = |legacy: &str, canonical: Option<&str>, block: bool| WorkerLocator {
            legacy: legacy.to_string(),
            canonical: canonical.map(str::to_string),
            reference_block: block,
        };
        // Shape 1 with `uri`.
        assert_eq!(
            worker_reference_locators(
                &json!({"context": {"result": {"reference": {"ref": "L", "uri": "C"}}}})
            ),
            Some(loc("L", Some("C"), true))
        );
        // Shape 1 without `uri`: the accessor's `_uri` fills in.
        assert_eq!(
            worker_reference_locators(&json!({"reference": {"ref": "L"},
                "context": {"data": {"_ref": "L", "_uri": "C"}}})),
            Some(loc("L", Some("C"), true))
        );
        // Shape 2: the first `_ref` at any depth <= 8, with its `_uri`.
        assert_eq!(
            worker_reference_locators(
                &json!({"context": {"result": {"context": {"data": {"_ref": "L"}}}}})
            ),
            Some(loc("L", None, false))
        );
        // `/context/result/reference` without `ref` hides `/reference`, as on
        // the worker; with no `_ref` anywhere there is no candidate.
        assert_eq!(
            worker_reference_locators(&json!({"context": {"result": {"reference": {}}},
                "reference": {"ref": "L"}})),
            None
        );
        assert_eq!(worker_reference_locators(&json!({"status": "ok"})), None);
    }

    /// Context with `doc` holding a `noetl://` locator and `steps` built by
    /// `steps` (or no `steps` map at all).
    fn doc_ctx(steps: Option<serde_json::Value>) -> HashMap<String, serde_json::Value> {
        let mut c = HashMap::new();
        c.insert(
            "doc".to_string(),
            json!({
                "_ref": "noetl://execution/1/result/doc/3",
                "_uri": "noetl://default/default/results/1/doc/0/0/3",
                "data": {"rows": [{"id": 1}], "deep": {"x": {
                    "_ref": "noetl://execution/1/result/doc/3"
                }}}
            }),
        );
        if let Some(s) = steps {
            c.insert("steps".to_string(), s);
        }
        c
    }

    /// Templates read under `doc`; none may defer without a hydratable,
    /// matching `steps.doc`.
    const DOC_TEMPLATES: [&str; 6] = [
        "{{ doc.missing | default('123') }}",
        "x-{{ doc.missing | default('1') }}",
        "{{ doc }}",
        "{{ doc['data'] }}",
        "{{ doc.data.rows }}",
        "{{ doc.data.deep.x.y | default('[1]') }}",
    ];

    fn assert_doc_renders_like_keychain_renderer(c: &HashMap<String, serde_json::Value>) {
        let v = json!({
            "a": DOC_TEMPLATES[0], "b": DOC_TEMPLATES[1], "c": DOC_TEMPLATES[2],
            "d": DOC_TEMPLATES[3], "e": DOC_TEMPLATES[4], "f": DOC_TEMPLATES[5]
        });
        for r in [
            TemplateRenderer::new(),
            TemplateRenderer::with_strict_types(true),
        ] {
            for t in DOC_TEMPLATES {
                assert!(!r.template_defers_keychain_or_reference(t, c), "{t}");
            }
            let out = r
                .render_value_deferring_keychain_and_references(&v, c)
                .unwrap();
            assert_eq!(out, r.render_value_deferring_keychain(&v, c).unwrap());
            // Typed by the server renderer, as on main: a number, not "123".
            assert_eq!(out["a"], json!(123));
        }
    }

    /// A root holding a `noetl://` locator but with no `steps.<root>` the
    /// worker could hydrate (no `steps` map, no entry, an entry without a
    /// reference) renders exactly like the keychain-only renderer.
    #[test]
    fn root_without_hydratable_step_renders_like_keychain_renderer() {
        assert_doc_renders_like_keychain_renderer(&doc_ctx(None));
        assert_doc_renders_like_keychain_renderer(&doc_ctx(Some(json!({}))));
        assert_doc_renders_like_keychain_renderer(&doc_ctx(Some(json!({
            "doc": {"context": {"result": {"status": "ok"}}}
        }))));
        // `steps` that is not a map.
        assert_doc_renders_like_keychain_renderer(&doc_ctx(Some(json!([1]))));
    }

    /// A `steps.<root>` whose candidate does not match the root's locator
    /// would hydrate a different payload: eager, like the keychain renderer.
    #[test]
    fn mismatched_steps_candidate_renders_like_keychain_renderer() {
        // Different legacy ref (Shape 1).
        assert_doc_renders_like_keychain_renderer(&doc_ctx(Some(json!({
            "doc": {"context": {"result": {"reference": {
                "ref": "noetl://execution/1/result/other/8"
            }}}}
        }))));
        // Same legacy ref, contradicting canonical URI.
        assert_doc_renders_like_keychain_renderer(&doc_ctx(Some(json!({
            "doc": {"context": {"result": {"reference": {
                "ref": "noetl://execution/1/result/doc/3",
                "uri": "noetl://default/default/results/1/other/0/0/8"
            }}}}
        }))));
        // Only the canonical URI matches: the legacy fetch key differs.
        assert_doc_renders_like_keychain_renderer(&doc_ctx(Some(json!({
            "doc": {"context": {"result": {"reference": {
                "ref": "noetl://execution/1/result/other/8",
                "uri": "noetl://default/default/results/1/doc/0/0/3"
            }}}}
        }))));
        // Shape 2 candidate pointing at another result.
        assert_doc_renders_like_keychain_renderer(&doc_ctx(Some(json!({
            "doc": {"context": {"result": {"context": {"data": {
                "_ref": "noetl://execution/1/result/other/8"
            }}}}}
        }))));
        // Matching candidate: the same templates now defer (control).
        let c = doc_ctx(Some(json!({
            "doc": {"context": {"result": {"reference": {
                "ref": "noetl://execution/1/result/doc/3",
                "uri": "noetl://default/default/results/1/doc/0/0/3"
            }}}}
        })));
        let r = TemplateRenderer::new();
        for t in DOC_TEMPLATES {
            assert!(r.template_defers_keychain_or_reference(t, &c), "{t}");
        }
    }

    /// Canonical-only accessors (the raw `NOETL_RESULT_MINT_AUTHORITATIVE`
    /// worker shape: flat `_ref` and `_uri` are both the canonical URI while
    /// `reference.ref` stays legacy) match a candidate that knows that
    /// canonical URI, from `reference.uri` or, without it, from the entry's
    /// `_uri`. Without any canonical URI on the candidate, or with a locator
    /// equal to neither the legacy ref nor the canonical URI, they stay eager.
    #[test]
    fn canonical_only_accessors_match_the_candidate_canonical_uri() {
        const L: &str = "noetl://execution/1/result/search/9";
        const C: &str = "noetl://default/default/results/1/search/0/0/1";
        const T: &str = "{{ search.offers | default({}) }}";
        let ctx = |flat: serde_json::Value, steps_search: serde_json::Value| {
            let mut c = HashMap::new();
            c.insert("search".to_string(), flat);
            c.insert("steps".to_string(), json!({ "search": steps_search }));
            c
        };
        let canonical_flat = json!({"status": "success", "_ref": C, "_uri": C,
            "data": {"_ref": C, "_uri": C}});
        let r = TemplateRenderer::new();
        // `reference.uri` = C.
        let c = ctx(
            canonical_flat.clone(),
            json!({"context": {"result": {"reference": {"ref": L, "uri": C}}}}),
        );
        assert!(!own_reference_containers(&c, "search").is_empty());
        assert!(r.template_defers_keychain_or_reference(T, &c));
        // `reference` without `uri`: the worker's #343 fallthrough takes C
        // from the entry's `_uri`.
        let c = ctx(
            canonical_flat.clone(),
            json!({"context": {"result": {
                "reference": {"ref": L},
                "context": {"data": {"_ref": C, "_uri": C}}
            }}}),
        );
        assert_eq!(
            worker_reference_locators(&c["steps"]["search"]).and_then(|l| l.canonical),
            Some(C.to_string())
        );
        assert!(r.template_defers_keychain_or_reference(T, &c));
        // No canonical URI known to the candidate: C cannot be tied to L.
        let c = ctx(
            canonical_flat.clone(),
            json!({"context": {"result": {"reference": {"ref": L}}}}),
        );
        assert!(own_reference_containers(&c, "search").is_empty());
        assert!(!r.template_defers_keychain_or_reference(T, &c));
        // A locator equal to neither L nor C contradicts the candidate.
        for flat in [
            json!({"_ref": C, "_uri": "noetl://default/default/results/1/other/0/0/8"}),
            json!({"_ref": "noetl://execution/1/result/other/8", "_uri": C}),
            json!({"_ref": "noetl://execution/1/result/other/8"}),
        ] {
            let c = ctx(
                flat.clone(),
                json!({"context": {"result": {"reference": {"ref": L, "uri": C}}}}),
            );
            assert!(own_reference_containers(&c, "search").is_empty(), "{flat}");
            assert!(!r.template_defers_keychain_or_reference(T, &c), "{flat}");
        }
    }

    /// Fast path: a root with no top-level container (root / `root.data`) and
    /// a `steps` entry without a `reference` block returns empty, also when
    /// the entry deep-holds a Shape 2 `_ref` (it could only qualify through
    /// the top level).
    #[test]
    fn inline_root_without_top_container_or_reference_block_is_empty() {
        let mut c = HashMap::new();
        c.insert(
            "prev".to_string(),
            json!({"status": "ok", "data": {"rows": [{"id": 1}], "x": {"y": 2}}}),
        );
        c.insert(
            "steps".to_string(),
            json!({"prev": {"context": {"result": {"context": {"data": {
                "rows": [{"id": 1}], "x": {"y": 2}
            }}}}}}),
        );
        assert!(own_reference_containers(&c, "prev").is_empty());
        let mut deep = c.clone();
        deep.insert(
            "steps".to_string(),
            json!({"prev": {"context": {"result": {"context": {"data": {"x": {
                "_ref": "noetl://execution/1/result/prev/2"
            }}}}}}}),
        );
        assert!(worker_reference_locators(&deep["steps"]["prev"]).is_some());
        assert!(own_reference_containers(&deep, "prev").is_empty());
        assert!(!TemplateRenderer::new()
            .template_defers_keychain_or_reference("{{ prev.missing | default(1) }}", &deep));
    }

    /// A child locator EMBEDDED in an inline (complete) step result is not the
    /// step's own result: with no `reference` block on `steps.fan` (its Shape 2
    /// candidate IS that child ref), everything renders eagerly, exactly like
    /// the keychain-only renderer, in default and strict mode.
    #[test]
    fn embedded_child_locator_renders_like_keychain_renderer() {
        let child = json!({
            "_ref": "noetl://execution/7/result/child/1",
            "_uri": "noetl://default/default/results/7/child/0/0/1"
        });
        let mut c = HashMap::new();
        c.insert(
            "fan".to_string(),
            json!({"data": {"count": 3, "report": child.clone()}}),
        );
        c.insert(
            "steps".to_string(),
            json!({"fan": {"context": {"result": {"context": {"data": {
                "count": 3, "report": child
            }}}}}}),
        );
        assert!(worker_reference_locators(&c["steps"]["fan"]).is_some());
        assert!(own_reference_containers(&c, "fan").is_empty());
        let v = json!({
            "b": "{{ fan.data }}",
            "m": "{{ fan.data.count }}/{{ fan.data.report.title | default('') }}",
            "f": "{{ fan }}",
            "r": "{{ fan.data.report }}"
        });
        for r in [
            TemplateRenderer::new(),
            TemplateRenderer::with_strict_types(true),
        ] {
            for t in v.as_object().unwrap().values() {
                assert!(
                    !r.template_defers_keychain_or_reference(t.as_str().unwrap(), &c),
                    "{t}"
                );
            }
            let out = r
                .render_value_deferring_keychain_and_references(&v, &c)
                .unwrap();
            assert_eq!(out, r.render_value_deferring_keychain(&v, &c).unwrap());
            assert_eq!(out["m"], json!("3/"));
            assert_eq!(out["b"]["count"], json!(3));
        }
    }

    /// The bare root and bracket chains (reported as the bare root) defer for
    /// an own locator two levels down; without a hydratable `steps.search`
    /// they stay eager.
    #[test]
    fn bare_root_and_brackets_find_deep_own_locator() {
        let mut c = HashMap::new();
        c.insert(
            "search".to_string(),
            json!({
                "status": "success",
                "data": {"offers": {
                    "_ref": "noetl://execution/1/result/search/9",
                    "_uri": "noetl://default/default/results/1/search/0/0/1"
                }}
            }),
        );
        let templates = [
            "{{ search }}",
            "{{ search['data'] }}",
            "{{ search['data']['offers'] }}",
            "{{ search['data']['offers']['x'] | default({}) }}",
        ];
        for r in [
            TemplateRenderer::new(),
            TemplateRenderer::with_strict_types(true),
        ] {
            // No `steps`: eager, like the keychain renderer.
            for t in templates {
                assert!(!r.template_defers_keychain_or_reference(t, &c), "{t}");
                let v = json!({ "v": t });
                assert_eq!(
                    r.render_value_deferring_keychain_and_references(&v, &c)
                        .unwrap(),
                    r.render_value_deferring_keychain(&v, &c).unwrap()
                );
            }
            let mut with_steps = c.clone();
            with_steps.insert("steps".to_string(), steps_search_reference());
            for t in templates {
                assert!(
                    r.template_defers_keychain_or_reference(t, &with_steps),
                    "{t}"
                );
                let v = json!({ "v": t });
                assert_eq!(
                    r.render_value_deferring_keychain_and_references(&v, &with_steps)
                        .unwrap(),
                    v
                );
            }
            // `status` still renders eagerly.
            assert!(!r.template_defers_keychain_or_reference("{{ search.status }}", &with_steps));
        }
    }

    /// A CMS-style object with a non-`noetl://` `_ref` is not a reference
    /// container: its paths render eagerly, exactly as before #595.
    #[test]
    fn cms_reference_object_renders_eagerly() {
        let mut c = HashMap::new();
        c.insert(
            "doc".to_string(),
            json!({"_type": "reference", "_ref": "abc", "items": [1, 2]}),
        );
        let v = json!({
            "m": "{{ doc.missing | default({}) }}",
            "i": "{{ doc.items }}",
            "d": "{{ doc }}"
        });
        for r in [
            TemplateRenderer::new(),
            TemplateRenderer::with_strict_types(true),
        ] {
            assert!(!r.template_defers_keychain_or_reference("{{ doc.missing }}", &c));
            let out = r
                .render_value_deferring_keychain_and_references(&v, &c)
                .unwrap();
            assert_eq!(out, r.render_value_deferring_keychain(&v, &c).unwrap());
            assert_eq!(out["m"], json!({}));
        }
    }

    /// Non-deferred leaves render exactly like `render_value_deferring_keychain`,
    /// in default and strict mode.
    #[test]
    fn non_deferred_leaves_match_keychain_renderer() {
        let v = json!({"n": "{{ plain.a }}", "z": "02134", "m": "id-{{ plain.a }}", "s": "{{ search.status }}"});
        for r in [
            TemplateRenderer::new(),
            TemplateRenderer::with_strict_types(true),
        ] {
            let c = ctx();
            assert_eq!(
                r.render_value_deferring_keychain_and_references(&v, &c)
                    .unwrap(),
                r.render_value_deferring_keychain(&v, &c).unwrap()
            );
        }
    }
}
