//! F6 guard: no new hand-rolled boolean parsing of environment variables.
//!
//! The house vocabulary for `NOETL_*` booleans has one implementation,
//! `noetl_orchestrate_core::env_flag` (re-exported as `noetl_server::env_flag`):
//! TRUTHY `1|true|yes|on`, FALSY `0|false|no|off`, after `trim` and an ASCII case
//! fold. New code reads a boolean with `env_flag::parse(raw)`,
//! `env_flag::enabled(raw)` or an `OffFlag` from `src/env_flag.rs`. This test fails
//! `cargo test` when a raw parse appears instead. It changes no runtime behaviour.
//!
//! # What is scanned
//!
//! Every `.rs` file under `src`, `orchestrate-core/src` and `plugins/*/src`, except
//! the two helper files (`src/env_flag.rs`, `orchestrate-core/src/env_flag.rs`).
//! Comments (`//`, `///`, `//!`, `/* */`), blank lines and the bodies of inline
//! `#[cfg(test)] mod … { }` modules are ignored; code after a test module is
//! scanned again.
//!
//! # What counts as a raw boolean parse (per code line)
//!
//! A normal string literal whose content is a boolean word, `true false 1 0 yes
//! no on off` compared ASCII-case-insensitively (so `"TRUE"` counts), that is
//!
//! * compared: `== "true"`, `!= "1"`, `"true" == v`, also through `Some(..)` or
//!   `Ok(..)` (`.as_deref() == Some("true")`, `env::var(k).as_deref() == Ok("1")`);
//! * the argument of `.eq_ignore_ascii_case("<word>")`, or its receiver
//!   (`"true".eq_ignore_ascii_case(&v)`, `"1".eq(&v)`);
//! * in a pattern list or a match arm: `"1" | "true"`, `Some("1") | Some("on")`,
//!   `if let Ok("1") | Ok("on") = raw`, `"on" => …`;
//! * a single refutable `let` pattern: `let` right before the (unwrapped) literal
//!   and a single `=` after it (`if let Ok("true") = raw`, `if let Some("1") = raw`,
//!   `let Some("on") = raw else { … }`, `while let …`); a plain assignment
//!   `let on = "true";` is not one;
//! * anywhere after `matches!(` on the same line;
//!
//! or a line containing `parse::<bool>`. Lowercasing first (`to_ascii_lowercase()`,
//! `to_lowercase()`) is caught through the comparison after it. The rules work per
//! line, so a rustfmt-split chain (`.map(|v| v == "true")` on its own line) or a
//! split `matches!(` whose pattern list has its own line is still caught.
//! `enabled`/`disabled` are deliberately not words here: on this tree they only
//! added false positives (status and outcome strings).
//!
//! # Env context (per file)
//!
//! A line only counts if its file reads the environment: the file's comment-free,
//! non-test code contains `env::var` (which covers `env::var_os`), a `"NOETL_`
//! string literal, `from_lookup` or `lookup(` (the injected getter,
//! `from_lookup(|k| std::env::var(k).ok())`). It is per file, not per line,
//! because the read and the parse usually sit on different lines. A file with none
//! of these is never flagged, which keeps HTTP query parameters, headers and
//! request fields in files that never touch the environment out of the report
//! (`src/handlers/events.rs` compares a header to `"1"`/`"true"` and is silent).
//!
//! # Allowlist and ratchet
//!
//! Existing legacy parses (route, trust and credential gates whose conversion needs
//! the owner's explicit OK; flags deferred to F1; multi-valued modes; a few hits
//! that are not environment reads at all) are listed in [`ALLOWLIST`], keyed by
//! file and exact trimmed line text (not line number, so unrelated edits do not
//! churn it) with the number of such lines. The real-tree test fails when
//!
//! * a finding is not covered by an entry;
//! * an entry matches no line (stale: the legacy parse is gone, remove it);
//! * an entry's `count` differs from the number of matching lines, either way (a
//!   second copy cannot hide behind an entry; a removed copy must tighten it);
//! * an entry is duplicated or has an empty reason.
//!
//! # Limits: a lexical best effort, not a parser
//!
//! * Literal words only. `v == TRUE_CONST`, `["1", "true"].contains(&v)`,
//!   `let b: bool = v.parse()?` (no turbofish), `bool::from_str`, raw-string
//!   literals (`r"true"`), byte strings (`v == b"true"`), and a word alone on its
//!   line (a pattern list split so that neither `|` nor `=>` is beside it) are not
//!   seen.
//! * Nested or tuple patterns (`if let Some(Ok("1")) = ..`, `if let (Some("1"), _) = ..`)
//!   and a literal receiver of `.eq(..)` that is wrapped (`Some("true").eq(&raw)`) are
//!   not seen. None appear in the tree.
//! * A closure that returns a word (`.map(|_| "on")`, `.map_or_else(|_| "0".into(), …)`)
//!   looks like a pattern list (a single `|` before the literal) and is reported.
//!   There is none in the tree; allowlist one with a reason if it ever appears.
//! * Env context is per file: a file that reads any variable can report a
//!   comparison on a non-env value (allowlisted with a reason that says so), and a
//!   parse of a `&str` handed in from another file is missed unless its own file
//!   mentions a marker.
//! * The lexer knows line, doc and (nested) block comments, normal, byte and raw
//!   strings and char literals, enough to blank them for brace depth (so `"{"` or
//!   `'}'` in a test module do not end it early). A line that starts inside a
//!   multi-line string is ignored up to where that string closes.
//! * Only inline test modules are skipped: a `#[cfg(test)]` attribute (optionally
//!   followed by more attributes) on a `mod name {` line. Out-of-line test modules
//!   (`#[cfg(test)] mod x;`, file `x.rs`) and `#[cfg(test)]` functions are scanned
//!   as live code. So are the less usual forms `#[cfg(test)] mod t {` on one line
//!   (rustfmt never writes it), `#[cfg(any(test, …))]` and `pub(in path) mod`:
//!   their bodies are over-reported, never silently skipped. `tests/`, `benches/`
//!   and build scripts are not scanned.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Quoted words that make a boolean parse shape (ASCII case-insensitive).
const BOOL_WORDS: [&str; 8] = ["true", "false", "1", "0", "yes", "no", "on", "off"];

/// A file whose live code contains one of these reads the environment.
const ENV_MARKERS: [&str; 4] = ["env::var", "\"NOETL_", "from_lookup", "lookup("];

/// The helpers themselves: the one place allowed to spell the vocabulary out.
const EXEMPT: [&str; 2] = ["src/env_flag.rs", "orchestrate-core/src/env_flag.rs"];

const FIX_HINT: &str = concat!(
    "use noetl_orchestrate_core::env_flag::parse/enabled (or an OffFlag in src/env_flag.rs); ",
    "do not hand-roll boolean env parsing; if this site must keep its own parse ",
    "(an auth/security gate or a deferred flag) add an Allow entry with a reason ",
    "and ask the owner"
);

/// A raw boolean parse in live code.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Finding {
    /// Crate-relative path with forward slashes.
    file: String,
    /// 1-based; for the message only (the allowlist keys on text).
    line: usize,
    /// The line as written, trimmed.
    text: String,
}

/// One tolerated legacy parse: exactly `count` live lines of `file` whose trimmed
/// text is `line_text`.
struct Allow {
    file: &'static str,
    line_text: &'static str,
    count: usize,
    reason: &'static str,
}

/// Every raw boolean parse in the tree today. Converting any of these needs the
/// owner's OK (gates) or the F1 step (deferred flags); do not "fix" them here.
const ALLOWLIST: &[Allow] = &[
    // ---- Gates: route mounts, dispatch, trust, credentials (owner OK to convert) ----
    Allow {
        file: "src/handlers/mcp_server.rs",
        line_text: r#"get(MCP_SERVER_ENV).as_deref() == Some("true")"#,
        count: 1,
        reason: "gate: NOETL_MCP_SERVER mounts /mcp; strict == true; owner OK needed",
    },
    Allow {
        file: "src/handlers/agent_endpoint.rs",
        line_text: r#"get(AGENT_ENDPOINT_ENV).as_deref() == Some("true")"#,
        count: 1,
        reason: "gate: NOETL_AGENT_ENDPOINT mounts agent routes; owner OK needed",
    },
    Allow {
        file: "src/handlers/dsl.rs",
        line_text: r#"get(DSL_KB_ENV).as_deref() == Some("true")"#,
        count: 1,
        reason: "gate: NOETL_DSL_KB mounts DSL knowledge-base routes; owner OK needed",
    },
    Allow {
        file: "src/lib.rs",
        line_text: r#""1" | "true" | "yes" | "on""#,
        count: 1,
        reason: "gate: NOETL_REGISTRY_ENABLED mounts the internal registry; owner OK needed",
    },
    Allow {
        file: "src/ehgraph_embedded.rs",
        line_text: r#".map(|v| v == "true")"#,
        count: 1,
        reason: "gate: NOETL_EHGRAPH_EMBEDDED mounts the embedded graph; owner OK needed",
    },
    Allow {
        file: "src/services/catalog_cas.rs",
        line_text: r#"let on = |k: &str| get(k).is_some_and(|v| v.trim() == "true");"#,
        count: 1,
        reason: "gate: NOETL_CATALOG_CAS/PINNING/HOT_RELOAD (routes, code); owner OK needed",
    },
    Allow {
        file: "src/services/catalog_peer.rs",
        line_text: r#"let on = |k: &str| get(k).is_some_and(|v| v.trim() == "true");"#,
        count: 1,
        reason: "gate: NOETL_CATALOG_DISCOVERY/URI_FETCH (routes, trust); owner OK needed",
    },
    Allow {
        file: "src/services/catalog_remote.rs",
        line_text: r#"let on = |k: &str| get(k).is_some_and(|v| v.trim() == "true");"#,
        count: 1,
        reason: "gate: NOETL_CATALOG_REMOTE_SERVE/REMOTE_CALLS (trust); owner OK needed",
    },
    Allow {
        file: "src/services/catalog_remote.rs",
        line_text: r#".map(|v| v.trim() == "true")"#,
        count: 1,
        reason: "gate: NOETL_CATALOG_REMOTE_PUSH (trust, mounts wait route); owner OK",
    },
    Allow {
        file: "src/handlers/events_arrow.rs",
        line_text: r#"Some("enabled") | Some("true") | Some("1")"#,
        count: 1,
        reason: "gate: NOETL_EVENTS_ARROW_INGEST dispatch branch; owner OK needed",
    },
    Allow {
        file: "src/instances/mod.rs",
        line_text: r#"std::env::var(REGISTRY_ENV).ok().as_deref() == Some("true")"#,
        count: 1,
        reason: "trust gate: NOETL_INSTANCE_REGISTRY mounts instance routes; owner OK",
    },
    Allow {
        file: "src/instances/mod.rs",
        line_text: r#"if std::env::var(PUSH_ENV).ok().as_deref() == Some("true") {"#,
        count: 1,
        reason: "trust gate: NOETL_INSTANCE_PUSH push delivery; owner OK needed",
    },
    Allow {
        file: "src/instances/graph.rs",
        line_text: r#"if std::env::var(WRITER_ENV).ok().as_deref() != Some("true") {"#,
        count: 1,
        reason: "trust gate: NOETL_EHGRAPH_TOPOLOGY_WRITER (token credential); owner OK",
    },
    Allow {
        file: "src/main.rs",
        line_text: r#""1" | "true" | "yes" | "on""#,
        count: 1,
        reason: "credential gate: NOETL_ALLOW_INSECURE_DEFAULT_KEY; owner OK needed",
    },
    Allow {
        file: "src/services/secret_audit.rs",
        line_text: r#"Some("1") | Some("true") | Some("TRUE") | Some("yes") | Some("YES")"#,
        count: 1,
        reason: "credential gate: NOETL_SECRET_AUDIT_REQUIRED (exact list); owner OK",
    },
    Allow {
        file: "src/handlers/auth_verify.rs",
        line_text: r#""true" | "1" | "enforce" | "on" => VerifyMode::Enforce,"#,
        count: 1,
        reason: "auth gate, tri-state mode: NOETL_AUTH_VERIFY_SIGNATURE; owner OK needed",
    },
    Allow {
        file: "src/auth_gate.rs",
        line_text: r#""off" => (Mode::Off, ModeSource::Explicit),"#,
        count: 1,
        reason: "auth gate mode value, not a flag: NOETL_INTERNAL_AUTH_MODE=off",
    },
    // ---- Deferred to F1 (converting them changes results) ----
    Allow {
        file: "src/handlers/ehdb_embedded.rs",
        line_text: r#".map(|v| v == "true")"#,
        count: 1,
        reason: "deferred F1: NOETL_EHDB_EMBEDDED, strict == true",
    },
    Allow {
        file: "src/handlers/ehdb_embedded.rs",
        line_text: r#".map(|v| v.eq_ignore_ascii_case("false") || v == "0")"#,
        count: 1,
        reason: "deferred F1: NOETL_EHDB_TAIL_CLEANUP, default-on opt-out",
    },
    Allow {
        file: "src/handlers/ehdb_embedded.rs",
        line_text: r#".map(|v| v.eq_ignore_ascii_case("true") || v == "1")"#,
        count: 2,
        reason: "deferred F1: NOETL_EHDB_TAIL_REPLICATION and NOETL_EHDB_REPLICA_BACKFILL",
    },
    Allow {
        file: "src/handlers/ehdb_projection_fold.rs",
        line_text: r#".map(|v| v == "true")"#,
        count: 1,
        reason: "deferred F1: NOETL_EHDB_PROJECTION_SERVE_ON_BEHIND, strict == true",
    },
    Allow {
        file: "src/handlers/ehdb_projection_fold.rs",
        line_text: "raw.and_then(|v| v.trim().parse::<bool>().ok())",
        count: 1,
        reason: "deferred F1: NOETL_REFS_IN_STATE direct read (envy field's var)",
    },
    Allow {
        file: "src/handlers/ehdb_mirror_repair_sweep.rs",
        line_text: r#"matches!(raw.map(str::trim), Some("true"))"#,
        count: 1,
        reason: "deferred F1: NOETL_EHDB_MIRROR_REPAIR_SWEEP, strict trim == true",
    },
    Allow {
        file: "src/handlers/ehdb_eventlog_mirror.rs",
        line_text: r#"v == "1" || v == "true" || v == "on" || v == "enabled""#,
        count: 1,
        reason: "deferred F1: NOETL_EHDB_SINK_MIRROR, accepts `enabled`",
    },
    Allow {
        file: "src/runtime_registry.rs",
        line_text: r#"Some("false") | Some("0") | Some("off")"#,
        count: 1,
        reason: "deferred F1: NOETL_RUNTIME_REGISTRY, default-on opt-out",
    },
    // ---- Multi-valued modes, not flags (off|shadow|on) ----
    Allow {
        file: "src/services/event_archive.rs",
        line_text: r#""on" | "true" | "1" | "yes" => Self::On,"#,
        count: 2,
        reason: "mode value, not a flag: NOETL_EHDB_ARCHIVE_RETOUCH and _KNOWN_PERSIST",
    },
    // ---- Not environment variables (the file reads env elsewhere) ----
    Allow {
        file: "src/handlers/catalog_log.rs",
        line_text: r#"let dry_run = q.get("dry_run").map(|v| v == "true").unwrap_or(false);"#,
        count: 1,
        reason: "non-env: HTTP query parameter `dry_run`",
    },
    Allow {
        file: "src/instances/mod.rs",
        line_text: r#""accepts_tasks" => q.accepts_tasks = Some(v == "true"),"#,
        count: 1,
        reason: "non-env: instance list query field `accepts_tasks`",
    },
    Allow {
        file: "src/instances/mod.rs",
        line_text: r#""include_stale" => q.include_stale = v == "true","#,
        count: 1,
        reason: "non-env: instance list query field `include_stale`",
    },
    Allow {
        file: "src/services/catalog.rs",
        line_text: r#"if mode == "off" {"#,
        count: 1,
        reason: "non-env: playbook subscription `spool.mode` value",
    },
];

// ---------------------------------------------------------------------------
// Lexer
// ---------------------------------------------------------------------------

/// A normal string literal that opens and closes on one line.
struct Lit {
    /// Byte offset of the opening quote in [`Line::view`].
    start: usize,
    /// Byte offset just past the closing quote.
    end: usize,
    /// The text between the quotes, escapes as written.
    content: String,
}

/// One source line after lexing. `orig`, `view` and `code` get one char per
/// source char.
#[derive(Default)]
struct Line {
    /// As written, without a trailing `\r`.
    orig: String,
    /// Comments blanked, and string text carried over from an earlier line
    /// blanked; literals that open on this line kept as written.
    view: String,
    /// Code only: every literal and comment blanked (for brace depth).
    code: String,
    lits: Vec<Lit>,
}

impl Line {
    fn push(&mut self, orig: char, view: char, code: char) {
        self.orig.push(orig);
        self.view.push(view);
        self.code.push(code);
    }

    fn finish(mut self) -> Self {
        if self.orig.ends_with('\r') {
            self.orig.pop();
            self.view.pop();
            self.code.pop();
        }
        self
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lex {
    Code,
    LineComment,
    /// Nesting depth.
    Block(u32),
    Str,
    /// Number of `#`s.
    Raw(usize),
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Does a raw string (`r"`, `r#"`, `br"`) open at `chars[i]`? Its `#` count.
fn raw_open(chars: &[char], i: usize) -> Option<usize> {
    let ident_before = |k: usize| k > 0 && is_ident(chars[k - 1]);
    let byte_prefix = ident_before(i) && chars[i - 1] == 'b' && !ident_before(i - 1);
    if chars[i] != 'r' || (ident_before(i) && !byte_prefix) {
        return None;
    }
    let hashes = chars[i + 1..].iter().take_while(|&&c| c == '#').count();
    (chars.get(i + 1 + hashes) == Some(&'"')).then_some(hashes)
}

/// Length in chars of a char literal opening at `chars[i]`; `None` for a
/// lifetime, a label or anything else.
fn char_lit_len(chars: &[char], i: usize) -> Option<usize> {
    if chars[i] != '\'' {
        return None;
    }
    match chars.get(i + 1).copied() {
        Some('\\') => {
            let close = (i + 3..chars.len()).find(|&k| chars[k] == '\'' || chars[k] == '\n')?;
            (chars[close] == '\'').then_some(close - i + 1)
        }
        Some(c) if c != '\n' && chars.get(i + 2) == Some(&'\'') => Some(3),
        _ => None,
    }
}

fn lex(text: &str) -> Vec<Line> {
    let chars: Vec<char> = text.chars().collect();
    let mut lines = Vec::new();
    let mut cur = Line::default();
    let mut state = Lex::Code;
    // Inside `Lex::Str`: the previous char was an unconsumed `\`.
    let mut escaped = false;
    // The open literal started on the current line.
    let mut same_line = false;
    let mut lit_start = 0;
    let mut lit = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if c == '\n' {
            lines.push(std::mem::take(&mut cur).finish());
            if state == Lex::LineComment {
                state = Lex::Code;
            }
            // A `\` before a newline escapes the newline itself.
            escaped = false;
            same_line = false;
            i += 1;
            continue;
        }
        let in_lit = if same_line { c } else { ' ' };
        match state {
            Lex::Code => {
                if c == '/' && next == Some('/') {
                    state = Lex::LineComment;
                    cur.push(c, ' ', ' ');
                } else if c == '/' && next == Some('*') {
                    state = Lex::Block(1);
                    cur.push(c, ' ', ' ');
                    cur.push('*', ' ', ' ');
                    i += 1;
                } else if c == '"' {
                    state = Lex::Str;
                    escaped = false;
                    same_line = true;
                    lit_start = cur.view.len();
                    lit.clear();
                    cur.push(c, c, ' ');
                } else if let Some(hashes) = raw_open(&chars, i) {
                    state = Lex::Raw(hashes);
                    same_line = true;
                    for &k in &chars[i..=i + 1 + hashes] {
                        cur.push(k, k, ' ');
                    }
                    i += 1 + hashes;
                } else if let Some(len) = char_lit_len(&chars, i) {
                    for &k in &chars[i..i + len] {
                        cur.push(k, k, ' ');
                    }
                    i += len - 1;
                } else {
                    cur.push(c, c, c);
                }
            }
            Lex::LineComment => cur.push(c, ' ', ' '),
            Lex::Block(depth) => {
                if c == '/' && next == Some('*') {
                    state = Lex::Block(depth + 1);
                    cur.push(c, ' ', ' ');
                    cur.push('*', ' ', ' ');
                    i += 1;
                } else if c == '*' && next == Some('/') {
                    state = if depth == 1 {
                        Lex::Code
                    } else {
                        Lex::Block(depth - 1)
                    };
                    cur.push(c, ' ', ' ');
                    cur.push('/', ' ', ' ');
                    i += 1;
                } else {
                    cur.push(c, ' ', ' ');
                }
            }
            Lex::Str => {
                cur.push(c, in_lit, ' ');
                if escaped {
                    escaped = false;
                    lit.push(c);
                } else if c == '\\' {
                    escaped = true;
                    lit.push(c);
                } else if c == '"' {
                    state = Lex::Code;
                    if same_line {
                        let end = cur.view.len();
                        let content = std::mem::take(&mut lit);
                        cur.lits.push(Lit {
                            start: lit_start,
                            end,
                            content,
                        });
                    }
                } else {
                    lit.push(c);
                }
            }
            Lex::Raw(hashes) => {
                let closes = c == '"' && (1..=hashes).all(|k| chars.get(i + k) == Some(&'#'));
                if closes {
                    for &k in &chars[i..=i + hashes] {
                        let v = if same_line { k } else { ' ' };
                        cur.push(k, v, ' ');
                    }
                    state = Lex::Code;
                    i += hashes;
                } else {
                    cur.push(c, in_lit, ' ');
                }
            }
        }
        i += 1;
    }
    if !cur.orig.is_empty() {
        lines.push(cur.finish());
    }
    lines
}

// ---------------------------------------------------------------------------
// Scanner (pure)
// ---------------------------------------------------------------------------

fn opens_inline_module(t: &str) -> bool {
    let rest = ["pub(crate) ", "pub(super) ", "pub "]
        .iter()
        .fold(t, |s, p| s.strip_prefix(p).unwrap_or(s));
    rest.starts_with("mod ") && rest.ends_with('{')
}

/// If `lines[at]` is a `#[cfg(test)]` attribute on an inline `mod … {`, the index
/// just past the module's closing brace (naive depth over code-only text).
fn test_module_end(lines: &[Line], at: usize) -> Option<usize> {
    let attr = lines[at].view.trim();
    if !attr.starts_with("#[cfg(test)]") && !attr.starts_with("#[cfg(all(test") {
        return None;
    }
    // More attributes, blank or comment lines may sit in between.
    let open = (at + 1..lines.len()).find(|&k| {
        let t = lines[k].view.trim();
        !t.is_empty() && !t.starts_with("#[")
    })?;
    if !opens_inline_module(lines[open].view.trim()) {
        return None;
    }
    let mut depth = 0i64;
    for (k, line) in lines.iter().enumerate().skip(open) {
        depth += line.code.matches('{').count() as i64;
        depth -= line.code.matches('}').count() as i64;
        if depth <= 0 {
            return Some(k + 1);
        }
    }
    Some(lines.len())
}

/// `(1-based line number, line)` for every line outside inline test modules.
fn live_lines(lines: &[Line]) -> Vec<(usize, &Line)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        if let Some(end) = test_module_end(lines, i) {
            i = end;
            continue;
        }
        out.push((i + 1, &lines[i]));
        i += 1;
    }
    out
}

fn is_bool_word(s: &str) -> bool {
    BOOL_WORDS.iter().any(|w| s.eq_ignore_ascii_case(w))
}

/// A boolean-word literal sits between `before` and `after` on its line: is it
/// being compared, matched or case-folded against?
fn parses_bool_literal(before: &str, after: &str) -> bool {
    let mut pre = before.trim_end();
    let mut post = after.trim_start();
    if pre.ends_with("eq_ignore_ascii_case(") || pre.contains("matches!(") {
        return true;
    }
    // Reversed: `"true".eq_ignore_ascii_case(&v)`, `"1".eq(&v)`.
    if post.starts_with(".eq_ignore_ascii_case(") || post.starts_with(".eq(") {
        return true;
    }
    // `Some("true")` and `Ok("true")` behave like `"true"`.
    for wrapper in ["Some(", "Ok("] {
        let Some(p) = pre.strip_suffix(wrapper) else {
            continue;
        };
        if p.ends_with(is_ident) {
            continue;
        }
        if let Some(q) = post.strip_prefix(')') {
            pre = p.trim_end();
            post = q.trim_start();
            break;
        }
    }
    let pipe_after = post.starts_with('|') && !post.starts_with("||");
    let pipe_before = pre.ends_with('|') && !pre.ends_with("||");
    // `if let Ok("1") = raw`, `let Some("on") = raw else`: one refutable pattern.
    let let_pattern = pre
        .strip_suffix("let")
        .is_some_and(|p| !p.ends_with(is_ident))
        && post.starts_with('=')
        && !post.starts_with("==")
        && !post.starts_with("=>");
    pre.ends_with("==")
        || pre.ends_with("!=")
        || post.starts_with("==")
        || post.starts_with("!=")
        || post.starts_with("=>")
        || pipe_after
        || pipe_before
        || let_pattern
}

fn is_raw_bool_parse(line: &Line) -> bool {
    let view = line.view.as_str();
    if view.contains("parse::<bool>") {
        return true;
    }
    line.lits
        .iter()
        .filter(|lit| is_bool_word(&lit.content))
        .any(|lit| parses_bool_literal(&view[..lit.start], &view[lit.end..]))
}

/// The raw boolean parses in one file's live code; empty when the file never
/// reads the environment. Pure: no filesystem.
fn scan_source(file: &str, text: &str) -> Vec<Finding> {
    let lines = lex(text);
    let live_code = live_lines(&lines);
    let reads_env = live_code
        .iter()
        .any(|(_, l)| ENV_MARKERS.iter().any(|m| l.view.contains(*m)));
    if !reads_env {
        return Vec::new();
    }
    live_code
        .into_iter()
        .filter(|(_, l)| is_raw_bool_parse(l))
        .map(|(line, l)| Finding {
            file: file.to_string(),
            line,
            text: l.orig.trim().to_string(),
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Ratchet (pure)
// ---------------------------------------------------------------------------

/// Every way `findings` and `allowlist` disagree; empty when they match exactly.
fn check(findings: &[Finding], allowlist: &[Allow]) -> Vec<String> {
    let mut problems = Vec::new();
    let mut keys = BTreeSet::new();
    for a in allowlist {
        let (file, text) = (a.file, a.line_text);
        if !keys.insert((file, text)) {
            problems.push(format!("duplicate Allow entry: {file} `{text}`"));
        }
        if a.reason.trim().is_empty() {
            problems.push(format!("Allow entry without a reason: {file} `{text}`"));
        }
    }
    let mut groups: BTreeMap<(&str, &str), Vec<usize>> = BTreeMap::new();
    for f in findings {
        groups
            .entry((f.file.as_str(), f.text.as_str()))
            .or_default()
            .push(f.line);
    }
    for (&(file, text), lines) in &groups {
        let entry = allowlist
            .iter()
            .find(|a| a.file == file && a.line_text == text);
        match entry {
            None => {
                for line in lines {
                    problems.push(format!(
                        "{file}:{line}: `{text}`: raw boolean env parse; {FIX_HINT}"
                    ));
                }
            }
            Some(a) if a.count != lines.len() => {
                let (want, got) = (a.count, lines.len());
                problems.push(format!(
                    "{file}: `{text}` occurs {got} time(s) (lines {lines:?}) but its Allow \
                     entry says count {want}. A new copy must not hide behind an existing \
                     entry ({FIX_HINT}); a removed copy must tighten the count."
                ));
            }
            Some(_) => {}
        }
    }
    for a in allowlist {
        let (file, text) = (a.file, a.line_text);
        if !groups.contains_key(&(file, text)) {
            problems.push(format!(
                "stale Allow entry: {file} `{text}` matches no line; remove it, the legacy \
                 parse is gone"
            ));
        }
    }
    problems
}

// ---------------------------------------------------------------------------
// The real tree
// ---------------------------------------------------------------------------

fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries =
        std::fs::read_dir(dir).unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()));
    for entry in entries {
        let path = entry
            .unwrap_or_else(|e| panic!("cannot read an entry of {}: {e}", dir.display()))
            .path();
        if path.is_dir() {
            rs_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// `src`, `orchestrate-core/src` and every `plugins/*/src`.
fn scan_roots(base: &Path) -> Vec<PathBuf> {
    let mut roots = vec![base.join("src"), base.join("orchestrate-core/src")];
    if let Ok(plugins) = std::fs::read_dir(base.join("plugins")) {
        let mut found: Vec<PathBuf> = plugins
            .flatten()
            .map(|e| e.path().join("src"))
            .filter(|p| p.is_dir())
            .collect();
        found.sort();
        roots.extend(found);
    }
    roots
}

fn scan_tree() -> Vec<Finding> {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    for root in scan_roots(base) {
        assert!(root.is_dir(), "scan root missing: {}", root.display());
        rs_files(&root, &mut files);
    }
    files.sort();
    let mut findings = Vec::new();
    for path in files {
        let rel = path
            .strip_prefix(base)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        if EXEMPT.contains(&rel.as_str()) {
            continue;
        }
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
        findings.extend(scan_source(&rel, &text));
    }
    findings
}

#[test]
fn no_new_raw_boolean_env_parsing() {
    let problems = check(&scan_tree(), ALLOWLIST);
    assert!(
        problems.is_empty(),
        "{} raw boolean env parse problem(s):\n{}",
        problems.len(),
        problems.join("\n")
    );
}

// ---------------------------------------------------------------------------
// Self-tests: the scanner
// ---------------------------------------------------------------------------

/// A file prelude that reads the environment.
const READS_ENV: &str = r#"fn r() -> Option<String> { std::env::var("X").ok() }
"#;

/// A raw parse with no environment read of its own.
const ON_TRUE: &str = r#"fn on(v: &str) -> bool { v == "true" }"#;

/// The flagged lines of `body`, placed after an environment read.
fn flagged(body: &str) -> Vec<String> {
    let src = format!("{READS_ENV}{body}\n");
    scan_source("a.rs", &src)
        .into_iter()
        .map(|f| f.text)
        .collect()
}

fn texts(found: &[Finding]) -> Vec<&str> {
    found.iter().map(|f| f.text.as_str()).collect()
}

#[test]
fn catches_each_shape() {
    let shapes = [
        r#"let on = v == "true";"#,
        r#"if v != "1" {"#,
        r#"let on = "true" == v;"#,
        r#"let on = v.eq_ignore_ascii_case("yes");"#,
        r#""1" | "true" => true,"#,
        r#""on" | "true" | "1" | "yes" => Mode::On,"#,
        r#""On" => Mode::On,"#,
        r#"let on = matches!(v.as_str(), "on");"#,
        r#"let on = matches!(raw, Some("1") | Some("TRUE"));"#,
        r#"let on = raw.as_deref() == Some("true");"#,
        r#"let on = std::env::var("X").as_deref() == Ok("true");"#,
        r#"if std::env::var("X").as_deref() != Ok("1") {"#,
        r#"if let Ok("1") | Ok("on") = raw {"#,
        r#"if let Ok("true") = std::env::var("X").as_deref() {"#,
        r#"if let Some("1") = raw.as_deref() {"#,
        r#"let Some("on") = raw else {"#,
        r#"while let Some("yes") = it.next() {"#,
        r#"if let "true" = s {"#,
        r#"let on = "true".eq_ignore_ascii_case(&v);"#,
        r#"let on = "1".eq(&v);"#,
        "let on = v.trim().parse::<bool>().unwrap_or(false);",
        r#"let on = v.trim().to_ascii_lowercase() == "yes";"#,
        r#"let on = v.to_lowercase() != "off";"#,
    ];
    for shape in shapes {
        assert_eq!(flagged(shape), [shape], "{shape}");
    }
}

#[test]
fn catches_a_rustfmt_split_chain() {
    let src = r#"pub fn armed() -> bool {
    std::env::var("NOETL_ARMED")
        .ok()
        .map(|v| v == "true")
        .unwrap_or(false)
}
"#;
    let found = scan_source("src/a.rs", src);
    assert_eq!(texts(&found), [r#".map(|v| v == "true")"#]);
    assert_eq!(found[0].file, "src/a.rs");
    assert_eq!(found[0].line, 4);
}

#[test]
fn catches_a_split_matches_pattern_list() {
    let body = r#"fn on(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}"#;
    assert_eq!(flagged(body), [r#""1" | "true" | "yes" | "on""#]);
}

#[test]
fn ignores_helpers_and_non_boolean_reads() {
    let clean = [
        "let on = env_flag::parse(&raw).unwrap_or(false);",
        "let on = noetl_orchestrate_core::env_flag::enabled(raw.as_deref());",
        "let on = noetl_server::env_flag::CHAIN_ADVANCE.enabled();",
        "if env_flag::RESULT_TIER_GC.enabled() {",
        "let n: u64 = raw.trim().parse::<u64>().unwrap_or(1);",
        r#"let n = std::env::var("NOETL_N").ok().and_then(|v| v.parse::<u64>().ok());"#,
        r#"let s = v == "truest";"#,
        r#"let s = v == "true_ish" || v == "ontology";"#,
        r#"let d = raw.unwrap_or_else(|| "true".to_string());"#,
        r#"let label = if on { "on" } else { "off" };"#,
        r#"let mode = match v { "shadow" => 1, _ => 0 };"#,
        r#"let r: Result<&str, ()> = Ok("on");"#,
        r#"let r = isOk("true") == x;"#,
        r#"let n = "true".len();"#,
        r#"let x = "true";"#,
        r#"let on = "true";"#,
        r#"let s: &str = "on";"#,
        "let Some(v) = raw else {",
        "if let Some(v) = raw.as_deref() {",
    ];
    for line in clean {
        assert!(flagged(line).is_empty(), "{line}");
    }
}

#[test]
fn ignores_comments() {
    let body = r#"// was: v == "true"
/// Strict `== "true"`.
//! `"1" | "on"`
/* v == "true"
   "1" | "yes" => on */
let x = 1; // v == "true""#;
    assert!(flagged(body).is_empty(), "{:?}", flagged(body));
}

#[test]
fn ignores_text_inside_multiline_strings() {
    let src = r##"fn r() -> Option<String> { std::env::var("NOETL_X").ok() }
const DOC: &str = r#"
    v == "true"
    "1" | "on" => x
"#;
const MSG: &str = "first line
    v == \"true\" ";
"##;
    assert!(scan_source("a.rs", src).is_empty());
}

#[test]
fn skips_inline_test_modules_but_not_code_after_them() {
    let src = r##"fn live() -> Option<String> {
    std::env::var("NOETL_X").ok()
}

#[cfg(test)]
#[cfg_attr(miri, ignore)]
mod tests {
    #[test]
    fn t() {
        let open = "{ {";
        let close = '}';
        let raw = r#"}"#;
        // }
        assert!(v == "true");
    }
}

fn after(v: &str) -> bool {
    v == "1"
}
"##;
    let found = scan_source("a.rs", src);
    assert_eq!(texts(&found), [r#"v == "1""#]);
    assert_eq!(found[0].line, 19);
}

#[test]
fn files_that_never_read_the_environment_are_not_flagged() {
    assert!(scan_source("a.rs", ON_TRUE).is_empty());
    // A marker in a comment does not count.
    let commented = format!("// std::env::var(\"X\")\n{ON_TRUE}\n");
    assert!(scan_source("a.rs", &commented).is_empty());
    // Nor does an environment read inside a test module.
    let test_only = r#"#[cfg(test)]
mod tests {
    fn f() { let _ = std::env::var("X"); }
}
"#;
    let src = format!("{ON_TRUE}\n{test_only}");
    assert!(scan_source("a.rs", &src).is_empty());
}

#[test]
fn each_env_marker_makes_a_file_env_reading() {
    for marker in [
        r#"std::env::var("X")"#,
        r#"std::env::var_os("X")"#,
        r#""NOETL_X""#,
        "Flags::from_lookup(get)",
        r#"cfg.lookup("k")"#,
    ] {
        let src = format!("fn m() {{ let _ = {marker}; }}\n{ON_TRUE}\n");
        assert_eq!(texts(&scan_source("a.rs", &src)), [ON_TRUE], "{marker}");
    }
}

// ---------------------------------------------------------------------------
// Self-tests: the ratchet
// ---------------------------------------------------------------------------

fn finding(file: &str, line: usize, text: &str) -> Finding {
    Finding {
        file: file.to_string(),
        line,
        text: text.to_string(),
    }
}

fn allow(file: &'static str, text: &'static str, count: usize, reason: &'static str) -> Allow {
    Allow {
        file,
        line_text: text,
        count,
        reason,
    }
}

#[test]
fn ratchet_passes_on_exact_match() {
    let found = [finding("a.rs", 3, "x"), finding("a.rs", 9, "x")];
    assert!(check(&found, &[allow("a.rs", "x", 2, "gate")]).is_empty());
    assert!(check(&[], &[]).is_empty());
}

#[test]
fn ratchet_fails_on_uncovered_finding() {
    let found = [finding("a.rs", 3, "x")];
    let problems = check(&found, &[]);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].starts_with("a.rs:3: `x`"), "{problems:?}");
    assert!(problems[0].contains("env_flag::parse/enabled"));
    assert!(problems[0].contains("ask the owner"));
    // An entry for the same text in another file does not cover it (and is stale).
    let problems = check(&found, &[allow("b.rs", "x", 1, "gate")]);
    assert_eq!(problems.len(), 2, "{problems:?}");
}

#[test]
fn ratchet_fails_on_stale_entry() {
    let problems = check(&[], &[allow("a.rs", "x", 1, "gate")]);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains("the legacy parse is gone"));
}

#[test]
fn ratchet_fails_on_count_mismatch_both_ways() {
    let two = [finding("a.rs", 3, "x"), finding("a.rs", 9, "x")];
    let problems = check(&two, &[allow("a.rs", "x", 1, "gate")]);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains("occurs 2 time(s)"), "{problems:?}");
    assert!(problems[0].contains("count 1"), "{problems:?}");

    let one = [finding("a.rs", 3, "x")];
    let problems = check(&one, &[allow("a.rs", "x", 2, "gate")]);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains("occurs 1 time(s)"), "{problems:?}");
    assert!(problems[0].contains("count 2"), "{problems:?}");
}

#[test]
fn ratchet_fails_on_duplicate_or_unexplained_entries() {
    let found = [finding("a.rs", 3, "x")];
    let dup = [allow("a.rs", "x", 1, "gate"), allow("a.rs", "x", 1, "gate")];
    let problems = check(&found, &dup);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].starts_with("duplicate Allow entry"));

    let problems = check(&found, &[allow("a.rs", "x", 1, "  ")]);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].starts_with("Allow entry without a reason"));
}
