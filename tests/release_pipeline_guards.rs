//! Release-pipeline guards (noetl/ai-meta#330).
//!
//! Nothing here runs at runtime — these assert facts about the release
//! workflows that no other test could reach. Every failure mode they cover is
//! SILENT: nothing errors, nothing fails a build, and the wrong thing ships.

/// Split release.yml into top-level jobs: a line at exactly 2 spaces of indent
/// ending in `:` starts one. Returns `(job name, body)` pairs.
fn release_jobs() -> Vec<(String, String)> {
    let wf = include_str!("../.github/workflows/release.yml");
    let mut jobs: Vec<(String, String)> = Vec::new();
    let mut name = String::new();
    let mut body = String::new();
    for line in wf.lines() {
        let is_header = line.starts_with("  ")
            && !line.starts_with("   ")
            && line.trim_end().ends_with(':')
            && !line.trim_start().starts_with('#');
        if is_header {
            if !name.is_empty() {
                jobs.push((name.clone(), std::mem::take(&mut body)));
            }
            name = line.trim().trim_end_matches(':').to_string();
        } else if !name.is_empty() {
            body.push_str(line);
            body.push('\n');
        }
    }
    if !name.is_empty() {
        jobs.push((name, body));
    }
    assert!(
        jobs.len() >= 4,
        "job extraction broke — found {} jobs, so these guards are not \
         inspecting what they claim to",
        jobs.len()
    );
    jobs
}

/// The LOGICAL lines of a job with comment lines dropped: shell backslash
/// continuations are joined, so a command split over several physical lines is
/// one entry. Order is preserved (the ordering guard relies on it).
///
/// ⚠ Without the join, `cargo publish -p X \` + `  --allow-dirty` is two lines
/// and a per-line check never sees the flag next to the command.
fn logical_lines(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for raw in body.lines() {
        let l = raw.trim();
        if l.starts_with('#') {
            continue;
        }
        if let Some(head) = l.strip_suffix('\\') {
            cur.push_str(head.trim_end());
            cur.push(' ');
            continue;
        }
        cur.push_str(l);
        out.push(std::mem::take(&mut cur));
    }
    if !cur.trim().is_empty() {
        out.push(cur);
    }
    out
}

/// Split one logical line into shell COMMANDS at top-level `;`, `&&`, `||`,
/// `|` and `&`. Quote-aware (`'...'`, `"..."`) and `${{ ... }}`-aware, so a
/// separator inside an echoed string or a workflow expression does not split;
/// the `&` of a redirection (`2>&1`, `&>`) is not a separator.
fn shell_commands(line: &str) -> Vec<String> {
    let chars: Vec<char> = line.chars().collect();
    let mut out = Vec::new();
    let mut cur = String::new();
    let (mut sq, mut dq, mut expr) = (false, false, false);
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if expr {
            cur.push(c);
            if c == '}' && next == Some('}') {
                cur.push('}');
                i += 1;
                expr = false;
            }
        } else if sq {
            cur.push(c);
            sq = c != '\'';
        } else if dq {
            cur.push(c);
            if c == '\\' {
                if let Some(n) = next {
                    cur.push(n);
                    i += 1;
                }
            } else {
                dq = c != '"';
            }
        } else if c == '$' && next == Some('{') && chars.get(i + 2) == Some(&'{') {
            cur.push_str("${{");
            i += 2;
            expr = true;
        } else if c == '\'' {
            sq = true;
            cur.push(c);
        } else if c == '"' {
            dq = true;
            cur.push(c);
        } else if c == ';'
            || c == '|'
            || (c == '&' && !matches!(cur.chars().last(), Some('>' | '<')) && next != Some('>'))
        {
            if (c == '|' || c == '&') && next == Some(c) {
                i += 1;
            }
            out.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
        i += 1;
    }
    out.push(cur);
    out.into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// A command that only prints: `echo ...` (optionally behind a YAML `run:` /
/// `- run:` key) with no command substitution that could run something and no
/// redirection (`echo x >> "$GITHUB_OUTPUT"` writes step outputs: code).
fn is_pure_echo(cmd: &str) -> bool {
    let c = cmd.trim_start_matches("- ").trim_start();
    let c = c.strip_prefix("run:").unwrap_or(c).trim_start();
    (c == "echo" || c.starts_with("echo "))
        && !c.contains("$(")
        && !c.contains('`')
        && !c.contains('>')
}

/// The logical lines of a job that are CODE: comments dropped, and pure `echo`
/// commands removed from each line (the remaining commands are re-joined with
/// `; `; a line that was only echoes disappears).
///
/// ⚠ The tag-authoritative comment in `verify-version` literally contains the
/// words "cargo publish", and publish-crate's skip step `echo`es "...forbid
/// cargo publish". Matching prose classified those jobs as publishers.
/// Comments and log lines are not code — this repo has paid for that lesson
/// more than once. But ONLY the echo is prose: `echo x && cargo publish` still
/// publishes (r3), so whole lines are never dropped for starting with echo.
fn code_lines(body: &str) -> Vec<String> {
    logical_lines(body)
        .into_iter()
        .filter_map(|l| {
            let kept: Vec<String> = shell_commands(&l)
                .into_iter()
                .filter(|c| !is_pure_echo(c))
                .collect();
            (!kept.is_empty()).then(|| kept.join("; "))
        })
        .collect()
}

/// Every `cargo publish` occurrence in one code line, each as the text from
/// `cargo publish` to the end of its shell command (or the next occurrence).
fn publishes_in(line: &str) -> Vec<String> {
    shell_commands(line)
        .into_iter()
        .flat_map(|cmd| {
            let starts: Vec<usize> = cmd.match_indices("cargo publish").map(|(i, _)| i).collect();
            starts
                .iter()
                .enumerate()
                .map(|(k, &s)| {
                    let end = starts.get(k + 1).copied().unwrap_or(cmd.len());
                    cmd[s..end].trim().to_string()
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Every `cargo publish` invocation in a job's code (all of them, including
/// several on one line).
fn cargo_publishes(body: &str) -> Vec<String> {
    code_lines(body)
        .iter()
        .flat_map(|l| publishes_in(l))
        .collect()
}

/// Every operation in a job that builds or publishes a SERVER artifact, as
/// `(logical line index, line)`. `members` are the independently versioned
/// workspace members, whose publishes are not server artifacts.
fn server_build_ops(body: &str, members: &[&str]) -> Vec<(usize, String)> {
    code_lines(body)
        .into_iter()
        .enumerate()
        .filter(|(_, l)| {
            let publishes_server = publishes_in(l)
                .iter()
                .any(|inv| published_package(inv).is_none_or(|p| !members.contains(&p.as_str())));
            publishes_server
                || l.contains("docker/build-push-action")
                // `gcloud builds submit --no-source` uploads no tree and compiles
                // nothing (publish-ar copies the already-stamped GHCR image), so
                // there is nothing for it to stamp. Checked per (joined) command.
                || (l.contains("gcloud builds submit") && !l.contains("--no-source"))
        })
        .collect()
}

/// For one job: every server build/publish op that is NOT preceded by a
/// `ci/stamp-version.sh` run. Empty means the job is correctly stamped (or
/// builds nothing).
fn unstamped_server_ops(body: &str, members: &[&str]) -> Vec<String> {
    let stamp_at = code_lines(body)
        .iter()
        .position(|l| l.contains("ci/stamp-version.sh"));
    server_build_ops(body, members)
        .into_iter()
        .filter(|(i, _)| stamp_at.is_none_or(|s| s > *i))
        .map(|(_, l)| l)
        .collect()
}

/// For one job: every logical code line (comments dropped, `echo` lines KEPT,
/// `env:` values included) that carries `--allow-dirty`. Scanning the whole job
/// rather than just the `cargo publish` text also catches the flag smuggled in
/// through a variable or chained after an `echo`.
fn allow_dirty_lines(body: &str) -> Vec<String> {
    logical_lines(body)
        .into_iter()
        .filter(|l| l.contains("--allow-dirty"))
        .collect()
}

/// The `[workspace].members` array of a Cargo manifest — a minimal section
/// parser (the `toml` crate is not a dependency here). Handles single- and
/// multi-line arrays and `#` comments; ignores `members` keys in other tables.
fn workspace_members(manifest: &str) -> Vec<String> {
    let mut in_workspace = false;
    let mut collecting = false;
    let mut buf = String::new();
    for raw in manifest.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if !collecting && line.starts_with('[') {
            in_workspace = line == "[workspace]";
            continue;
        }
        if !in_workspace {
            continue;
        }
        if collecting {
            buf.push_str(line);
        } else if let Some(v) = line
            .strip_prefix("members")
            .and_then(|r| r.trim_start().strip_prefix('='))
        {
            collecting = true;
            buf.push_str(v);
        }
        if collecting && buf.contains(']') {
            break;
        }
    }
    assert!(
        collecting && buf.contains(']'),
        "no `members = [...]` array found under [workspace]"
    );
    let inner = buf.trim().trim_start_matches('[');
    let inner = &inner[..inner.find(']').unwrap_or(inner.len())];
    inner
        .split(',')
        .map(|m| m.trim().trim_matches('"').to_string())
        .filter(|m| !m.is_empty())
        .collect()
}

/// The package a `cargo publish` invocation targets (`-p X`, `--package X`,
/// `--package=X`); `None` means the root package (noetl-server).
fn published_package(invocation: &str) -> Option<String> {
    let mut toks = invocation
        .split(|c: char| c.is_whitespace() || c == '"' || c == ')')
        .filter(|t| !t.is_empty());
    while let Some(t) = toks.next() {
        if t == "-p" || t == "--package" {
            return toks.next().map(str::to_string);
        }
        if let Some(p) = t.strip_prefix("--package=") {
            return Some(p.to_string());
        }
    }
    None
}

/// Workspace members that carry their OWN literal `version = "..."` and are
/// therefore released independently of the server tag. Stamping the root
/// manifest says nothing about them.
fn independently_versioned_members() -> Vec<&'static str> {
    // (package name, member dir, its Cargo.toml). Keep in step with the root
    // manifest's [workspace] members.
    let members = [(
        "noetl-orchestrate-core",
        "orchestrate-core",
        include_str!("../orchestrate-core/Cargo.toml"),
    )];
    let workspace = workspace_members(include_str!("../Cargo.toml"));
    members
        .into_iter()
        .filter(|(name, dir, manifest)| {
            // ⚠ A manifest-wide substring search for `"orchestrate-core"` is
            // satisfied by the `path = "orchestrate-core"` dependency alone.
            assert!(
                workspace.iter().any(|m| m == dir),
                "`{dir}` is no longer a workspace member in the root Cargo.toml \
                 — update independently_versioned_members()"
            );
            assert!(
                manifest.contains(&format!("name = \"{name}\"")),
                "{dir}/Cargo.toml does not declare package `{name}`"
            );
            manifest
                .lines()
                .any(|l| l.starts_with("version = \"") && !l.contains("workspace"))
        })
        .map(|(name, _, _)| name)
        .collect()
}

#[test]
fn workspace_members_parser_fixtures() {
    let single = "[package]\nname = \"x\"\n\n[workspace]\nmembers = [\"orchestrate-core\"]\nexclude = [\"p\"]\n";
    assert_eq!(workspace_members(single), ["orchestrate-core"]);

    let multi = "\
[workspace]
# members of the build
members = [
    \"a\",  # first
    \"orchestrate-core\",
]
";
    assert_eq!(workspace_members(multi), ["a", "orchestrate-core"]);

    // The r2 false positive: removed from members, still a path dependency.
    let dep_only = "\
[workspace]
members = []

[dependencies]
noetl-orchestrate-core = { version = \"0.2.0\", path = \"orchestrate-core\" }
";
    assert!(workspace_members(dep_only).is_empty());

    // `members` under another table is not the workspace's.
    let other_table = "\
[package.metadata.thing]
members = [\"orchestrate-core\"]

[workspace]
members = [\"b\"]
";
    assert_eq!(workspace_members(other_table), ["b"]);

    // And the real manifest.
    assert!(
        workspace_members(include_str!("../Cargo.toml")).contains(&"orchestrate-core".to_string())
    );
}

/// ⚠⚠ **Every job that builds or publishes a SERVER artifact MUST stamp the
/// version first.**
///
/// The release bot no longer pushes a version bump to `main` — a required
/// status check rejects that push, because the commit is `[skip ci]` so the
/// check never runs on it and stays "expected" forever (GH006). The tag is
/// authoritative now, and the checked-out tree carries a stale floor in
/// `Cargo.toml`.
///
/// `CARGO_PKG_VERSION` is compiled into the binary and is what `cargo publish`
/// uploads. A job that skips the stamp still compiles, still publishes, still
/// deploys, still passes every health check — and carries the PREVIOUS version.
/// There is no failure to notice, which is why this is a guard and not a
/// comment.
///
/// This is package-aware: a job whose only artifact is an independently
/// versioned workspace member is not a server artifact and is covered by
/// `member_only_publish_jobs_publish_from_a_clean_tree` instead.
#[test]
fn every_server_artifact_job_stamps_the_version() {
    let members = independently_versioned_members();

    let builders: Vec<(String, String)> = release_jobs()
        .into_iter()
        .filter(|(_, b)| !server_build_ops(b, &members).is_empty())
        .collect();
    let names: Vec<&str> = builders.iter().map(|(j, _)| j.as_str()).collect();
    for expected in ["publish-image", "publish-ar-cloudbuild"] {
        assert!(
            names.contains(&expected),
            "the server-artifact detector no longer sees `{expected}` (found \
             {names:?}) — it is not inspecting what it claims to"
        );
    }

    for (job, b) in &builders {
        // ⚠ ORDER, not presence: a stamp that runs after the build ships the
        // stale floor just the same.
        let unstamped = unstamped_server_ops(b, &members);
        assert!(
            unstamped.is_empty(),
            "release.yml job `{job}` builds or publishes a server artifact \
             without running ci/stamp-version.sh FIRST: {unstamped:?}. The \
             artifact would ship carrying the version in the committed \
             Cargo.toml floor, which is stale by design since the bot stopped \
             pushing to main."
        );
    }
}

#[test]
fn stamp_ordering_guard_fixtures() {
    let members = ["noetl-orchestrate-core"];
    let stamped = "\
    steps:
      - uses: actions/checkout@v4
      - run: ./ci/stamp-version.sh \"1.2.3\"
      - uses: docker/build-push-action@v5
";
    assert!(unstamped_server_ops(stamped, &members).is_empty());

    let late = "\
    steps:
      - uses: actions/checkout@v4
      - uses: docker/build-push-action@v5
      - run: ./ci/stamp-version.sh \"1.2.3\"
";
    assert_eq!(unstamped_server_ops(late, &members).len(), 1);

    // Stamp between two builds: the first one is unstamped.
    let between = "\
        run: |
          gcloud builds submit \\
            --config=cloudbuild.yaml \\
            .
          ./ci/stamp-version.sh \"$VERSION\"
          cargo publish
";
    let bad = unstamped_server_ops(between, &members);
    assert_eq!(bad.len(), 1, "{bad:?}");
    assert!(bad[0].starts_with("gcloud builds submit"));

    // --no-source is judged on the joined command, and a member-only publish
    // is not a server artifact.
    let neither = "\
        run: |
          gcloud builds submit --no-source \\
            --config=cloudbuild-copy.yaml
          cargo publish -p noetl-orchestrate-core
";
    assert!(server_build_ops(neither, &members).is_empty());

    // A commented-out stamp does not count.
    let commented = "\
      # - run: ./ci/stamp-version.sh \"1.2.3\"
      - uses: docker/build-push-action@v5
";
    assert_eq!(unstamped_server_ops(commented, &members).len(), 1);
}

/// ⚠ No `cargo publish` in release.yml may bypass cargo's dirty-tree check.
///
/// `--allow-dirty` publishes whatever the runner's tree happens to contain,
/// irreversibly (crates.io versions cannot be overwritten), and records
/// `"dirty": true` in the package's `.cargo_vcs_info.json`. It was added once
/// to paper over a root-manifest stamp in a job that never publishes the root
/// crate (release-server run 47470920507, v3.166.0); the fix is to publish
/// from a clean tree, not to switch the check off.
#[test]
fn no_cargo_publish_uses_allow_dirty() {
    let mut seen = 0;
    for (job, b) in release_jobs() {
        seen += cargo_publishes(&b).len();
        let dirty = allow_dirty_lines(&b);
        assert!(
            dirty.is_empty(),
            "release.yml job `{job}` carries --allow-dirty: {dirty:?}. Publish \
             from a clean checkout instead of disabling cargo's dirty-tree check."
        );
    }
    assert!(
        seen > 0,
        "found no `cargo publish` in release.yml — this guard is vacuously green"
    );
}

#[test]
fn allow_dirty_guard_fixtures() {
    // The r2 bypass: the flag on a continuation line.
    let continued = "\
        run: |
          cargo publish -p noetl-orchestrate-core \\
            --allow-dirty
";
    let pubs = cargo_publishes(continued);
    assert_eq!(pubs.len(), 1);
    assert!(pubs[0].contains("--allow-dirty"), "{pubs:?}");
    assert_eq!(allow_dirty_lines(continued).len(), 1);

    // Through a variable / env value, and chained after an echo.
    let via_var = "\
        env:
          PUBLISH_FLAGS: --allow-dirty
        run: |
          cargo publish -p noetl-orchestrate-core $PUBLISH_FLAGS
";
    assert_eq!(allow_dirty_lines(via_var).len(), 1);
    let after_echo = "\
        run: echo publishing && cargo publish -p noetl-orchestrate-core --allow-dirty
";
    assert_eq!(allow_dirty_lines(after_echo).len(), 1);

    // Comments explaining why the flag is NOT used are not code.
    let commented = "\
      # Publish from a clean checkout instead of reaching for --allow-dirty.
      - run: cargo publish -p noetl-orchestrate-core
";
    assert!(allow_dirty_lines(commented).is_empty());
}

#[test]
fn publish_detection_fixtures() {
    // The r3 bypass: a publish chained after an echo was dropped with the echo.
    for chained in [
        "run: echo publishing && cargo publish\n",
        "run: echo publishing; cargo publish\n",
        "- run: echo \"a; b\" || cargo publish\n",
        "        run: |\n          echo start && \\\n            cargo publish\n",
    ] {
        let pubs = cargo_publishes(chained);
        assert_eq!(pubs, ["cargo publish"], "{chained:?}");
        assert_eq!(published_package(&pubs[0]), None);
    }

    // Several publishes on one line, and two in one command: every one counts.
    let multi = "run: cargo publish -p noetl-orchestrate-core && cargo publish\n";
    let pubs = cargo_publishes(multi);
    assert_eq!(pubs.len(), 2, "{pubs:?}");
    assert_eq!(
        published_package(&pubs[0]).as_deref(),
        Some("noetl-orchestrate-core")
    );
    assert_eq!(published_package(&pubs[1]), None);
    let members = ["noetl-orchestrate-core"];
    assert_eq!(
        server_build_ops(multi, &members).len(),
        1,
        "the root publish after a member publish must be seen as a server artifact"
    );
    let two_in_one = "run: xargs cargo publish -p noetl-orchestrate-core cargo publish\n";
    assert_eq!(cargo_publishes(two_in_one).len(), 2);

    // Prose stays prose: a quoted separator does not make the rest code, a
    // pure echo mentioning "cargo publish" is not a publish, and the real
    // publish inside $(...) and next to 2>&1 is found once.
    let prose = "run: echo \"skipping (0 reverse deps; git-only deps forbid cargo publish).\"\n";
    assert!(cargo_publishes(prose).is_empty());
    assert!(code_lines(prose).is_empty());
    let subst = "OUTPUT=\"$(cargo publish -p noetl-orchestrate-core 2>&1)\" || {\n";
    assert_eq!(cargo_publishes(subst).len(), 1);
    let echo_subst = "echo \"$(cargo publish)\"\n";
    assert_eq!(
        cargo_publishes(echo_subst).len(),
        1,
        "echo $(...) runs code"
    );

    // Workflow expressions are not split on their && / ||.
    let gate = "if: ${{ steps.token.outputs.has_token == 'true' && steps.core.outputs.published != 'true' }}\n";
    assert_eq!(code_lines(gate), [gate.trim()]);
}

/// ⚠ The GitHub Release must wait for the noetl-orchestrate-core publish.
///
/// Before, `github-release` depended only on the image jobs, so a failed core
/// upload still produced the image + GitHub Release with the crate missing
/// (the v3.166.0 partial release).
///
/// ⚠ And publish-crate must only SUCCEED when the exact core version is on
/// crates.io. r2 let a missing CRATES_IO_TOKEN skip the publish step and still
/// pass, so a token-less (or mis-configured) release shipped without the crate
/// — the very failure the gate exists for. Now: look the version up, skip when
/// present, publish when absent with a token, FAIL when absent without one.
#[test]
fn github_release_waits_for_the_core_publish() {
    let jobs = release_jobs();
    let job = |n: &str| {
        jobs.iter()
            .find(|(j, _)| j == n)
            .map(|(_, b)| b.clone())
            .unwrap_or_else(|| panic!("release.yml has no `{n}` job"))
    };
    // Job-level keys sit at exactly 4 spaces of indent.
    let key = |body: &str, k: &str| -> Option<String> {
        body.lines()
            .find(|l| l.starts_with(&format!("    {k}:")) && !l.starts_with("     "))
            .map(|l| l.trim().to_string())
    };

    let rel = job("github-release");
    let needs = key(&rel, "needs").expect("github-release has no inline `needs:`");
    assert!(
        needs.contains("publish-crate"),
        "github-release must need publish-crate: `{needs}`"
    );
    let cond = key(&rel, "if").expect("github-release has no `if:`");
    assert!(
        cond.contains("needs.publish-crate.result == 'success'"),
        "github-release must require publish-crate to SUCCEED (it runs under \
         always(), so `needs` alone does not gate it): `{cond}`"
    );

    // The release body names the crate this workflow actually publishes.
    let body = rel
        .split("body:")
        .nth(1)
        .expect("github-release has no body");
    assert!(
        body.contains("noetl-orchestrate-core ${{ needs.publish-crate.outputs.core_version }}"),
        "the release body must name noetl-orchestrate-core and its version"
    );
    assert!(
        !body.contains("`noetl-server`"),
        "the release body advertises the noetl-server crate, which is never published"
    );

    let pc = job("publish-crate");
    assert!(
        key(&pc, "if").is_none(),
        "publish-crate gained a job-level `if:`. A SKIPPED job blocks the \
         release (which requires success) without saying why."
    );
    assert!(
        key(&pc, "outputs").is_some()
            && pc.contains("core_version: ${{ steps.core.outputs.version }}"),
        "publish-crate must export core_version for the release body"
    );
    let steps: Vec<&str> = pc.split("\n      - ").collect();
    let step_if = |s: &str| {
        s.lines()
            .map(str::trim)
            .find(|l| l.starts_with("if:"))
            .map(str::to_string)
    };
    // The step's own `id:` line, not a comment that mentions it.
    let has_id = |s: &str, id: &str| s.lines().any(|l| l.trim() == format!("id: {id}"));

    // 1. The lookup: exact version from orchestrate-core/Cargo.toml against the
    //    public sparse index, not gated on the token (it must always run).
    let lookup = steps
        .iter()
        .find(|s| has_id(s, "core"))
        .expect("publish-crate has no `id: core` version-lookup step");
    let lookup_code = code_lines(lookup).join("\n");
    for needle in [
        "orchestrate-core/Cargo.toml",
        "https://index.crates.io/no/et/noetl-orchestrate-core",
        "published=",
        "version=",
    ] {
        assert!(
            lookup_code.contains(needle),
            "the core lookup step lost `{needle}`"
        );
    }
    assert!(
        step_if(lookup).is_none(),
        "the core lookup step must always run"
    );

    // 2. Every publish is gated on the token AND on the version being absent,
    //    and any publish failure re-checks the exact version on the index
    //    instead of trusting the error text.
    let publish_steps: Vec<&&str> = steps
        .iter()
        .filter(|s| !cargo_publishes(s).is_empty())
        .collect();
    assert!(
        !publish_steps.is_empty(),
        "publish-crate no longer publishes"
    );
    for s in &publish_steps {
        let cond = step_if(s).unwrap_or_default();
        assert!(
            cond.contains("steps.token.outputs.has_token == 'true'")
                && cond.contains("steps.core.outputs.published != 'true'"),
            "a publish-crate step runs cargo publish without the token + \
             not-yet-published gate: `{cond}`"
        );
        let code = code_lines(s).join("\n");
        assert!(
            !code.contains("already exists"),
            "the publish step trusts cargo's error text again; re-check the index"
        );
        assert!(
            code.contains("https://index.crates.io/no/et/noetl-orchestrate-core")
                && code.contains("grep -Fxq \"${VER}\"")
                && s.contains("VER: ${{ steps.core.outputs.version }}"),
            "after a failed cargo publish the step must re-query the sparse \
             index for the exact core version"
        );
        // ...and nothing exits 0 on the failure path before the index match:
        // the only `exit 0`s are the successful publish itself and the branch
        // that found the exact version. The step ends in `exit 1`.
        let raw: Vec<&str> = s
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .collect();
        let matched = raw
            .iter()
            .position(|l| l.contains("grep -Fxq \"${VER}\""))
            .unwrap_or(usize::MAX);
        for (i, l) in raw.iter().enumerate() {
            if l.contains("exit 0") {
                assert!(
                    (l.starts_with("if cargo publish ") && l.ends_with("then exit 0; fi"))
                        || i > matched,
                    "the publish step can exit 0 after a failed cargo publish \
                     without the index re-check: `{l}`"
                );
            }
        }
        assert_eq!(
            raw.last().copied(),
            Some("exit 1"),
            "the publish step must end in `exit 1` (version not found after a failed publish)"
        );
    }

    // 3. The crates.io token is step-scoped: never in a job- or workflow-level
    //    env, and read only by the boolean `id: token` step and the publish
    //    step(s). The `id: token` step runs no action and prints nothing.
    for (j, b) in &jobs {
        let job_env = b
            .split("\n    steps:")
            .next()
            .unwrap_or_default()
            .contains("secrets.CRATES_IO_TOKEN");
        assert!(
            !job_env,
            "job `{j}` exposes secrets.CRATES_IO_TOKEN job-wide; scope it to the publish step"
        );
        if j != "publish-crate" {
            assert!(
                !b.contains("secrets.CRATES_IO_TOKEN"),
                "job `{j}` reads secrets.CRATES_IO_TOKEN"
            );
        }
    }
    assert!(
        !include_str!("../.github/workflows/release.yml")
            .split("\njobs:")
            .next()
            .unwrap_or_default()
            .contains("CRATES_IO_TOKEN"),
        "CRATES_IO_TOKEN is set at workflow level"
    );
    let token_step = steps
        .iter()
        .find(|s| has_id(s, "token"))
        .expect("publish-crate has no `id: token` has-token step");
    assert!(
        step_if(token_step).is_none() && !token_step.contains("uses:"),
        "the has-token step must always run and must not run an action"
    );
    // Raw (non-comment) lines: code_lines() drops pure echos, which is exactly
    // what writes the output and what could leak the token.
    let token_lines: Vec<&str> = token_step
        .lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#'))
        .collect();
    for want in [
        "echo \"has_token=true\" >> \"${GITHUB_OUTPUT}\"",
        "echo \"has_token=false\" >> \"${GITHUB_OUTPUT}\"",
    ] {
        assert!(
            token_lines.contains(&want),
            "the has-token step must write has_token=true/false (`{want}`)"
        );
    }
    assert!(
        !token_lines.iter().any(|l| l.contains("CRATES_IO_TOKEN")
            && !l.contains("[[ -n \"${CRATES_IO_TOKEN:-}\" ]]")
            && !l.starts_with("CRATES_IO_TOKEN: ${{ secrets.CRATES_IO_TOKEN }}")
            && !l.starts_with("- name:")
            && !l.starts_with("name:")),
        "the has-token step may only test the token for emptiness, never print or reuse it"
    );
    for s in &steps {
        if s.contains("secrets.CRATES_IO_TOKEN") {
            assert!(
                has_id(s, "token") || !cargo_publishes(s).is_empty(),
                "a publish-crate step that neither checks for nor publishes with \
                 the token reads secrets.CRATES_IO_TOKEN:\n{s}"
            );
        }
        assert!(
            !s.contains("env.CRATES_IO_TOKEN"),
            "a publish-crate step still reads a job-level env.CRATES_IO_TOKEN"
        );
    }

    // 4. No token and the version absent => the job FAILS.
    let fails = steps.iter().any(|s| {
        let cond = step_if(s).unwrap_or_default();
        cond.contains("steps.token.outputs.has_token != 'true'")
            && cond.contains("steps.core.outputs.published != 'true'")
            && code_lines(s)
                .iter()
                .any(|l| l.split("; ").any(|c| c == "exit 1"))
    });
    assert!(
        fails,
        "publish-crate must FAIL when the core version is not on crates.io and \
         CRATES_IO_TOKEN is unset — otherwise the release ships without the crate"
    );
    // ...and nothing merely skips on a missing token any more.
    assert!(
        !steps.iter().any(|s| step_if(s).is_some_and(|c| {
            c.contains("has_token") && !c.contains("steps.core.outputs.published != 'true'")
        })),
        "a token-only skip step is back in publish-crate"
    );
}

/// ⚠ A job that only publishes independently versioned workspace members must
/// NOT stamp the root manifest.
///
/// `ci/stamp-version.sh` rewrites the ROOT Cargo.toml/Cargo.lock (the server
/// version). That stamp is irrelevant to `noetl-orchestrate-core`, which has
/// its own version, but it dirties the workspace — and cargo's dirty-tree check
/// is workspace-wide, so the publish fails (release-server run 47470920507:
/// 0.2.0 never reached crates.io). Such a job publishes from the clean
/// checkout.
#[test]
fn member_only_publish_jobs_publish_from_a_clean_tree() {
    let members = independently_versioned_members();
    assert!(
        members.contains(&"noetl-orchestrate-core"),
        "noetl-orchestrate-core no longer carries its own version — revisit \
         whether publish-crate should stamp"
    );

    let mut member_only_jobs = Vec::new();
    for (job, b) in release_jobs() {
        let pubs = cargo_publishes(&b);
        let only_members = !pubs.is_empty()
            && pubs
                .iter()
                .all(|inv| published_package(inv).is_some_and(|p| members.contains(&p.as_str())));
        if only_members {
            assert!(
                !code_lines(&b).join("\n").contains("ci/stamp-version.sh"),
                "release.yml job `{job}` publishes only independently versioned \
                 workspace members but runs ci/stamp-version.sh. The root stamp \
                 dirties the workspace and cargo publish refuses it; publish \
                 from the clean checkout."
            );
            member_only_jobs.push(job);
        }
    }

    // The core must actually be published by such a job — otherwise this guard
    // is vacuously green.
    assert!(
        member_only_jobs.iter().any(|j| j == "publish-crate"),
        "expected `publish-crate` to be a member-only publish job (it publishes \
         noetl-orchestrate-core and nothing else); found {member_only_jobs:?}"
    );
}

/// ⚠ The release must not reintroduce a push to `main`.
///
/// `@semantic-release/git` is the plugin that committed the version bump and
/// pushed it. Re-adding it re-breaks the release the moment a required status
/// check is on `main` — which is the whole reason this shape exists.
#[test]
fn semantic_release_does_not_push_to_main() {
    let rc = include_str!("../.releaserc.json");
    // ⚠ Match the QUOTED name. `@semantic-release/git` is a prefix of
    // `@semantic-release/github`, which is still in use — a plain `contains`
    // reports the plugin as present when it is not.
    assert!(
        !rc.contains("\"@semantic-release/git\""),
        "@semantic-release/git is back in .releaserc.json. It pushes the \
         version bump to `main`, which a required status check rejects \
         (GH006) — the commit is [skip ci], so the check never runs on it and \
         stays `expected` forever."
    );
}
