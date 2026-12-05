# Template / guard parity table

`template_parity.json` is a shared table of template renders and `when:` guards
with the result each one produces. It is Phase 0 of the plan for
noetl/server#623 (mixed-template guards are always truthy; plain strings are
coerced, e.g. `"02134"` becomes `2134`).

Phase 0 changes no behaviour. The `today` rows pin what the server renderer
(`noetl-orchestrate-core`, `template::TemplateRenderer`) does now, including the
surprising cases, so a later strict mode and the CLI executor can be checked
against the same table.

Consumers:

- **Server**: `tests/template_parity.rs` checks the table shape and asserts
  every `today` row against the core renderer.
- **CLI** (`noetl/cli` executor, follow-up PR): should load the same table and
  assert the same `today` rows against its own renderer and guard evaluator.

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
  `TemplateRenderer::render_value` (a string goes through `render_to_value`).
- `guard`: evaluate `template` as a `when:` condition and compare the boolean
  with `expected`. On the server this is `TemplateRenderer::evaluate_condition`:
  text without `{{ }}` / `{% %}` is wrapped in `{{ }}`, then the rendered text is
  judged truthy unless it is one of `""`, `false`, `0`, `no`, `none`, `null`,
  `off`, `{}`, `[]` (case-insensitive).

## Modes

- `today`: the current behaviour. Asserted by the server test now, and by the
  CLI once it consumes the table. A change that breaks a `today` row is a
  behaviour change and needs to be deliberate.
- `strict`: the proposed behaviour from the noetl/server#623 plan (Phase 1: only
  exact-token leaves such as `"{{ n }}"` are typed; plain and mixed strings stay
  strings; mixed guards are warned about or refused). These rows depend on
  owner decisions that are not made yet. They are checked for shape only and
  are **skipped** by the server test, which prints the skipped ids. They will be
  asserted once a strict mode exists. When the defaults flip (Phase 3), the
  affected `today` rows are updated to the strict results.

Any other mode value fails the shape check. A `strict` row may describe the same
input as a `today` row with a different `expected`; ids stay unique (the
convention is a `strict-` prefix).

## Adding a row

1. Pick a new unique `id`.
2. For a `today` row, write down what the server does now, not what it should do.
   Run `cargo test --test template_parity` to confirm.
3. Put the reason in `note`, with the issue reference if there is one.
