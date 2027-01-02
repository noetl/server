//! The leaked-guard signal must be WIRED, not merely computed — noetl/server#447.
//!
//! ⚠ `classify_in_flight` is a pure function whose tests pass whether or not
//! anything stamps the clock it reads. If the set sites stop recording
//! `orchestrate_in_flight_since`, every held guard reports an age of **0
//! seconds**, nothing ever crosses the stale threshold, and the gauge reads a
//! confident 0 while executions sit stranded forever.
//!
//! That failure is worse than no metric: a permanently-0 leak gauge is
//! affirmative evidence of health. This file asserts the clock is actually
//! stamped and cleared alongside the flag it shadows.

const EVENTS_RS: &str = include_str!("../src/handlers/events.rs");
const STATE_RS: &str = include_str!("../src/state.rs");
const ADVANCE_RS: &str = include_str!("../src/handlers/advance.rs");

/// Source with comments stripped — this crate documents the hazard in prose, and
/// a matcher that reads prose as code reports the warning as the defect.
/// Production code only — every `#[cfg(test)]` module removed.
///
/// ⚠ Not cosmetic, and not as simple as truncating at the first `#[cfg(test)]`:
/// `events.rs` INTERLEAVES test modules with production code (the first is at
/// line ~2073, while the guard's set sites are at ~3155 and ~3742). Truncating
/// would hide the very code being checked. So each test module is removed up to
/// its closing brace: the first one in column 0, as rustfmt leaves it. Counting
/// braces would end too early, at a `"\n}\n"` in a string of a test.
///
/// The counts here are of set/clear sites, and test fixtures legitimately assign
/// `orchestrate_in_flight_since` to build scenarios — scanning them makes the
/// counts disagree and reports a healthy file as broken, which is exactly how
/// this check first failed.
fn production_code(src: &str) -> String {
    let code = code_only(src);
    let mut out = String::with_capacity(code.len());
    let mut rest = code.as_str();
    while let Some(i) = rest.find("#[cfg(test)]") {
        out.push_str(&rest[..i]);
        let after = &rest[i..];
        // An item without a body ends with its semicolon.
        let end = match after.find(['{', ';']) {
            Some(at) if after[at..].starts_with(';') => Some(at + 1),
            Some(_) if out.is_empty() || out.ends_with('\n') => {
                after.find("\n}").map(|at| at + "\n}".len())
            }
            // Inside of an `impl`, say.
            Some(_) => Some(fn_at(after, 0).len()),
            None => None,
        };
        match end {
            Some(e) => rest = &after[e..],
            None => break,
        }
    }
    out.push_str(rest);
    out
}

fn code_only(src: &str) -> String {
    src.lines()
        .filter(|l| {
            let t = l.trim_start();
            !t.starts_with("//") && !t.starts_with("///") && !t.starts_with('*')
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The production code of every source file of the server, by path.
fn all_production_code() -> Vec<(String, String)> {
    let mut files = Vec::new();
    let mut dirs = vec![std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src")];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).expect("source directory") {
            let path = entry.expect("directory entry").path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                let src = std::fs::read_to_string(&path).expect("source file");
                files.push((path.display().to_string(), production_code(&src)));
            }
        }
    }
    files
}

/// The text from the `fn` that encloses `at` to the end of its body.
fn enclosing_fn(code: &str, at: usize) -> &str {
    let start = code[..at].rfind("fn ").expect("an enclosing function");
    fn_at(code, start)
}

/// The function whose signature contains `signature`.
fn fn_named<'a>(code: &'a str, signature: &str) -> &'a str {
    fn_at(code, code.find(signature).expect(signature))
}

fn fn_at(code: &str, start: usize) -> &str {
    let body = &code[start..];
    let open = body.find('{').expect("a body");
    let mut depth = 0usize;
    for (i, ch) in body[open..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            return &body[..open + i + 1];
        }
    }
    body
}

/// How many sites raise and lower the guard, and what is wrong with them: one
/// that leaves the clock as it was, or that the check cannot judge.
fn guard_sites(code: &str) -> (usize, usize, Vec<String>) {
    let (mut sets, mut clears, mut wrong) = (0, 0, Vec::new());
    for (at, found) in code.match_indices("orchestrate_in_flight = ") {
        let value = &code[at + found.len()..];
        let clock = if value.starts_with("true;") {
            sets += 1;
            "orchestrate_in_flight_since = Some(std::time::Instant::now());"
        } else if value.starts_with("false;") {
            clears += 1;
            "orchestrate_in_flight_since = None;"
        } else {
            wrong.push(format!(
                "neither raised nor lowered: {}",
                enclosing_fn(code, at)
            ));
            continue;
        };
        // Right after the flag, so that nothing can return in between.
        let next = value.split_once(';').map_or("", |(_, rest)| rest);
        let next = next.trim_start().split_inclusive(';').next().unwrap_or("");
        if !next.ends_with(clock) || next.contains(['{', '}']) {
            wrong.push(format!("the clock is not kept: {}", enclosing_fn(code, at)));
        }
    }
    // A literal would raise it past both checks.
    for (at, _) in code.match_indices("orchestrate_in_flight: true") {
        wrong.push(format!("raised in a literal: {}", enclosing_fn(code, at)));
    }
    (sets, clears, wrong)
}

/// ⭐ Every site that sets the guard must stamp the clock, and every site that
/// clears it must clear the clock.
///
/// An unstamped guard reports an age of 0 forever, so it never crosses the stale
/// threshold and the leak gauge reads a confident 0 while executions sit
/// stranded (noetl/server#447). A stale timestamp left behind would make the
/// NEXT drive look instantly old.
///
/// The sites are methods of `ExecOrchState` now; the whole crate is searched, so
/// that one added anywhere is seen.
#[test]
fn the_guard_clock_is_stamped_and_cleared_with_the_flag() {
    let (mut sets, mut clears) = (Vec::new(), Vec::new());
    for (path, code) in all_production_code() {
        let (raised, lowered, wrong) = guard_sites(&code);
        assert!(wrong.is_empty(), "{path}:\n{}", wrong.join("\n"));
        sets.extend(vec![path.clone(); raised]);
        clears.extend(vec![path; lowered]);
    }
    // `await_drive`, and `stop_waiting` and `expire_in_flight_guard`. Another
    // site is not wrong, but the test below has to know it.
    assert_eq!(sets.len(), 1, "has the guard been renamed? {sets:?}");
    assert_eq!(clears.len(), 2, "has the guard been renamed? {clears:?}");
    let state = production_code(STATE_RS);
    assert_eq!(guard_sites(fn_named(&state, "fn await_drive(")).0, 1);
    assert_eq!(guard_sites(fn_named(&state, "fn stop_waiting(")).1, 1);
}

/// ⭐ Every drive that goes out must raise the guard, and every way a drive can
/// end must lower it. A correct pair of methods that nobody calls leaks as
/// silently as an unstamped flag.
#[test]
fn every_drive_raises_the_guard_and_its_end_lowers_it() {
    let events = production_code(EVENTS_RS);
    let advance = production_code(ADVANCE_RS);
    let all = all_production_code();
    let calls = |call: &str| -> usize { all.iter().map(|(_, c)| c.matches(call).count()).sum() };

    // Dispatched to the pool: raised under the id the reply will name.
    let sent = calls("::dispatch_orchestrate_command(");
    assert!(sent > 0, "no dispatch found: has it been renamed?");
    for (at, _) in events.match_indices("let dispatch_id =") {
        let rest = &events[at..];
        let end = rest.find(".await?;").expect("a dispatch") + ".await?;".len();
        assert!(
            rest[end..]
                .trim_start()
                .starts_with("cache.await_drive(dispatch_id);"),
            "a dispatch does not raise the guard at once"
        );
    }
    assert_eq!(
        events.matches("cache.await_drive(dispatch_id)").count(),
        sent
    );
    // Driven by the worker itself.
    let begin = fn_named(&advance, "async fn begin(");
    assert_eq!(
        begin.matches("cache.await_drive(trigger_event_id)").count(),
        1
    );
    assert_eq!(calls(".await_drive("), sent + 1, "an unknown way to drive");

    // Answered: lowered before anything can return.
    let apply = fn_named(&events, "async fn apply_worker_orchestration(");
    let lowered = apply
        .find("cache.drive_over(reply.id())")
        .expect("an answer does not lower the guard");
    for exit in ["return ", "?;", "?)"] {
        assert!(
            apply.find(exit).is_none_or(|at| lowered < at),
            "`{exit}` can leave the guard up"
        );
    }
    // Given up by the worker, or abandoned.
    for end in ["async fn abort(", "local_drive.take_abandoned("] {
        let from = advance.find(end).expect(end);
        let body = enclosing_fn(&advance, from + "async fn ".len());
        assert_eq!(body.matches("cache.drive_over(").count(), 1, "{end}");
    }
    let state = production_code(STATE_RS);
    assert!(fn_named(&state, "fn drive_over(").contains("self.stop_waiting()"));
}

/// The field must exist on the cached state, or nothing above compiles meaning.
#[test]
fn the_cached_state_carries_the_clock() {
    assert!(
        code_only(STATE_RS).contains("orchestrate_in_flight_since"),
        "ExecOrchState no longer carries the in-flight clock"
    );
}

/// ⭐ The sample must reach the gauges. A computed-but-unpublished number is the
/// noetl/ai-meta#343 failure mode: correct, tested, and connected to nothing.
#[test]
fn the_sample_is_published_to_the_gauges() {
    let code = code_only(EVENTS_RS);
    assert!(
        code.contains("record_orchestrate_in_flight("),
        "the reconcile poller never publishes the guard sample, so the gauges \
         stay absent from /metrics and the leak remains invisible"
    );
    assert!(
        code.contains("sample_in_flight_ages(&state)"),
        "nothing samples the guard ages"
    );
}

/// ⚠⚠ Observation must stay observation. This change deliberately does NOT
/// release a stale guard — that is noetl/server#447 options 1 and 2, which trade
/// a silent hang for possible duplicate work and are the owner's call.
#[test]
fn the_reporter_does_not_release_a_guard() {
    let code = code_only(EVENTS_RS);
    let from = code
        .find("async fn sample_in_flight_ages")
        .expect("the sampler");
    let body = &code[from..from + 1200.min(code.len() - from)];
    assert!(
        !body.contains("orchestrate_in_flight = false"),
        "the sampler clears a guard — that is a semantics change, not \
         observation, and it is explicitly held for the owner:\n{body}"
    );
}

/// Positive control: the matchers must be able to see what they look for, and
/// must not fire on prose describing it.
#[test]
fn the_matchers_can_actually_fail() {
    let planted = "fn f() {\n    cache.orchestrate_in_flight = true;\n}";
    assert_eq!(
        code_only(planted)
            .matches("orchestrate_in_flight = true")
            .count(),
        1
    );
    assert_eq!(
        code_only(planted)
            .matches("orchestrate_in_flight_since = Some(")
            .count(),
        0,
        "an unstamped set site must be visible to the matcher"
    );

    // A test module is removed whole, and nothing after it.
    let mixed = "fn a() {}\n#[cfg(test)]\nmod t {\n    const END: &str = \"\\n}\\n\";\n    \
                 fn x() {}\n}\nfn b() {}\n";
    assert_eq!(production_code(mixed), "fn a() {}\n\nfn b() {}");

    // The check itself, on each way to get it wrong.
    let site = |body: &str| format!("fn f() {{\n    {body}\n}}\n");
    let stamp = "c.orchestrate_in_flight_since = Some(std::time::Instant::now());";
    let good = site(&format!("c.orchestrate_in_flight = true;\n    {stamp}"));
    assert_eq!(guard_sites(&good), (1, 0, vec![]));
    let good = site("c.orchestrate_in_flight = false;\n    c.orchestrate_in_flight_since = None;");
    assert_eq!(guard_sites(&good), (0, 1, vec![]));
    for bad in [
        "c.orchestrate_in_flight = true;".to_string(),
        "c.orchestrate_in_flight = false;".to_string(),
        "c.orchestrate_in_flight = up;".to_string(),
        "c.orchestrate_in_flight = true;\n    c.orchestrate_in_flight_since = None;".to_string(),
        format!("c.orchestrate_in_flight = false;\n    {stamp}"),
        format!("c.orchestrate_in_flight = true;\n    g()?;\n    {stamp}"),
        "S { orchestrate_in_flight: true }".to_string(),
    ] {
        // Two functions: a neighbour must not make up for it.
        let code = site(&bad) + &site(stamp);
        assert_eq!(guard_sites(&code).2.len(), 1, "{bad}");
    }

    let discussed = "/// we set orchestrate_in_flight = true here\nfn f() {}";
    assert_eq!(
        code_only(discussed)
            .matches("orchestrate_in_flight = true")
            .count(),
        0,
        "the matcher counts comments as code"
    );
}

/// ⭐ noetl/server#447 — every skip site must consult the expiry, not the raw flag.
///
/// ⚠ A correct `in_flight_guard_holds` that no skip site calls changes nothing:
/// the execution still wedges, and the unit tests still pass. That is the
/// noetl/ai-meta#343 shape, and it is why this assertion is here rather than
/// only in the unit tests.
#[test]
fn every_skip_site_consults_the_expiry() {
    let code = production_code(EVENTS_RS);

    // The sites that decide "a drive is already in flight, skip this trigger".
    let skips = code
        .matches("record_orchestrate_drive(\"skipped_in_flight\")")
        .count();
    let expiries = code
        .matches("expire_in_flight_guard(&mut cache, execution_id)")
        .count();

    assert!(
        skips > 0,
        "no skip site found — has the guard been restructured?"
    );
    assert_eq!(
        expiries, skips,
        "{skips} site(s) skip on the in-flight guard but only {expiries} check \
         whether it has EXPIRED first. A skip site that reads the raw flag will \
         strand the execution forever exactly as before — the guard has one \
         clear path (on apply) and a drive that is never applied never clears it."
    );

    // The same for a worker that wants to drive by itself.
    let advance = production_code(ADVANCE_RS);
    let begin = fn_named(&advance, "async fn begin(");
    let expiry = begin.find("expire_in_flight_guard(&mut cache, execution_id)");
    let skip = begin.find("if cache.orchestrate_in_flight {");
    assert!(
        expiry.expect("no expiry") < skip.expect("no skip"),
        "a local drive steps aside for a guard that may have expired"
    );
}

/// The expiry must be loud. A guard that silently releases hides the fact that a
/// drive was lost, which is the signal someone needs to find the real cause.
#[test]
fn an_expiry_is_recorded_and_logged() {
    let code = code_only(EVENTS_RS);
    let from = code
        .find("fn expire_in_flight_guard")
        .expect("the expiry fn");
    let body = &code[from..];
    let body = &body[..body.find("\n}").map(|i| i + 2).unwrap_or(body.len())];

    assert!(
        body.contains("record_orchestrate_drive("),
        "expiry must increment a counter — a silent release trades a visible \
         hang for an invisible one:\n{body}"
    );
    assert!(
        body.contains("warn!"),
        "expiry must log at WARN naming the execution; it means a dispatched \
         drive was never applied, which is a real fault even though the \
         execution now recovers:\n{body}"
    );
    assert!(
        body.contains("orchestrate_in_flight = false")
            && body.contains("orchestrate_in_flight_since = None"),
        "expiry must clear BOTH the flag and the clock, or the next drive is \
         born stale:\n{body}"
    );
}
