# Template / guard parity table

`template_parity.json` is a shared table of template renders and `when:` guards
with the result each one produces. It is Phase 0 of the plan for
noetl/server#623 (mixed-template guards are always truthy; plain strings are
coerced, e.g. `"02134"` becomes `2134`).

The `today` rows pin what the server renderer (`noetl-orchestrate-core`,
`template::TemplateRenderer`) does by default, including the surprising cases.
The `strict` rows pin the opt-in strict typing added in Phase 1 (core 0.3.7).

Consumers:

- **Server**: `tests/template_parity.rs` checks the table shape, asserts every
  `today` row against the default renderer (`TemplateRenderer::new()`) and every
  `strict` row against the strict renderer
  (`TemplateRenderer::with_strict_types(true)`).
- **CLI** (`noetl/cli` executor, follow-up PR): should load the same table and
  assert the same rows against its own renderer and guard evaluator.

## Phase 1 (core 0.3.7): what changed and what did not

Default behaviour is unchanged: every `today` row still holds.

- **Strict typing, opt-in.** The server reads `NOETL_TEMPLATE_STRICT_TYPES`
  once at startup (house vocabulary `1|true|yes|on`, default off) and passes it
  to the drive (in-process orchestrator, start-step dispatch, and the
  `system/orchestrate` plug-in input as `template_strict_types`). With it on,
  the leaves of tool configs, HTTP headers / params / body and `set:` are typed
  only when the whole leaf is one `{{ ... }}` expression (`"{{ n }}"` with
  `n: 3` is the number 3). Plain and mixed leaves stay strings: `"02134"`,
  `"True"`, `""` and `"id-{{ n }}"` are sent as written.
- **Not affected by the flag:** loop `in:` (rendered with `render_to_value`,
  always typed, so `in: "[1,2,3]"` stays a list) and `when:` guard evaluation.
- **Known residual:** typing reads the rendered text, so `"{{ zip }}"` where
  `zip` is the string `"02134"` still becomes 2134 in strict mode (row
  `strict-render-exact-token-numeric-string`).
- **Mixed guards** (`"{{ a }} == 'false'"`, `"{{ a }} and x"`,
  `"prefix {{ false }}"`): the parser reports a `mixed_template_guard` warning
  (step `when`, router-arc `when`, list `next[].when`; `/api/dsl/validate` and
  other warning consumers show it). The runtime still evaluates them as before
  (truthy text) in both modes; strict consumers such as the CLI's `--strict`
  refuse them at admission. Write `"{{ a == 'false' }}"` or `"a == 'false'"`.
  The detector is `template::is_mixed_template_guard`, a delimiter-aware scan
  (quoted strings and nested brackets inside a tag are skipped; the tag ends at
  the first syntactic `}}`): `"{{ x == '{{' }}"` is one expression and does not
  warn, `"{{ a }} == 'x' }}"` and `"{{ a }}{{ b }}"` warn, and `"x == '{{'"`
  (no syntactic tag) does not. Bracket nesting inside a tag is strict: a
  `)`/`]`/`}` that closes nothing or the wrong opener makes the tag malformed
  (`"{{ ) }} == 'x'"`), and a malformed or unterminated tag
  (`"{{ a }} == {{ b"`) is not warned: the runtime refuses to render it, which
  is the finding. `{# #}` comments render as nothing and do not stop the check.
  **Deliberate scope limit:** guards containing `{% %}` blocks are not
  analyzed; no false positives; a later phase can add block analysis. Any guard
  with a `{% %}` block or statement tag gets no warning, including these, which
  do render truthy text and are intentionally NOT warned:
  `"{{ a }}{% if b %}x{% endif %}"`, `"{% if b %}{{ a }} == 'x'{% endif %}"`,
  `"{% set v = a %}{{ v }} == 'false'"`. The whole-block guard
  `"{% if a %}true{% endif %}"` is not warned either. The CLI's copy still
  counts raw `{{` substrings; it must adopt this core function in Phase 2.
- **Strict exact tokens:** a leaf is exact when it is one `{{ ... }}` tag with
  only whitespace and `{# #}` comments around it (`"{{ n }}{# note #}"` is
  typed like `"{{ n }}"`). When its first render looks like a JSON container
  but does not parse, it is retried as `{{ (<expr>) | tojson }}`, with the
  expression taken from the scanner's tag (`-`/`+` trim markers stripped),
  parenthesised so `tojson` covers the whole expression, and without the
  default mode's `tojson` substring test. So `"{{ {'marker': '{{', 'value': n} }}"`,
  `"{{- obj -}}"`, `"{{ tojson_obj }}"`, `"{{ obj if c else 1 }}"` and
  `"{{ obj or {} }}"` keep a `null` field as `null`. The default-mode and loop
  retry is unchanged.
- **Not reached by the flag yet:**
  - templates the worker re-renders itself (deferred `keychain.*` leaves,
    unresolved pipeline sub-task fields);
  - the worker-built `OrchestrateInput` of the stateless off-server drive and
    the local drive (`NOETL_STATE_BUILDER=offserver` with the plug-in drive)
    until the worker forwards `template_strict_types`; the server logs one
    WARN at startup when the flag is on with that topology;
  - compiled playbooks (`plugins/playbook-wasm`, `src/lib.rs`): they always
    build a default renderer, so their configs keep today's typing.

## Schema (version 1)

The top level is an object:

| field     | type    | meaning |
|-----------|---------|---------|
| `version` | integer | Schema version, currently `1`. Bump it on any incompatible change to the row format, and update every consumer at the same time. |
| `rows`    | array   | The rows, described below. |

Each row is an object. Unknown fields are rejected.

| field      | type   | required | meaning |
|------------|--------|----------|---------|
| `id`       | string | yes | Unique, non-empty, stable identifier. Consumers report failures by id. |
| `kind`     | string | yes | `render` or `guard`. |
| `template` | any JSON | yes | For `render`: a string, or an object/array whose string leaves are rendered one by one (as tool configs, headers and params are). For `guard`: a string, the `when:` text. |
| `vars`     | object | no | Workload variables, placed at the top level of the context (`{{ n }}`). Defaults to `{}`. |
| `steps`    | object | no | Step results: step name to that step's user data, placed at the top level of the context under the step name (`{{ check.status }}`), the shape guards read. A step name must not also be a key in `vars`. Defaults to `{}`. |
| `expected` | any JSON | yes | For `render`: the rendered JSON value. For `guard`: a boolean, whether the guard fires. |
| `mode`     | string | yes | `today` or `strict` (below). |
| `note`     | string | yes | One line on what the row shows and why it matters. |

How a consumer evaluates a row:

- `render`: render `template` against the context and compare the resulting
  JSON value with `expected` exactly. On the server this is
  `TemplateRenderer::render_value`. In default mode a string leaf goes through
  `render_to_value` (every leaf is typed); in strict mode a leaf is typed only
  when `is_exact_template_token` accepts it, and every other leaf stays the
  rendered string.
- `guard`: evaluate `template` as a `when:` condition and compare the boolean
  with `expected`. On the server this is `TemplateRenderer::evaluate_condition`:
  text without `{{ }}` / `{% %}` is wrapped in `{{ }}`, then the rendered text is
  judged truthy unless it is one of `""`, `false`, `0`, `no`, `none`, `null`,
  `off`, `{}`, `[]` (case-insensitive).

## Modes

- `today`: the current behaviour. Asserted by the server test now, and by the
  CLI once it consumes the table. A change that breaks a `today` row is a
  behaviour change and needs to be deliberate.
- `strict`: the behaviour with `NOETL_TEMPLATE_STRICT_TYPES` on
  (noetl/server#623 Phase 1: only exact-token leaves such as `"{{ n }}"` are
  typed; plain and mixed strings stay strings; guard evaluation is unchanged,
  mixed guards are a parse-time warning). Asserted by the server test against
  `TemplateRenderer::with_strict_types(true)`. When the defaults flip (Phase 3),
  the affected `today` rows are updated to the strict results.

Any other mode value fails the shape check. A `strict` row may describe the same
input as a `today` row with a different `expected`; ids stay unique (the
convention is a `strict-` prefix).

## Adding a row

1. Pick a new unique `id`.
2. For a `today` row, write down what the server does now, not what it should do;
   for a `strict` row, what it does with `NOETL_TEMPLATE_STRICT_TYPES` on.
   Run `cargo test --test template_parity` to confirm.
3. Put the reason in `note`, with the issue reference if there is one.
