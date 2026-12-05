//! Release-pipeline guards (noetl/ai-meta#330).
//!
//! Nothing here runs at runtime — these assert facts about the release
//! workflows that no other test could reach. Every failure mode they cover is
//! SILENT: nothing errors, nothing fails a build, and the wrong thing ships.

/// Split release.yml into top-level jobs (see `jobs_of`).
fn release_jobs() -> Vec<(String, String)> {
    let jobs = jobs_of(include_str!("../.github/workflows/release.yml"));
    assert!(
        jobs.len() >= 4,
        "job extraction broke — found {} jobs, so these guards are not \
         inspecting what they claim to",
        jobs.len()
    );
    jobs
}

/// Split a workflow into top-level jobs: after the `jobs:` line, a line at
/// exactly 2 spaces of indent ending in `:` starts one. Returns `(job name,
/// body)` pairs.
fn jobs_of(wf: &str) -> Vec<(String, String)> {
    let mut jobs: Vec<(String, String)> = Vec::new();
    let mut name = String::new();
    let mut body = String::new();
    let mut in_jobs = false;
    for line in wf.lines() {
        if !in_jobs {
            in_jobs = line.trim_end() == "jobs:";
            continue;
        }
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

/// The steps of a workflow job (or file): split at `      - ` (6-space step
/// items). The first chunk is whatever precedes the first step.
fn steps_of(body: &str) -> Vec<&str> {
    body.split("\n      - ").collect()
}

/// A step's own `if:` line, if any.
fn step_if(step: &str) -> Option<String> {
    step.lines()
        .map(str::trim)
        .find(|l| l.starts_with("if:"))
        .map(str::to_string)
}

/// The step's own `id:` line, not a comment that mentions it.
fn has_id(step: &str, id: &str) -> bool {
    step.lines().any(|l| l.trim() == format!("id: {id}"))
}

/// How BOTH index reads in publish-crate turn the sparse-index file into a
/// state: "live", "yanked" or "" (version not published).
const YANKED_STATE: &str = r#"jq -r --arg v "${VER}" 'select(.vers == $v) | if .yanked then "yanked" else "live" end' "${INDEX}""#;

/// For one step that reads the crates.io sparse index: what is wrong with its
/// handling of a YANKED matching version (empty = it fails hard, before any
/// "it is published" decision). Steps that do not read the index pass.
///
/// ⚠ r5: `jq -r '.vers' | grep -Fxq` accepted a yanked version as published,
/// so the release succeeded advertising a crate new CLI builds cannot resolve,
/// and which can never be re-uploaded.
fn index_read_violations(step: &str) -> Vec<String> {
    let lines = logical_lines(step);
    if !lines.iter().any(|l| l.contains("https://index.crates.io/")) {
        return Vec::new();
    }
    let mut v = Vec::new();
    if lines.iter().any(|l| l.contains("'.vers'")) {
        v.push("reads `.vers` alone, blind to `yanked`".to_string());
    }
    if !lines.iter().any(|l| l.contains(YANKED_STATE)) {
        v.push(format!(
            "does not compute the live/yanked state with `{YANKED_STATE}`"
        ));
    }
    match lines
        .iter()
        .position(|l| l == r#"if [[ "${STATE}" == "yanked" ]]; then"#)
    {
        None => v.push("has no `yanked` branch".to_string()),
        Some(i) => {
            let branch: Vec<&String> = lines[i + 1..].iter().take_while(|l| *l != "fi").collect();
            if !branch.iter().any(|l| *l == "exit 1") || branch.iter().any(|l| l.contains("exit 0"))
            {
                v.push(format!("the yanked branch does not fail: {branch:?}"));
            }
            let live = lines
                .iter()
                .position(|l| l.contains(r#"[[ "${STATE}" == "live" ]]"#));
            if live.is_none_or(|l| l < i) {
                v.push(
                    "the live/published decision is missing or precedes the yanked check"
                        .to_string(),
                );
            }
        }
    }
    v
}

/// What is wrong with the `if:` / `needs:` of `github-release` (empty = it
/// requires publish-crate to succeed, and the image + manifest jobs to succeed,
/// or to be skipped ONLY when there is no image artifact).
fn release_gate_violations(needs: &str, cond: &str) -> Vec<String> {
    let mut v = Vec::new();
    for j in ["publish-crate", "publish-image", "publish-manifest"] {
        if !needs.contains(j) {
            v.push(format!("`needs` lacks {j}"));
        }
    }
    if !cond.contains("needs.publish-crate.result == 'success'") {
        v.push("publish-crate is not required to succeed".to_string());
    }
    // ⚠ r5: publish-manifest was in `needs` but never in the `if:`, and under
    // always() `needs` gates nothing — a failed `imagetools create` (no
    // unsuffixed image tag) still produced a release advertising that tag.
    // ⚠ #616 r1: a bare `|| result == 'skipped'` accepts ANY skip; a future
    // condition that skips the manifest by mistake would pass. Skipped is only
    // legitimate when there is no Dockerfile.
    // ⚠ #616 r2: and "no Dockerfile" must be proven affirmatively
    // (`== 'false'`). `!= 'true'` also holds for an empty/missing output, so a
    // dropped output mapping would skip both image jobs and still release.
    for j in ["publish-image", "publish-manifest"] {
        let want = format!(
            "(needs.{j}.result == 'success' || (needs.{j}.result == 'skipped' && needs.verify-version.outputs.has_dockerfile == 'false'))"
        );
        if !cond.contains(&want) {
            v.push(format!("the `if:` lacks `{want}`"));
        }
    }
    v
}

/// The `github-release` body line that advertises the image: present only
/// when there is an image artifact. Returns what is wrong (empty = OK).
const IMAGE_LINE: &str = "${{ needs.verify-version.outputs.has_dockerfile == 'true' && format('- image: `ghcr.io/noetl/server:{0}`', needs.verify-version.outputs.version) || '' }}";

fn release_body_violations(body: &str) -> Vec<String> {
    let mut v = Vec::new();
    let image_lines: Vec<&str> = body
        .lines()
        .map(str::trim)
        .filter(|l| l.contains("ghcr.io/noetl/server"))
        .collect();
    if image_lines != [IMAGE_LINE] {
        v.push(format!(
            "the image must be advertised exactly once, conditionally (`{IMAGE_LINE}`); found {image_lines:?}"
        ));
    }
    v
}

/// The publish-crate step taken when the core version is already on crates.io
/// (`if: steps.core.outputs.published == 'true'`). Empty = every such step runs
/// ci/verify-published-core.sh on the exact looked-up version, so the upload is
/// only skipped when the published content matches this checkout.
fn published_skip_violations(steps: &[&str]) -> Vec<String> {
    let gated: Vec<&&str> = steps
        .iter()
        .filter(|s| {
            step_if(s).is_some_and(|c| c.contains("steps.core.outputs.published == 'true'"))
        })
        .collect();
    if gated.is_empty() {
        return vec!["no step handles `published == 'true'`".to_string()];
    }
    let mut v = Vec::new();
    for s in gated {
        let code = code_lines(s);
        if !code
            .iter()
            .any(|l| l == r#"run: bash ci/verify-published-core.sh "${VER}""#)
            || !s.contains("VER: ${{ steps.core.outputs.version }}")
        {
            v.push(format!(
                "the already-published step does not verify the published content: {code:?}"
            ));
        }
        // (`|| true` and friends split the line into several commands, so the
        // exact-line match above already rejects them.)
        if s.lines()
            .any(|l| l.trim().starts_with("continue-on-error:"))
        {
            v.push("the content check is continue-on-error".to_string());
        }
    }
    v
}

/// The source-vs-version guard (ci/check-core-version.sh): where `body` runs
/// it. Empty = a step runs it, ungated, after a full-history checkout, and
/// (with `before_id`) before the step with that `id:`.
fn core_check_violations(body: &str, before_id: Option<&str>) -> Vec<String> {
    let steps = steps_of(body);
    let Some(at) = steps.iter().position(|s| {
        code_lines(s)
            .iter()
            .any(|l| l.contains("ci/check-core-version.sh"))
    }) else {
        return vec!["no step runs ci/check-core-version.sh".to_string()];
    };
    let mut v = Vec::new();
    if let Some(c) = step_if(steps[at]) {
        v.push(format!("the check is gated: `{c}`"));
    }
    let checkout = steps.iter().position(|s| {
        s.lines()
            .any(|l| l.trim().starts_with("uses: actions/checkout@"))
    });
    match checkout {
        Some(c) if c < at && steps[c].lines().any(|l| l.trim() == "fetch-depth: 0") => {}
        _ => v.push(
            "no `fetch-depth: 0` checkout before the check (no tags => it cannot run)".to_string(),
        ),
    }
    if let Some(id) = before_id {
        match steps.iter().position(|s| has_id(s, id)) {
            Some(p) if p > at => {}
            Some(_) => v.push(format!("the check runs after `id: {id}`")),
            None => v.push(format!("no `id: {id}` step")),
        }
    }
    v
}

/// The has-token step may contain exactly these lines (comments and a plain
/// `name:` aside). An exact-line allowlist, not a substring one: r5 showed a
/// line carrying the approved emptiness test could also echo the token.
fn token_step_violations(step: &str) -> Vec<String> {
    const ALLOWED: [&str; 9] = [
        "id: token",
        "env:",
        "CRATES_IO_TOKEN: ${{ secrets.CRATES_IO_TOKEN }}",
        "run: |",
        r#"if [[ -n "${CRATES_IO_TOKEN:-}" ]]; then"#,
        r#"echo "has_token=true" >> "${GITHUB_OUTPUT}""#,
        "else",
        r#"echo "has_token=false" >> "${GITHUB_OUTPUT}""#,
        "fi",
    ];
    step.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter(|l| {
            let n = l.strip_prefix("- ").unwrap_or(l);
            let plain_name = n.starts_with("name:") && !n.contains('$');
            !plain_name && !ALLOWED.contains(l)
        })
        .map(str::to_string)
        .collect()
}

#[test]
fn index_read_yanked_fixtures() {
    // The r5 lookup: yanked versions counted as published.
    let r5 = r#"
        run: |
          CODE="$(curl -sS -o "${INDEX}" -w '%{http_code}' \
            https://index.crates.io/no/et/noetl-orchestrate-core || true)"
          case "${CODE}" in
            200) if jq -r '.vers' "${INDEX}" | grep -Fxq "${VER}"; then PUBLISHED=true; else PUBLISHED=false; fi ;;
          esac
"#;
    assert!(
        index_read_violations(r5).len() >= 2,
        "{:?}",
        index_read_violations(r5)
    );

    let good = format!(
        r#"
        run: |
          CODE="$(curl -sS -o "${{INDEX}}" -w '%{{http_code}}' \
            https://index.crates.io/no/et/noetl-orchestrate-core || true)"
          STATE="$({YANKED_STATE})"
          if [[ "${{STATE}}" == "yanked" ]]; then
            echo "::error::yanked"
            exit 1
          fi
          if [[ "${{STATE}}" == "live" ]]; then PUBLISHED=true; else PUBLISHED=false; fi
"#
    );
    assert!(
        index_read_violations(&good).is_empty(),
        "{:?}",
        index_read_violations(&good)
    );

    // Mutations: a yanked branch that succeeds, one that only warns, and a
    // live decision taken before the yanked check.
    let exits_0 = good.replace("exit 1", "exit 0");
    assert_eq!(index_read_violations(&exits_0).len(), 1);
    let warns = good.replace("            exit 1\n", "");
    assert_eq!(index_read_violations(&warns).len(), 1);
    let live_first = r#"
          https://index.crates.io/no/et/noetl-orchestrate-core
          if [[ "${STATE}" == "live" ]]; then exit 0; fi
          if [[ "${STATE}" == "yanked" ]]; then
            exit 1
          fi
"#
    .to_string()
        + &format!("          STATE=\"$({YANKED_STATE})\"\n");
    assert_eq!(index_read_violations(&live_first).len(), 1);

    // A step that does not read the index has nothing to check.
    assert!(index_read_violations("run: cargo publish -p noetl-orchestrate-core\n").is_empty());
}

#[test]
fn release_gate_fixtures() {
    let needs = "needs: [verify-version, publish-crate, publish-image, publish-manifest]";
    // The r5 condition: publish-manifest needed but never checked.
    let r5 = "if: ${{ always() && needs.verify-version.result == 'success' && needs.publish-crate.result == 'success' && (needs.publish-image.result == 'success' || needs.publish-image.result == 'skipped') }}";
    let bad = release_gate_violations(needs, r5);
    assert_eq!(bad.len(), 2, "{bad:?}");
    assert!(bad.iter().any(|b| b.contains("needs.publish-manifest")));
    // The #616 r0 condition: any skip of image/manifest accepted.
    let any_skip = r5.replace(
        " }}",
        " && (needs.publish-manifest.result == 'success' || needs.publish-manifest.result == 'skipped') }}",
    );
    assert_eq!(
        release_gate_violations(needs, &any_skip).len(),
        2,
        "{:?}",
        release_gate_violations(needs, &any_skip)
    );
    let skip_without_image = |j: &str| {
        format!(
            "(needs.{j}.result == 'success' || (needs.{j}.result == 'skipped' && needs.verify-version.outputs.has_dockerfile == 'false'))"
        )
    };
    let good = format!(
        "if: ${{{{ always() && needs.verify-version.result == 'success' && needs.publish-crate.result == 'success' && {} && {} }}}}",
        skip_without_image("publish-image"),
        skip_without_image("publish-manifest")
    );
    assert!(
        release_gate_violations(needs, &good).is_empty(),
        "{:?}",
        release_gate_violations(needs, &good)
    );
    // Mutation: the manifest's skip no longer tied to has_dockerfile.
    let loose = good.replace(
        &skip_without_image("publish-manifest"),
        "(needs.publish-manifest.result == 'success' || needs.publish-manifest.result == 'skipped')",
    );
    assert_eq!(release_gate_violations(needs, &loose).len(), 1);
    // Mutation (#616 r1 shape, rejected in r2): the negative `!= 'true'` test,
    // which an empty/missing output also satisfies.
    let negative = good.replace("has_dockerfile == 'false'", "has_dockerfile != 'true'");
    assert_eq!(
        release_gate_violations(needs, &negative).len(),
        2,
        "{:?}",
        release_gate_violations(needs, &negative)
    );
    assert_eq!(
        release_gate_violations(
            "needs: [verify-version, publish-crate, publish-image]",
            &good
        )
        .len(),
        1
    );
}

/// A minimal evaluator for the GitHub Actions expression subset the release
/// gate uses: `always()`, `&&`, `||`, parentheses, `==` / `!=` between
/// context paths and `'string'` literals. A context path not in `ctx`
/// evaluates to `''`, as a missing job output does on GitHub. Comparison is
/// case-insensitive, like GitHub's. Panics on anything else, so a gate that
/// grows new syntax fails loudly here instead of being mis-evaluated.
fn eval_gate(cond: &str, ctx: &[(&str, &str)]) -> bool {
    #[derive(Debug, Clone, PartialEq)]
    enum Tok {
        LParen,
        RParen,
        And,
        Or,
        Eq,
        Ne,
        Str(String),
        Path(String),
    }
    let expr = cond
        .trim()
        .trim_start_matches("if:")
        .trim()
        .strip_prefix("${{")
        .and_then(|e| e.strip_suffix("}}"))
        .unwrap_or_else(|| panic!("not a ${{{{ }}}} expression: {cond}"));
    let mut toks = Vec::new();
    let b = expr.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let c = b[i] as char;
        let two = expr.get(i..i + 2).unwrap_or("");
        match c {
            ' ' => i += 1,
            '(' => {
                toks.push(Tok::LParen);
                i += 1
            }
            ')' => {
                toks.push(Tok::RParen);
                i += 1
            }
            '\'' => {
                let end = expr[i + 1..].find('\'').expect("unterminated string") + i + 1;
                toks.push(Tok::Str(expr[i + 1..end].to_string()));
                i = end + 1;
            }
            _ if two == "&&" => {
                toks.push(Tok::And);
                i += 2
            }
            _ if two == "||" => {
                toks.push(Tok::Or);
                i += 2
            }
            _ if two == "==" => {
                toks.push(Tok::Eq);
                i += 2
            }
            _ if two == "!=" => {
                toks.push(Tok::Ne);
                i += 2
            }
            _ if c.is_ascii_alphabetic() => {
                let end = expr[i..]
                    .find(|ch: char| !(ch.is_ascii_alphanumeric() || "._-".contains(ch)))
                    .map_or(expr.len(), |n| n + i);
                let word = &expr[i..end];
                if word == "always" && expr[end..].starts_with("()") {
                    toks.push(Tok::Str("true".into()));
                    i = end + 2;
                } else {
                    toks.push(Tok::Path(word.to_string()));
                    i = end;
                }
            }
            _ => panic!("eval_gate: unsupported syntax at `{}`", &expr[i..]),
        }
    }
    struct P<'a> {
        t: Vec<Tok>,
        at: usize,
        ctx: &'a [(&'a str, &'a str)],
    }
    impl P<'_> {
        fn peek(&self) -> Option<&Tok> {
            self.t.get(self.at)
        }
        fn or(&mut self) -> bool {
            let mut v = self.and();
            while self.peek() == Some(&Tok::Or) {
                self.at += 1;
                let r = self.and();
                v = v || r;
            }
            v
        }
        fn and(&mut self) -> bool {
            let mut v = self.cmp();
            while self.peek() == Some(&Tok::And) {
                self.at += 1;
                let r = self.cmp();
                v = v && r;
            }
            v
        }
        fn cmp(&mut self) -> bool {
            if self.peek() == Some(&Tok::LParen) {
                self.at += 1;
                let v = self.or();
                assert_eq!(self.peek(), Some(&Tok::RParen), "unbalanced parentheses");
                self.at += 1;
                return v;
            }
            let l = self.value();
            match self.peek().cloned() {
                Some(op @ (Tok::Eq | Tok::Ne)) => {
                    self.at += 1;
                    let r = self.value();
                    (l.eq_ignore_ascii_case(&r)) == (op == Tok::Eq)
                }
                _ => !l.is_empty() && l != "false",
            }
        }
        fn value(&mut self) -> String {
            let t = self.t.get(self.at).cloned().expect("unexpected end");
            self.at += 1;
            match t {
                Tok::Str(s) => s,
                Tok::Path(p) => self
                    .ctx
                    .iter()
                    .find(|(k, _)| *k == p)
                    .map(|(_, v)| v.to_string())
                    .unwrap_or_default(),
                other => panic!("eval_gate: expected a value, got {other:?}"),
            }
        }
    }
    let mut p = P {
        t: toks,
        at: 0,
        ctx,
    };
    let v = p.or();
    assert_eq!(p.at, p.t.len(), "trailing tokens in `{expr}`");
    v
}

/// ⚠ #616 r2, evaluated on the REAL `github-release` condition: the release
/// runs when everything succeeded, or when the image jobs were skipped AND
/// has_dockerfile is affirmatively 'false'. An empty or missing output with the
/// image jobs skipped must block it.
#[test]
fn release_gate_semantics() {
    let jobs = release_jobs();
    let rel = &jobs
        .iter()
        .find(|(j, _)| j == "github-release")
        .expect("no github-release job")
        .1;
    let cond = rel
        .lines()
        .find(|l| l.starts_with("    if:") && !l.starts_with("     "))
        .expect("github-release has no `if:`");
    let run = |crate_r: &str, image: &str, manifest: &str, dockerfile: Option<&str>| {
        let mut ctx = vec![
            ("needs.verify-version.result", "success"),
            ("needs.publish-crate.result", crate_r),
            ("needs.publish-image.result", image),
            ("needs.publish-manifest.result", manifest),
        ];
        if let Some(d) = dockerfile {
            ctx.push(("needs.verify-version.outputs.has_dockerfile", d));
        }
        eval_gate(cond, &ctx)
    };
    // Releases.
    assert!(run("success", "success", "success", Some("true")));
    assert!(run("success", "skipped", "skipped", Some("false")));
    // Blocked: no affirmative no-image proof.
    assert!(
        !run("success", "skipped", "skipped", Some("")),
        "an EMPTY has_dockerfile output with skipped image jobs released"
    );
    assert!(
        !run("success", "skipped", "skipped", None),
        "a MISSING has_dockerfile output with skipped image jobs released"
    );
    assert!(!run("success", "skipped", "skipped", Some("true")));
    assert!(!run("success", "success", "skipped", Some("true")));
    // Blocked: any failure.
    assert!(!run("failure", "success", "success", Some("true")));
    assert!(!run("success", "failure", "skipped", Some("true")));
    assert!(!run("success", "success", "failure", Some("true")));
    assert!(!run("success", "failure", "skipped", Some("false")));

    // The evaluator itself distinguishes the r1 shape: `!= 'true'` releases on
    // an empty output, which is exactly the hole r2 closed.
    let r1 = cond.replace("has_dockerfile == 'false'", "has_dockerfile != 'true'");
    let ctx = [
        ("needs.verify-version.result", "success"),
        ("needs.publish-crate.result", "success"),
        ("needs.publish-image.result", "skipped"),
        ("needs.publish-manifest.result", "skipped"),
    ];
    assert!(
        eval_gate(&r1, &ctx),
        "evaluator does not model a missing output as ''"
    );
    assert!(!eval_gate(cond, &ctx));
}

/// The publish step's recovery after a failed `cargo publish`: when the
/// re-check finds the exact version live, the branch must run
/// ci/verify-published-core.sh on it, unguarded, BEFORE `exit 0` (#616 r2:
/// presence is not proof of content). Returns what is wrong (empty = OK).
fn publish_recovery_violations(step: &str) -> Vec<String> {
    let raw: Vec<&str> = step
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    let Some(start) = raw
        .iter()
        .position(|l| *l == r#"if [[ "${STATE}" == "live" ]]; then"#)
    else {
        return vec!["no multi-line `live` branch after the re-check".to_string()];
    };
    let Some(len) = raw[start..].iter().position(|l| *l == "fi") else {
        return vec!["the `live` branch is not closed".to_string()];
    };
    let branch = &raw[start + 1..start + len];
    let verify = r#"bash ci/verify-published-core.sh "${VER}""#;
    let mut v = Vec::new();
    match (
        branch.iter().position(|l| *l == verify),
        branch.iter().position(|l| l.contains("exit 0")),
    ) {
        (Some(a), Some(b)) if a < b => {}
        (Some(_), Some(_)) => v.push("the content check runs after `exit 0`".to_string()),
        (None, _) => v.push(format!(
            "the `live` recovery succeeds on presence alone (no exact `{verify}` line): {branch:?}"
        )),
        (_, None) => v.push("the `live` branch never exits 0".to_string()),
    }
    if raw.iter().any(|l| l.starts_with("continue-on-error:")) {
        v.push("the publish step is continue-on-error".to_string());
    }
    v
}

#[test]
fn publish_recovery_fixtures() {
    let good = r#"
        run: |
          if cargo publish -p noetl-orchestrate-core; then exit 0; fi
          for attempt in 1 2 3; do
            if [[ "${STATE}" == "live" ]]; then
              echo "on crates.io; verifying"
              bash ci/verify-published-core.sh "${VER}"
              exit 0
            fi
          done
          exit 1
"#;
    assert!(
        publish_recovery_violations(good).is_empty(),
        "{:?}",
        publish_recovery_violations(good)
    );
    // The r1 shape: presence-only recovery.
    let presence_only = good.replace(
        "              bash ci/verify-published-core.sh \"${VER}\"\n",
        "",
    );
    assert_eq!(publish_recovery_violations(&presence_only).len(), 1);
    // Verification swallowed, or after the success exit, or a one-line branch.
    let swallowed = good.replace(
        r#"verify-published-core.sh "${VER}""#,
        r#"verify-published-core.sh "${VER}" || true"#,
    );
    assert_eq!(publish_recovery_violations(&swallowed).len(), 1);
    let late = good.replace(
        "              bash ci/verify-published-core.sh \"${VER}\"\n              exit 0\n",
        "              exit 0\n              bash ci/verify-published-core.sh \"${VER}\"\n",
    );
    assert_eq!(publish_recovery_violations(&late).len(), 1);
    let one_line = r#"
          if [[ "${STATE}" == "live" ]]; then exit 0; fi
"#;
    assert_eq!(publish_recovery_violations(one_line).len(), 1);
    let coe = format!("        continue-on-error: true\n{good}");
    assert_eq!(publish_recovery_violations(&coe).len(), 1);
}

#[test]
fn core_check_wiring_fixtures() {
    let good = "\
    steps:
      - uses: actions/checkout@v4
        with:
          fetch-depth: 0
      - name: orchestrate-core changed => version bumped
        run: bash ci/check-core-version.sh
      - name: lookup
        id: core
        run: echo hi
";
    assert!(core_check_violations(good, Some("core")).is_empty());
    // Shallow checkout (no tags), a gated check, a check after the lookup, a
    // commented-out check.
    let shallow = good.replace("        with:\n          fetch-depth: 0\n", "");
    assert_eq!(core_check_violations(&shallow, Some("core")).len(), 1);
    let gated = good.replace(
        "        run: bash ci/check-core-version.sh",
        "        if: ${{ github.event_name == 'push' }}\n        run: bash ci/check-core-version.sh",
    );
    assert_eq!(core_check_violations(&gated, Some("core")).len(), 1);
    let late = "\
    steps:
      - uses: actions/checkout@v4
        with:
          fetch-depth: 0
      - name: lookup
        id: core
        run: echo hi
      - run: bash ci/check-core-version.sh
";
    assert_eq!(core_check_violations(late, Some("core")).len(), 1);
    let commented = good.replace("        run: bash ci/", "        # run: bash ci/");
    assert_eq!(core_check_violations(&commented, None).len(), 1);
}

#[test]
fn token_step_allowlist_fixtures() {
    let good = r#"name: Is CRATES_IO_TOKEN set? (boolean only, never printed)
        id: token
        env:
          CRATES_IO_TOKEN: ${{ secrets.CRATES_IO_TOKEN }}
        run: |
          # comment
          if [[ -n "${CRATES_IO_TOKEN:-}" ]]; then
            echo "has_token=true" >> "${GITHUB_OUTPUT}"
          else
            echo "has_token=false" >> "${GITHUB_OUTPUT}"
          fi
"#;
    assert!(
        token_step_violations(good).is_empty(),
        "{:?}",
        token_step_violations(good)
    );
    // The r5 hole: the approved test and an echo of the token on one line.
    let r5 = good.replace(
        r#"if [[ -n "${CRATES_IO_TOKEN:-}" ]]; then"#,
        r#"if [[ -n "${CRATES_IO_TOKEN:-}" ]]; then echo "${CRATES_IO_TOKEN}""#,
    );
    assert_eq!(token_step_violations(&r5).len(), 1);
    for leak in [
        r#"echo "${CRATES_IO_TOKEN}""#,
        "printenv",
        "set -x",
        r#"echo "t=${CRATES_IO_TOKEN}" >> "${GITHUB_OUTPUT}""#,
    ] {
        let mutated = good.replace(
            "          fi\n",
            &format!("          fi\n          {leak}\n"),
        );
        assert_eq!(token_step_violations(&mutated), [leak], "{leak}");
    }
    let named = good.replace(
        "name: Is CRATES_IO_TOKEN set? (boolean only, never printed)",
        "name: ${{ secrets.CRATES_IO_TOKEN }}",
    );
    assert_eq!(token_step_violations(&named).len(), 1);
}

#[test]
fn published_skip_and_release_body_fixtures() {
    let good = r#"name: lookup
        id: core
        run: echo
      - name: already on crates.io — verify
        if: ${{ steps.core.outputs.published == 'true' }}
        env:
          VER: ${{ steps.core.outputs.version }}
        run: bash ci/verify-published-core.sh "${VER}"
      - name: Publish
        if: ${{ steps.token.outputs.has_token == 'true' && steps.core.outputs.published != 'true' }}
        run: cargo publish -p noetl-orchestrate-core
"#;
    let steps = |b: &str| {
        steps_of(b)
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    let check = |b: &str| {
        let s = steps(b);
        published_skip_violations(&s.iter().map(String::as_str).collect::<Vec<_>>())
    };
    assert!(check(good).is_empty(), "{:?}", check(good));
    // The #616 r0 skip: an echo, no content check.
    let r0 = good.replace(
        r#"run: bash ci/verify-published-core.sh "${VER}""#,
        r#"run: echo "already on crates.io; skipping publish.""#,
    );
    assert_eq!(check(&r0).len(), 1);
    // Ignored failures, a different version, a commented-out check.
    let ignored = good.replace(r#""${VER}""#, r#""${VER}" || true"#);
    assert_eq!(check(&ignored).len(), 1);
    let coe = good.replace(
        "        env:\n          VER",
        "        continue-on-error: true\n        env:\n          VER",
    );
    assert_eq!(check(&coe).len(), 1);
    let other_ver = good.replace("VER: ${{ steps.core.outputs.version }}", "VER: 0.2.0");
    assert_eq!(check(&other_ver).len(), 1);
    let commented = good.replace(
        "        run: bash ci/verify",
        "        # run: bash ci/verify",
    );
    assert_eq!(check(&commented).len(), 1);
    // No already-published branch at all.
    assert_eq!(check("name: x\n        run: true\n").len(), 1);

    // Release body: the image line is conditional on has_dockerfile.
    let body = format!("- crate: `noetl-orchestrate-core x`\n            {IMAGE_LINE}\n");
    assert!(release_body_violations(&body).is_empty());
    let r0 =
        "- crate: x\n- image: `ghcr.io/noetl/server:${{ needs.verify-version.outputs.version }}`\n";
    assert_eq!(release_body_violations(r0).len(), 1);
    let both = format!("{body}- image: `ghcr.io/noetl/server:1`\n");
    assert_eq!(release_body_violations(&both).len(), 1);
}

/// ⚠ The already-published skip compares content, and the comparison is the
/// one the review ruled: the published .crate (checksum-verified) against a
/// clean `cargo package --no-verify` of this checkout, `diff -r` after
/// removing only the ROOT Cargo.toml (cargo's normalised manifest) and root
/// .cargo_vcs_info.json from both trees (#616 r5: no by-name `--exclude`,
/// which would also hide nested Cargo.toml files).
#[test]
fn verify_published_core_script_shape() {
    let script = include_str!("../ci/verify-published-core.sh");
    for needle in [
        "set -euo pipefail",
        r#"INDEX_URL="${NOETL_CRATES_INDEX_URL:-https://index.crates.io}""#,
        r#"STATIC_URL="${NOETL_CRATES_STATIC_URL:-https://static.crates.io/crates}""#,
        r#""${INDEX_URL}/no/et/${CRATE}""#,
        r#""${STATIC_URL}/${CRATE}/${CRATE}-${VER}.crate""#,
        "select(.vers == $v) | .cksum",
        r#"if [[ "${GOT}" != "${WANT}" ]]; then"#,
        r#"cargo package -p "${CRATE}" --no-verify"#,
        r#"rm -f "${tree}/Cargo.toml" "${tree}/.cargo_vcs_info.json""#,
        r#"for tree in "${WORK}/published/${CRATE}-${VER}" "${WORK}/local/${CRATE}-${VER}"; do"#,
        "core source differs from published ${VER}; bump the version",
    ] {
        assert!(
            script.contains(needle),
            "ci/verify-published-core.sh lost `{needle}`"
        );
    }
    let code: Vec<&str> = script
        .lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#'))
        .collect();
    assert!(
        !code.iter().any(|l| l.contains("--allow-dirty")),
        "the packaged comparison must come from a clean tree"
    );
    assert!(
        !code.iter().any(|l| l.contains("--exclude")),
        "diff --exclude matches a basename at ANY depth (it would hide a nested \
         Cargo.toml); drop only the root generated files instead"
    );
    assert_eq!(
        code.iter().filter(|l| l.starts_with("rm ")).count(),
        1,
        "only the root Cargo.toml and .cargo_vcs_info.json may be removed before the diff"
    );
    // The test seams (#616 r3) are for tests/verify_published_core_script.rs
    // only: no workflow may point the check at another index/archive or hand
    // it a prebuilt local crate instead of a fresh `cargo package`.
    for wf in [
        include_str!("../.github/workflows/release.yml"),
        include_str!("../.github/workflows/test.yml"),
        include_str!("../.github/workflows/semantic-release.yml"),
        include_str!("../.github/workflows/assemble-multiarch-manifest.yml"),
    ] {
        for seam in [
            "NOETL_CRATES_INDEX_URL",
            "NOETL_CRATES_STATIC_URL",
            "NOETL_CORE_LOCAL_CRATE",
        ] {
            assert!(
                !wf.contains(seam),
                "a workflow sets the verify-published-core test seam {seam}"
            );
        }
    }
}

/// ⚠ A change under orchestrate-core/ must come with a new core version, and
/// both the PR test workflow and publish-crate must enforce it. publish-crate
/// skips the upload when the version is already on crates.io; without this,
/// an unbumped parser change ships in the server while CLI builds keep the
/// older crate under the same version (server PR #613 review r5).
#[test]
fn core_version_bump_guard_is_wired() {
    let script = include_str!("../ci/check-core-version.sh");
    for needle in [
        "--points-at HEAD",
        "git tag --merged HEAD --list 'v*'",
        r#"git diff --quiet "${BASE}" -- "${CORE_DIR}/""#,
        r#"semver_gt "${NOW}" "${THEN}""#,
        r#"if [[ "${GT}" -eq 1 ]]; then"#,
        "bump noetl-orchestrate-core",
    ] {
        assert!(
            script.contains(needle),
            "ci/check-core-version.sh lost `{needle}`"
        );
    }

    let test_wf = include_str!("../.github/workflows/test.yml");
    let bad = core_check_violations(test_wf, None);
    assert!(bad.is_empty(), "test.yml: {bad:?}");

    let pc = release_jobs()
        .into_iter()
        .find(|(j, _)| j == "publish-crate")
        .map(|(_, b)| b)
        .expect("release.yml has no `publish-crate` job");
    // Before `id: core`: "already published" may only skip the upload once the
    // source/version check has passed (a failing step ends the job).
    let bad = core_check_violations(&pc, Some("core"));
    assert!(bad.is_empty(), "release.yml publish-crate: {bad:?}");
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
    let gate = release_gate_violations(&needs, &cond);
    assert!(
        gate.is_empty(),
        "github-release runs under always(), so `needs` alone gates nothing; \
         its `if:` must require publish-crate to SUCCEED and publish-image / \
         publish-manifest to succeed or be skipped: {gate:?}"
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
    let bad = release_body_violations(body);
    assert!(bad.is_empty(), "github-release body: {bad:?}");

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
    let steps = steps_of(&pc);

    // 0. Every sparse-index read treats a yanked matching version as a hard
    //    failure (it can never be re-published), and both reads exist.
    let readers: Vec<&&str> = steps
        .iter()
        .filter(|s| {
            code_lines(s)
                .join("\n")
                .contains("https://index.crates.io/")
        })
        .collect();
    assert_eq!(
        readers.len(),
        2,
        "expected two sparse-index reads in publish-crate (the lookup and the \
         post-failure re-check)"
    );
    for s in &readers {
        let bad = index_read_violations(s);
        assert!(bad.is_empty(), "a publish-crate index read: {bad:?}\n{s}");
    }

    // 0b. "Already published" only skips the upload after the published .crate
    //     is shown to match this checkout (#616 r1).
    let bad = published_skip_violations(&steps);
    assert!(bad.is_empty(), "publish-crate: {bad:?}");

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
                && code.contains(YANKED_STATE)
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
            .position(|l| l.contains(r#"[[ "${STATE}" == "live" ]]"#))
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
        // ...and finding it is not enough: its content must be this checkout's
        // (#616 r2).
        let bad = publish_recovery_violations(s);
        assert!(bad.is_empty(), "publish-crate recovery: {bad:?}");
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
    let extra = token_step_violations(token_step);
    assert!(
        extra.is_empty(),
        "the has-token step may only test the token for emptiness and write a \
         boolean; these lines are not on its exact allowlist: {extra:?}"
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

// ---------------------------------------------------------------------------
// Every server artifact publication waits for the core publish (#616 r4).
//
// An image carries the parser. If publish-crate fails (core changed without a
// bump, published content differs, yanked, crates.io down) the image must not
// go public anyway: gating only github-release withholds the marker, not the
// artifact. These guards parse release.yml with a real YAML parser
// (serde_yaml, already a dependency) and walk the `needs` graph.
// ---------------------------------------------------------------------------

type Graph = std::collections::BTreeMap<String, GraphJob>;

/// One release.yml job as the graph guards see it.
struct GraphJob {
    needs: Vec<String>,
    cond: Option<String>,
    /// The job re-serialized without comments, for publication detection.
    text: String,
    /// The job's EXECUTABLE fields as CODE, one logical line each: every step's
    /// `run:` (`code_lines`: shell comments and pure `echo`s dropped) and the
    /// job's / steps' `uses:`. Labels (`name:`, `id:`), `env:`, `with:` and
    /// `if:` are not code, so prose there never classifies a job.
    code: String,
}

/// Collect the code of a job: job-level `uses:` (reusable workflow) plus each
/// step's `uses:` and `run:`. Nothing else in a job executes.
fn value_code(job: &serde_yaml::Value, out: &mut Vec<String>) {
    let uses = |v: &serde_yaml::Value, out: &mut Vec<String>| {
        if let Some(u) = v.get("uses").and_then(serde_yaml::Value::as_str) {
            out.push(u.to_string());
        }
    };
    uses(job, out);
    let steps = job.get("steps").and_then(serde_yaml::Value::as_sequence);
    for step in steps.into_iter().flatten() {
        uses(step, out);
        if let Some(r) = step.get("run").and_then(serde_yaml::Value::as_str) {
            out.extend(code_lines(r));
        }
    }
}

/// Parse a workflow into its jobs (name -> needs / if / text).
fn workflow_graph(wf: &str) -> Graph {
    let doc: serde_yaml::Value = serde_yaml::from_str(wf).expect("workflow is not valid YAML");
    let jobs = doc
        .get("jobs")
        .and_then(serde_yaml::Value::as_mapping)
        .expect("workflow has no `jobs:` mapping");
    let mut out = Graph::new();
    for (name, job) in jobs {
        let name = name.as_str().expect("job name is not a string").to_string();
        let needs = match job.get("needs") {
            None => Vec::new(),
            Some(serde_yaml::Value::String(s)) => vec![s.clone()],
            Some(serde_yaml::Value::Sequence(seq)) => seq
                .iter()
                .map(|n| {
                    n.as_str()
                        .expect("`needs` entry is not a string")
                        .to_string()
                })
                .collect(),
            Some(other) => panic!("job `{name}` has an unsupported `needs`: {other:?}"),
        };
        let cond = job.get("if").map(|c| match c {
            serde_yaml::Value::String(s) => s.clone(),
            serde_yaml::Value::Bool(b) => format!("${{{{ '{b}' }}}}"),
            other => panic!("job `{name}` has an unsupported `if`: {other:?}"),
        });
        let text = serde_yaml::to_string(job).expect("re-serialize job");
        let mut code = Vec::new();
        value_code(job, &mut code);
        let code = code.join("\n");
        out.insert(
            name,
            GraphJob {
                needs,
                cond,
                text,
                code,
            },
        );
    }
    out
}

/// Does this job push a server image, a manifest / `latest` tag, or an Artifact
/// Registry artifact? Detected from what it DOES, not from its name, so a new
/// or renamed publishing job is covered without editing a list. Judged on CODE
/// only (comments and pure `echo`s dropped), like `PUBLISH_MARKERS`.
fn publishes_server_artifact(job: &GraphJob) -> bool {
    let t = &job.code;
    [
        "docker/build-push-action",
        "imagetools create",
        "docker push",
        "podman push",
        "crane copy",
        "crane cp",
        "gcloud builds submit",
        "gcloud artifacts docker",
        "ghcr.io/noetl/server:latest",
    ]
    .iter()
    .any(|m| t.contains(m))
}

/// Does `if:` opt out of the implicit success() (so `needs` alone gates nothing)?
fn has_status_fn(cond: &str) -> bool {
    ["always()", "failure()", "cancelled()", "success()"]
        .iter()
        .any(|f| cond.contains(f))
}

/// Simulate one run: `forced` fixes some job results; every other job runs (and,
/// worst case, succeeds) iff its `needs` all succeeded — unless its `if:` uses a
/// status function — and its `if:` evaluates true under `ctx` (GitHub's
/// implicit success()). Returns job -> "success" | "skipped" | forced result.
fn simulate(
    graph: &Graph,
    forced: &[(&str, &str)],
    ctx: &[(&str, &str)],
) -> std::collections::BTreeMap<String, String> {
    let mut result: std::collections::BTreeMap<String, String> = forced
        .iter()
        .map(|(j, r)| (j.to_string(), r.to_string()))
        .collect();
    while result.len() < graph.len() {
        let before = result.len();
        for (name, job) in graph {
            if result.contains_key(name) || !job.needs.iter().all(|n| result.contains_key(n)) {
                continue;
            }
            let mut owned: Vec<(String, String)> = job
                .needs
                .iter()
                .map(|n| (format!("needs.{n}.result"), result[n].clone()))
                .collect();
            owned.extend(ctx.iter().map(|(k, v)| (k.to_string(), v.to_string())));
            let refs: Vec<(&str, &str)> = owned
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            let needs_ok = job.cond.as_deref().is_some_and(has_status_fn)
                || job.needs.iter().all(|n| result[n] == "success");
            let runs = needs_ok && job.cond.as_deref().is_none_or(|c| eval_gate(c, &refs));
            let r = if runs { "success" } else { "skipped" };
            result.insert(name.clone(), r.to_string());
        }
        assert!(result.len() > before, "cycle or unknown job in `needs`");
    }
    result
}

/// Every publishing path can be enabled: an image exists, the AR variables are
/// set, and either AR source is selected.
const AR_SOURCES: [&str; 2] = ["", "cloudbuild"];

fn publish_ctx(ar_source: &str) -> Vec<(&'static str, &str)> {
    vec![
        ("needs.verify-version.outputs.has_dockerfile", "true"),
        ("vars.GCP_WIF_PROVIDER", "projects/1/providers/p"),
        (
            "vars.GCP_CLOUDBUILD_SA",
            "sa@example.iam.gserviceaccount.com",
        ),
        ("vars.SERVER_AR_SOURCE", ar_source),
    ]
}

fn publishers(graph: &Graph) -> Vec<String> {
    graph
        .iter()
        .filter(|(_, j)| publishes_server_artifact(j))
        .map(|(n, _)| n.clone())
        .collect()
}

/// What is wrong with how the workflow's publishing jobs wait for publish-crate.
/// Empty = every one transitively needs it, lists it in its own `needs`, names
/// `needs.publish-crate.result == 'success'` in its `if:`, and none runs in a
/// simulated run where publish-crate failed, was skipped or was cancelled.
fn publication_gate_violations(wf: &str) -> Vec<String> {
    let graph = workflow_graph(wf);
    if !graph.contains_key("publish-crate") {
        return vec!["no publish-crate job".to_string()];
    }
    let pubs = publishers(&graph);
    let mut v = Vec::new();
    for p in &pubs {
        let mut seen = std::collections::BTreeSet::new();
        let mut stack = vec![p.clone()];
        while let Some(j) = stack.pop() {
            for n in graph.get(&j).map(|g| g.needs.clone()).unwrap_or_default() {
                if seen.insert(n.clone()) {
                    stack.push(n);
                }
            }
        }
        if !seen.contains("publish-crate") {
            v.push(format!(
                "`{p}` publishes a server artifact but does not (transitively) need publish-crate"
            ));
        }
        let job = &graph[p];
        if !job.needs.iter().any(|n| n == "publish-crate") {
            v.push(format!(
                "`{p}` does not list publish-crate in its own `needs`"
            ));
        }
        if !job
            .cond
            .as_deref()
            .unwrap_or("")
            .contains("needs.publish-crate.result == 'success'")
        {
            v.push(format!(
                "`{p}`'s `if:` lacks `needs.publish-crate.result == 'success'`"
            ));
        }
    }
    for crate_r in ["failure", "skipped", "cancelled"] {
        for src in AR_SOURCES {
            let ran = simulate(
                &graph,
                &[("verify-version", "success"), ("publish-crate", crate_r)],
                &publish_ctx(src),
            );
            for p in &pubs {
                if ran[p] == "success" {
                    v.push(format!(
                        "`{p}` publishes although publish-crate is {crate_r} (SERVER_AR_SOURCE='{src}')"
                    ));
                }
            }
        }
    }
    v
}

/// ⚠ #616 r4, on the REAL workflow: no image, manifest, `latest` or Artifact
/// Registry publication can run unless publish-crate succeeded.
#[test]
fn every_server_artifact_publication_waits_for_the_core_publish() {
    let wf = include_str!("../.github/workflows/release.yml");
    let graph = workflow_graph(wf);
    let pubs = publishers(&graph);
    // Detection must see every known publication path, or the guard is vacuous.
    for want in [
        "publish-image",
        "publish-manifest",
        "publish-ar",
        "publish-ar-cloudbuild",
    ] {
        assert!(
            pubs.iter().any(|p| p == want),
            "publication detection no longer sees `{want}`; found {pubs:?}"
        );
    }
    assert!(
        !pubs
            .iter()
            .any(|p| p == "publish-crate" || p == "github-release"),
        "publication detection is too broad: {pubs:?}"
    );

    let bad = publication_gate_violations(wf);
    assert!(
        bad.is_empty(),
        "server artifacts can go public without the core on crates.io: {bad:?}"
    );

    // Positive control: with publish-crate green, every publication path runs
    // for the AR source that selects it (the gate is not "never").
    let mut ran_somewhere = std::collections::BTreeSet::new();
    for src in AR_SOURCES {
        let ran = simulate(
            &graph,
            &[("verify-version", "success"), ("publish-crate", "success")],
            &publish_ctx(src),
        );
        for p in &pubs {
            if ran[p] == "success" {
                ran_somewhere.insert(p.clone());
            }
        }
        assert_eq!(
            ran["github-release"], "success",
            "release blocked with everything green (SERVER_AR_SOURCE='{src}')"
        );
    }
    assert_eq!(
        ran_somewhere.len(),
        pubs.len(),
        "with publish-crate green some publication never runs: ran {ran_somewhere:?} of {pubs:?}"
    );
}

/// Mutation fixtures: each weakening of the real release.yml must be caught.
#[test]
fn publication_gate_mutation_fixtures() {
    let wf = include_str!("../.github/workflows/release.yml");
    assert!(publication_gate_violations(wf).is_empty());
    let mutate = |src: &str, from: &str, to: &str| -> String {
        assert_eq!(
            src.matches(from).count(),
            1,
            "fixture anchor drifted: `{from}`"
        );
        src.replace(from, to)
    };
    let expect = |label: &str, mutated: &str, needle: &str| {
        let v = publication_gate_violations(mutated);
        assert!(
            v.iter().any(|m| m.contains(needle)),
            "mutation `{label}` not caught (want `{needle}`); got {v:?}"
        );
    };

    // 1. The pre-r4 shape: publish-image needs only verify-version.
    let m = mutate(
        wf,
        "    needs: [verify-version, publish-crate]\n    if: ${{ needs.publish-crate.result == 'success' && needs.verify-version.outputs.has_dockerfile == 'true' }}\n    steps:",
        "    needs: verify-version\n    if: ${{ needs.verify-version.outputs.has_dockerfile == 'true' }}\n    steps:",
    );
    expect(
        "publish-image ungated",
        &m,
        "`publish-image` publishes although publish-crate is failure",
    );
    expect(
        "publish-image ungated",
        &m,
        "`publish-image` publishes a server artifact but does not (transitively) need publish-crate",
    );

    // 2. The pre-r4 Cloud Build fallback: only verify-version.
    let m = mutate(
        wf,
        "    needs: [verify-version, publish-crate]\n    # Fallback only",
        "    needs: [verify-version]\n    # Fallback only",
    );
    let m = mutate(
        &m,
        "if: ${{ needs.publish-crate.result == 'success' && needs.verify-version.outputs.has_dockerfile == 'true' && vars.GCP_WIF_PROVIDER != '' && vars.GCP_CLOUDBUILD_SA != '' && vars.SERVER_AR_SOURCE == 'cloudbuild' }}",
        "if: ${{ needs.verify-version.outputs.has_dockerfile == 'true' && vars.GCP_WIF_PROVIDER != '' && vars.GCP_CLOUDBUILD_SA != '' && vars.SERVER_AR_SOURCE == 'cloudbuild' }}",
    );
    expect(
        "cloudbuild ungated",
        &m,
        "`publish-ar-cloudbuild` publishes although publish-crate is failure (SERVER_AR_SOURCE='cloudbuild')",
    );

    // 3. always() on the manifest without the explicit result check: `needs`
    //    stops gating, so a skipped crate (and image) no longer skips it.
    let m = mutate(
        wf,
        "    needs: [verify-version, publish-crate, publish-image]\n    if: ${{ needs.publish-crate.result == 'success' && needs.verify-version.outputs.has_dockerfile == 'true' }}",
        "    needs: [verify-version, publish-crate, publish-image]\n    if: ${{ always() && needs.verify-version.outputs.has_dockerfile == 'true' }}",
    );
    expect(
        "manifest under always()",
        &m,
        "`publish-manifest` publishes although publish-crate is skipped",
    );

    // 4. A NEW publishing job, named innocently, wired only to verify-version:
    //    caught by what it does, not by its name.
    let m = format!(
        "{wf}\n  retag-stable:\n    runs-on: ubuntu-latest\n    needs: verify-version\n    steps:\n      - run: docker buildx imagetools create -t ghcr.io/noetl/server:stable ghcr.io/noetl/server:1.0.0\n"
    );
    expect(
        "new retag job",
        &m,
        "`retag-stable` publishes a server artifact but does not (transitively) need publish-crate",
    );
    expect(
        "new retag job",
        &m,
        "`retag-stable` publishes although publish-crate is cancelled",
    );

    // 5. publish-ar keeps only the transitive edge: still flagged, because one
    //    always() upstream would open it.
    let m = mutate(
        wf,
        "    needs: [verify-version, publish-crate, publish-manifest]",
        "    needs: [verify-version, publish-manifest]",
    );
    expect(
        "publish-ar direct edge",
        &m,
        "`publish-ar` does not list publish-crate in its own `needs`",
    );

    // The simulator honours GitHub's implicit success(): without a status
    // function a skipped need skips the job even when its `if:` is true.
    let g = workflow_graph(
        "jobs:\n  a:\n    runs-on: x\n  b:\n    needs: a\n    if: ${{ vars.X == '' }}\n    runs-on: x\n  c:\n    needs: a\n    if: ${{ always() }}\n    runs-on: x\n  d:\n    needs: a\n    runs-on: x\n",
    );
    let r = simulate(&g, &[("a", "skipped")], &[]);
    assert_eq!(r["b"], "skipped");
    assert_eq!(r["c"], "success");
    assert_eq!(r["d"], "skipped");
    let r = simulate(&g, &[("a", "success")], &[]);
    assert_eq!((r["b"].as_str(), r["d"].as_str()), ("success", "success"));
}

// ---------------------------------------------------------------------------
// EVERY workflow under .github/workflows/ (noetl/server#620, option C).
//
// The graph guards above read release.yml only, and other workflows published
// without the core gate (assemble-multiarch-manifest.yml moved <version> and
// `latest` after only checking the arch tags exist). Every workflow file is
// now classified in WORKFLOW_POLICY: a publishing workflow names its core-gate
// job and each of its publishing jobs must wait for it; a non-publishing one
// is checked to publish nothing; a knowingly ungated publisher is exempted
// with a reason. A new or renamed workflow file that is not classified FAILS,
// so the next publishing workflow cannot be added without a decision.
// ---------------------------------------------------------------------------

enum WorkflowPolicy {
    /// Publishes; every publishing job must (transitively AND directly) need
    /// `gate`, require its success in `if:`, and not run when it did not
    /// succeed. The gate job runs ci/check-core-version.sh and
    /// ci/verify-published-core.sh.
    Gated { gate: &'static str },
    /// Must publish nothing (asserted, so the classification cannot go stale).
    NotPublishing { reason: &'static str },
    /// Publishes WITHOUT the core gate, knowingly. Asserted to still publish,
    /// so a stale exemption is noticed.
    Exempt { reason: &'static str },
}

const WORKFLOW_POLICY: &[(&str, WorkflowPolicy)] = &[
    (
        "release.yml",
        WorkflowPolicy::Gated {
            gate: "publish-crate",
        },
    ),
    (
        "assemble-multiarch-manifest.yml",
        WorkflowPolicy::Gated {
            gate: "verify-core",
        },
    ),
    (
        "test.yml",
        WorkflowPolicy::NotPublishing {
            reason: "PR / main checks only: core-version check, build, test, clippy",
        },
    ),
    (
        "semantic-release.yml",
        WorkflowPolicy::Exempt {
            reason: "@semantic-release/github creates the public GitHub Release (and tag) \
                     BEFORE it dispatches release.yml, so it cannot wait for publish-crate. \
                     Moving that behind the gate (draft release published by release.yml's \
                     github-release) is option A of noetl/server#620, an owner decision.",
        },
    ),
];

/// Publication markers judged on CODE only (comments and pure `echo`s
/// dropped), on top of the server-artifact markers of
/// `publishes_server_artifact`.
const PUBLISH_MARKERS: [&str; 6] = [
    "cargo publish",
    "gh release",
    "softprops/action-gh-release",
    "semantic-release-action",
    "npx semantic-release",
    "docker manifest push",
];

/// Does this job publish anything: an image / manifest / tag / AR artifact, a
/// crate, or a GitHub Release?
fn publishes_anything(job: &GraphJob) -> bool {
    publishes_server_artifact(job) || PUBLISH_MARKERS.iter().any(|m| job.code.contains(m))
}

/// Every job `job` needs, directly or transitively.
fn transitive_needs(graph: &Graph, job: &str) -> std::collections::BTreeSet<String> {
    let mut seen = std::collections::BTreeSet::new();
    let mut stack = vec![job.to_string()];
    while let Some(j) = stack.pop() {
        for n in graph.get(&j).map(|g| g.needs.clone()).unwrap_or_default() {
            if seen.insert(n.clone()) {
                stack.push(n);
            }
        }
    }
    seen
}

/// What is wrong with a gated workflow (empty = OK): the gate job exists, runs
/// both core checks, cannot be skipped or soft-failed; every OTHER publishing
/// job needs it directly, requires `needs.<gate>.result == 'success'`, and does
/// not run in a simulated run where the gate failed / was skipped / cancelled;
/// and with the gate green every publishing job can run (the gate is not
/// "never").
fn gated_workflow_violations(wf: &str, gate: &str) -> Vec<String> {
    let graph = workflow_graph(wf);
    let Some(g) = graph.get(gate) else {
        return vec![format!("no `{gate}` core-gate job")];
    };
    let mut v = Vec::new();
    for script in ["ci/check-core-version.sh", "ci/verify-published-core.sh"] {
        if !g.code.contains(script) {
            v.push(format!("the gate job `{gate}` does not run {script}"));
        }
    }
    if let Some(c) = &g.cond {
        v.push(format!(
            "the gate job `{gate}` has a job-level `if:` (`{c}`)"
        ));
    }
    if g.text.contains("continue-on-error") {
        v.push(format!("the gate job `{gate}` uses continue-on-error"));
    }
    let pubs: Vec<String> = graph
        .iter()
        .filter(|(n, j)| n.as_str() != gate && publishes_anything(j))
        .map(|(n, _)| n.clone())
        .collect();
    if pubs.is_empty() {
        v.push("no publishing job found; classify the workflow NotPublishing".to_string());
    }
    let result_check = format!("needs.{gate}.result == 'success'");
    for p in &pubs {
        if !transitive_needs(&graph, p).contains(gate) {
            v.push(format!(
                "`{p}` publishes but does not (transitively) need {gate}"
            ));
        }
        let job = &graph[p];
        if !job.needs.iter().any(|n| n == gate) {
            v.push(format!("`{p}` does not list {gate} in its own `needs`"));
        }
        if !job.cond.as_deref().unwrap_or("").contains(&result_check) {
            v.push(format!("`{p}`'s `if:` lacks `{result_check}`"));
        }
    }
    let mut ran_somewhere = std::collections::BTreeSet::new();
    for src in AR_SOURCES {
        for gate_r in ["failure", "skipped", "cancelled"] {
            let ran = simulate(&graph, &[(gate, gate_r)], &publish_ctx(src));
            for p in &pubs {
                if ran[p] == "success" {
                    v.push(format!(
                        "`{p}` publishes although {gate} is {gate_r} (SERVER_AR_SOURCE='{src}')"
                    ));
                }
            }
        }
        let ran = simulate(&graph, &[(gate, "success")], &publish_ctx(src));
        ran_somewhere.extend(pubs.iter().filter(|p| ran[*p] == "success").cloned());
    }
    for p in &pubs {
        if !ran_somewhere.contains(p) {
            v.push(format!("`{p}` never runs even with {gate} green"));
        }
    }
    v
}

/// Classify every workflow file against `policy`. Empty = every file is
/// classified, every entry names an existing file, and each file satisfies its
/// classification.
fn workflow_policy_violations(
    files: &[(String, String)],
    policy: &[(&str, WorkflowPolicy)],
) -> Vec<String> {
    let mut v = Vec::new();
    for (name, _) in policy {
        if !files.iter().any(|(f, _)| f == name) {
            v.push(format!(
                "WORKFLOW_POLICY lists `{name}`, which is not in .github/workflows/"
            ));
        }
    }
    for (file, wf) in files {
        let Some((_, p)) = policy.iter().find(|(n, _)| n == file) else {
            v.push(format!(
                "`{file}` is not classified in WORKFLOW_POLICY: name its core-gate job, \
                 or classify it NotPublishing / Exempt with a reason"
            ));
            continue;
        };
        let pubs: Vec<String> = workflow_graph(wf)
            .iter()
            .filter(|(_, j)| publishes_anything(j))
            .map(|(n, _)| n.clone())
            .collect();
        match p {
            WorkflowPolicy::Gated { gate } => v.extend(
                gated_workflow_violations(wf, gate)
                    .into_iter()
                    .map(|m| format!("{file}: {m}")),
            ),
            WorkflowPolicy::NotPublishing { reason } => {
                if reason.trim().is_empty() {
                    v.push(format!("{file}: NotPublishing without a reason"));
                }
                if !pubs.is_empty() {
                    v.push(format!(
                        "{file}: classified NotPublishing but these jobs publish: {pubs:?}"
                    ));
                }
            }
            WorkflowPolicy::Exempt { reason } => {
                if reason.trim().is_empty() {
                    v.push(format!("{file}: Exempt without a reason"));
                }
                if pubs.is_empty() {
                    v.push(format!(
                        "{file}: Exempt but publishes nothing any more; reclassify it NotPublishing"
                    ));
                }
            }
        }
    }
    v
}

/// The workflow files on disk, `(file name, content)`, sorted.
fn workflow_files() -> Vec<(String, String)> {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(".github/workflows");
    let mut files: Vec<(String, String)> = std::fs::read_dir(&dir)
        .expect("read .github/workflows")
        .map(|e| e.expect("workflow dir entry").path())
        .filter(|p| p.extension().is_some_and(|x| x == "yml" || x == "yaml"))
        .map(|p| {
            let name = p
                .file_name()
                .expect("file name")
                .to_string_lossy()
                .to_string();
            let content = std::fs::read_to_string(&p).expect("read workflow");
            (name, content)
        })
        .collect();
    files.sort();
    files
}

/// ⚠ #620 (C), on the REAL workflows: every file under .github/workflows/ is
/// classified, and every publication in a gated workflow waits for its core
/// gate.
#[test]
fn every_workflow_is_classified_and_publications_wait_for_the_core_gate() {
    let files = workflow_files();
    for want in [
        "release.yml",
        "assemble-multiarch-manifest.yml",
        "test.yml",
        "semantic-release.yml",
    ] {
        assert!(
            files.iter().any(|(f, _)| f == want),
            "`{want}` not found in .github/workflows/ (found {:?}); the guard is not \
             reading what it claims to",
            files.iter().map(|(f, _)| f).collect::<Vec<_>>()
        );
    }
    let bad = workflow_policy_violations(&files, WORKFLOW_POLICY);
    assert!(
        bad.is_empty(),
        "a workflow publishes without the core gate, or is unclassified: {bad:?}"
    );

    // The detector sees exactly the known publication jobs (not vacuous, not
    // too broad: verify-version / test / the read-only gate are not publishers).
    let pubs_of = |f: &str| -> Vec<String> {
        let wf = &files.iter().find(|(n, _)| n == f).expect("workflow").1;
        workflow_graph(wf)
            .iter()
            .filter(|(_, j)| publishes_anything(j))
            .map(|(n, _)| n.clone())
            .collect()
    };
    assert_eq!(
        pubs_of("release.yml"),
        [
            "github-release",
            "publish-ar",
            "publish-ar-cloudbuild",
            "publish-crate",
            "publish-image",
            "publish-manifest"
        ]
    );
    assert_eq!(pubs_of("assemble-multiarch-manifest.yml"), ["assemble"]);
    assert_eq!(pubs_of("semantic-release.yml"), ["release"]);
    assert!(pubs_of("test.yml").is_empty());
}

/// Negative fixtures: synthetic workflows that publish without the gate, and
/// classification mistakes, are caught; prose is not mistaken for publishing.
#[test]
fn workflow_policy_fixtures() {
    const GATE: &str = "  verify-core:\n    runs-on: x\n    steps:\n      - run: bash ci/check-core-version.sh\n      - run: bash ci/verify-published-core.sh \"${VER}\"\n";
    let wf = |jobs: &str| format!("on: workflow_dispatch\njobs:\n{GATE}{jobs}");
    let expect = |label: &str, w: &str, needle: &str| {
        let v = gated_workflow_violations(w, "verify-core");
        assert!(
            v.iter().any(|m| m.contains(needle)),
            "`{label}` not caught (want `{needle}`); got {v:?}"
        );
    };

    let good = wf("  push:\n    needs: [verify-core]\n    if: ${{ needs.verify-core.result == 'success' }}\n    runs-on: x\n    steps:\n      - run: docker push ghcr.io/noetl/server:1\n");
    assert!(
        gated_workflow_violations(&good, "verify-core").is_empty(),
        "{:?}",
        gated_workflow_violations(&good, "verify-core")
    );

    // 1. Publishes with no edge to the gate at all (the pre-#620 manifest shape).
    let ungated = wf("  push:\n    runs-on: x\n    steps:\n      - run: docker buildx imagetools create -t ghcr.io/noetl/server:latest a b\n");
    expect(
        "ungated",
        &ungated,
        "`push` publishes but does not (transitively) need verify-core",
    );
    expect(
        "ungated",
        &ungated,
        "`push` publishes although verify-core is failure",
    );

    // 2. A GitHub Release under always() with no result check.
    let always = wf("  rel:\n    needs: verify-core\n    if: ${{ always() }}\n    runs-on: x\n    steps:\n      - run: gh release create v1\n");
    expect(
        "always()",
        &always,
        "`rel`'s `if:` lacks `needs.verify-core.result == 'success'`",
    );
    expect(
        "always()",
        &always,
        "`rel` publishes although verify-core is skipped",
    );

    // 3. Only a transitive edge: one always() upstream would open it.
    let transitive = wf("  mid:\n    needs: verify-core\n    runs-on: x\n    steps:\n      - run: true\n  pub:\n    needs: mid\n    if: ${{ needs.verify-core.result == 'success' }}\n    runs-on: x\n    steps:\n      - run: cargo publish -p noetl-orchestrate-core\n");
    expect(
        "transitive",
        &transitive,
        "`pub` does not list verify-core in its own `needs`",
    );

    // 4. The gate itself weakened: missing, no content check, skippable, soft.
    let publisher = "  push:\n    needs: [verify-core]\n    if: ${{ needs.verify-core.result == 'success' }}\n    runs-on: x\n    steps:\n      - uses: softprops/action-gh-release@v2\n";
    expect(
        "no gate",
        &format!("jobs:\n{publisher}"),
        "no `verify-core` core-gate job",
    );
    let no_verify = wf(publisher).replace(
        "      - run: bash ci/verify-published-core.sh \"${VER}\"\n",
        "      - run: echo \"ci/verify-published-core.sh skipped\"\n",
    );
    expect(
        "echoed verify",
        &no_verify,
        "does not run ci/verify-published-core.sh",
    );
    let gated_gate = wf(publisher).replace(
        "  verify-core:\n    runs-on: x\n",
        "  verify-core:\n    if: ${{ vars.CORE_GATE != 'off' }}\n    runs-on: x\n",
    );
    expect("gate with if", &gated_gate, "has a job-level `if:`");
    let soft = wf(publisher).replace(
        "      - run: bash ci/verify-published-core.sh",
        "      - continue-on-error: true\n        run: bash ci/verify-published-core.sh",
    );
    expect("soft gate", &soft, "uses continue-on-error");

    // 5. A publisher that can never run is caught by the positive control.
    let never = wf("  push:\n    needs: [verify-core]\n    if: ${{ needs.verify-core.result == 'success' && vars.NEVER == 'x' }}\n    runs-on: x\n    steps:\n      - run: docker push ghcr.io/noetl/server:1\n");
    expect(
        "never",
        &never,
        "`push` never runs even with verify-core green",
    );

    // Classification.
    let f = |n: &str, c: &str| (n.to_string(), c.to_string());
    let v = workflow_policy_violations(&[f("new.yml", &good)], &[]);
    assert!(
        v.iter().any(|m| m.contains("`new.yml` is not classified")),
        "{v:?}"
    );
    let v = workflow_policy_violations(
        &[],
        &[(
            "gone.yml",
            WorkflowPolicy::Gated {
                gate: "verify-core",
            },
        )],
    );
    assert!(v.iter().any(|m| m.contains("`gone.yml`")), "{v:?}");
    let v = workflow_policy_violations(
        &[f("x.yml", &ungated)],
        &[(
            "x.yml",
            WorkflowPolicy::Gated {
                gate: "verify-core",
            },
        )],
    );
    assert!(
        v.iter().any(|m| m.starts_with("x.yml: `push` publishes")),
        "{v:?}"
    );
    // A "checks only" workflow that grows a release step.
    let sneaky = "jobs:\n  t:\n    runs-on: x\n    steps:\n      - run: cargo test\n      - uses: softprops/action-gh-release@v2\n";
    let v = workflow_policy_violations(
        &[f("t.yml", sneaky)],
        &[("t.yml", WorkflowPolicy::NotPublishing { reason: "checks" })],
    );
    assert!(
        v.iter().any(|m| m.contains("classified NotPublishing")),
        "{v:?}"
    );
    // Prose is not publishing: an echo and a shell comment that mention it.
    let prose = "jobs:\n  t:\n    runs-on: x\n    steps:\n      - run: echo \"gh release comes from release.yml\"\n      - run: |\n          # cargo publish is release.yml's job\n          cargo test\n";
    let v = workflow_policy_violations(
        &[f("t.yml", prose)],
        &[("t.yml", WorkflowPolicy::NotPublishing { reason: "checks" })],
    );
    assert!(v.is_empty(), "{v:?}");
    // Same for a server-artifact marker: an echoed `docker push` is prose...
    let echoed_push = "jobs:\n  t:\n    runs-on: x\n    steps:\n      - run: echo \"docker push ghcr.io/noetl/server:1 happens in release.yml\"\n";
    let v = workflow_policy_violations(
        &[f("t.yml", echoed_push)],
        &[("t.yml", WorkflowPolicy::NotPublishing { reason: "checks" })],
    );
    assert!(v.is_empty(), "{v:?}");
    // ...while a real `docker push` in a run: step still publishes.
    let real_push = echoed_push.replace(
        "      - run: echo \"docker push ghcr.io/noetl/server:1 happens in release.yml\"\n",
        "      - run: docker push ghcr.io/noetl/server:1\n",
    );
    assert_ne!(real_push, echoed_push, "fixture replace did not apply");
    let v = workflow_policy_violations(
        &[f("t.yml", &real_push)],
        &[("t.yml", WorkflowPolicy::NotPublishing { reason: "checks" })],
    );
    assert!(
        v.iter().any(|m| m.contains("classified NotPublishing")),
        "{v:?}"
    );
    // Labels and config are not code: markers in job/step `name:`, `id:`,
    // `env:` and `with:` values do not make a job a publisher...
    let labels = "jobs:\n  t:\n    name: Verify docker push is disabled\n    runs-on: x\n    env:\n      NOTE: gh release and cargo publish live in release.yml\n    steps:\n      - name: Verify docker push is disabled\n        id: no-docker-push\n        uses: actions/checkout@v4\n        with:\n          ref: ghcr.io/noetl/server:latest\n      - name: gcloud builds submit is not used here\n        run: cargo test\n";
    let g = workflow_graph(labels);
    assert!(!publishes_anything(&g["t"]), "code: {:?}", g["t"].code);
    let v = workflow_policy_violations(
        &[f("t.yml", labels)],
        &[("t.yml", WorkflowPolicy::NotPublishing { reason: "checks" })],
    );
    assert!(v.is_empty(), "{v:?}");
    // ...while a real `run:` or `uses:` publisher under the same labels is.
    for (from, to) in [
        (
            "        run: cargo test\n",
            "        run: docker push ghcr.io/noetl/server:1\n",
        ),
        (
            "        run: cargo test\n",
            "        run: cargo publish -p noetl-orchestrate-core\n",
        ),
        (
            "        uses: actions/checkout@v4\n",
            "        uses: docker/build-push-action@v5\n",
        ),
        (
            "        uses: actions/checkout@v4\n",
            "        uses: softprops/action-gh-release@v2\n",
        ),
    ] {
        let real = labels.replace(from, to);
        assert_ne!(real, labels, "fixture replace did not apply: {to}");
        assert!(publishes_anything(&workflow_graph(&real)["t"]), "{to}");
        let v = workflow_policy_violations(
            &[f("t.yml", &real)],
            &[("t.yml", WorkflowPolicy::NotPublishing { reason: "checks" })],
        );
        assert!(
            v.iter().any(|m| m.contains("classified NotPublishing")),
            "{to}: {v:?}"
        );
    }
    // A reusable workflow called via job-level `uses:` is code too.
    let reusable = "jobs:\n  t:\n    name: no release here\n    uses: cycjimmy/semantic-release-action/.github/workflows/x.yml@v4\n";
    assert!(publishes_anything(&workflow_graph(reusable)["t"]));
    // Exemptions need a reason and must still be true.
    let v = workflow_policy_violations(
        &[f("t.yml", prose)],
        &[("t.yml", WorkflowPolicy::Exempt { reason: " " })],
    );
    assert_eq!(v.len(), 2, "{v:?}");
}

/// What is wrong with assemble-multiarch-manifest.yml's core gate (empty =
/// OK): `verify-core` checks out the RELEASE TAG with full history, runs
/// ci/check-core-version.sh, looks the core version up (yanked or absent =>
/// fail), then runs ci/verify-published-core.sh on that exact version, all
/// from the tag's tree, ungated, never soft-failed, with no secrets; and
/// `assemble` publishes the version the gate verified.
fn assemble_gate_violations(wf: &str) -> Vec<String> {
    let jobs = jobs_of(wf);
    let job = |n: &str| jobs.iter().find(|(j, _)| j == n).map(|(_, b)| b.clone());
    let (Some(gate), Some(asm)) = (job("verify-core"), job("assemble")) else {
        return vec!["no `verify-core` / `assemble` job".to_string()];
    };
    let mut v = Vec::new();
    let steps = steps_of(&gate);
    let in_tag = |s: &str| {
        s.lines()
            .any(|l| l.trim() == "working-directory: release-src")
    };
    let checkout = steps.iter().position(|s| {
        let l: Vec<&str> = s.lines().map(str::trim).collect();
        l.contains(&"uses: actions/checkout@v4")
            && l.contains(&"ref: refs/tags/${{ steps.v.outputs.tag }}")
            && l.contains(&"path: release-src")
            && l.contains(&"fetch-depth: 0")
    });
    let check = steps.iter().position(|s| {
        in_tag(s)
            && code_lines(s)
                .iter()
                .any(|l| l == r#"run: bash "${GITHUB_WORKSPACE}/gate/ci/check-core-version.sh""#)
    });
    let lookup = steps.iter().position(|s| has_id(s, "core") && in_tag(s));
    let verify = steps.iter().position(|s| {
        in_tag(s)
            && s.contains("VER: ${{ steps.core.outputs.version }}")
            && code_lines(s).iter().any(|l| {
                l == r#"run: bash "${GITHUB_WORKSPACE}/gate/ci/verify-published-core.sh" "${VER}""#
            })
    });
    match (checkout, check, lookup, verify) {
        (Some(a), Some(b), Some(c), Some(d)) if a < b && b < c && c < d => {}
        other => v.push(format!(
            "verify-core must checkout the release tag, then run check-core-version, \
             then the `id: core` lookup, then verify-published-core on that version, \
             all in release-src (positions {other:?})"
        )),
    }
    for i in [check, lookup, verify].into_iter().flatten() {
        if let Some(c) = step_if(steps[i]) {
            v.push(format!("a verify-core check is gated: `{c}`"));
        }
    }
    if let Some(i) = lookup {
        v.extend(index_read_violations(steps[i]));
        // Absent must FAIL: this workflow never publishes the core.
        let raw: Vec<&str> = steps[i]
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .collect();
        let absent_fails = raw
            .iter()
            .position(|l| *l == r#"if [[ "${STATE}" == "live" ]]; then"#)
            .and_then(|s| {
                let branch: Vec<&str> = raw[s + 1..]
                    .iter()
                    .copied()
                    .take_while(|l| *l != "fi")
                    .collect();
                let e = branch.iter().position(|l| *l == "else")?;
                Some(
                    branch[e + 1..].contains(&"exit 1")
                        && !branch.iter().any(|l| l.contains("exit 0")),
                )
            })
            .unwrap_or(false);
        if !absent_fails {
            v.push("the lookup does not fail when the core version is not live".to_string());
        }
    }
    if gate.contains("continue-on-error") {
        v.push("verify-core uses continue-on-error".to_string());
    }
    if gate.contains("secrets.") {
        v.push("verify-core reads a secret".to_string());
    }
    if !gate.contains("version: ${{ steps.v.outputs.version }}")
        || !asm.contains("VERSION: ${{ needs.verify-core.outputs.version }}")
        || asm.contains("inputs.version")
    {
        v.push("assemble does not publish the version verify-core checked".to_string());
    }
    v
}

/// ⚠ #620 (B): the manifest publish proves the release tag's core is on
/// crates.io and matches, the same way release.yml's publish-crate does.
#[test]
fn assemble_manifest_waits_for_a_verified_core() {
    let wf = include_str!("../.github/workflows/assemble-multiarch-manifest.yml");
    let bad = assemble_gate_violations(wf);
    assert!(bad.is_empty(), "assemble-multiarch-manifest.yml: {bad:?}");
    let bad = gated_workflow_violations(wf, "verify-core");
    assert!(bad.is_empty(), "assemble-multiarch-manifest.yml: {bad:?}");
    // The workflow_dispatch inputs keep working.
    for want in [
        "      version:\n",
        "      move_latest:\n",
        "MOVE_LATEST: ${{ inputs.move_latest }}",
    ] {
        assert!(wf.contains(want), "lost `{want}`");
    }

    let mutate = |from: &str, to: &str| -> String {
        assert_eq!(
            wf.matches(from).count(),
            1,
            "fixture anchor drifted: `{from}`"
        );
        wf.replace(from, to)
    };
    let caught_gate = |label: &str, m: &str| {
        assert!(
            !assemble_gate_violations(m).is_empty(),
            "assemble mutation `{label}` not caught"
        );
    };
    let caught_graph = |label: &str, m: &str, needle: &str| {
        let v = gated_workflow_violations(m, "verify-core");
        assert!(
            v.iter().any(|x| x.contains(needle)),
            "assemble mutation `{label}` not caught (want `{needle}`): {v:?}"
        );
    };
    // The pre-#620 shape: assemble needs nothing.
    let m = mutate(
        "    needs: [verify-core]\n    if: ${{ needs.verify-core.result == 'success' }}\n",
        "",
    );
    caught_graph(
        "ungated",
        &m,
        "`assemble` publishes but does not (transitively) need verify-core",
    );
    // always() without the result check.
    let m = mutate(
        "    if: ${{ needs.verify-core.result == 'success' }}\n",
        "    if: ${{ always() }}\n",
    );
    caught_graph(
        "always()",
        &m,
        "`assemble` publishes although verify-core is failure",
    );
    // Content check swallowed, or replaced by a presence-only echo.
    let verify_run = r#"run: bash "${GITHUB_WORKSPACE}/gate/ci/verify-published-core.sh" "${VER}""#;
    caught_gate(
        "|| true",
        &mutate(verify_run, &format!("{verify_run} || true")),
    );
    caught_gate(
        "echo",
        &mutate(verify_run, r#"run: echo "already on crates.io""#),
    );
    // Checks run against the workflow ref instead of the release tag.
    caught_gate(
        "no tag ref",
        &mutate("          ref: refs/tags/${{ steps.v.outputs.tag }}\n", ""),
    );
    // An absent core accepted.
    caught_gate(
        "absent ok",
        &mutate(
            "          else\n            echo \"::error::noetl-orchestrate-core ${VER} is not on crates.io. Run release.yml for this version (its publish-crate job publishes the core) before assembling the manifest.\"\n            exit 1\n",
            "",
        ),
    );
    // Publishing the raw input rather than the verified version.
    caught_gate(
        "raw input",
        &mutate(
            "VERSION: ${{ needs.verify-core.outputs.version }}",
            "VERSION: ${{ inputs.version }}",
        ),
    );
    // A soft-failing core check.
    caught_gate(
        "continue-on-error",
        &mutate(
            "      - name: Verify the published noetl-orchestrate-core is the release tag's source\n",
            "      - name: Verify the published noetl-orchestrate-core is the release tag's source\n        continue-on-error: true\n",
        ),
    );
}
