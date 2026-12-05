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

/// The lines of a job that are CODE: comment lines and `echo` prose dropped.
///
/// ⚠ The tag-authoritative comment in `verify-version` literally contains the
/// words "cargo publish", and publish-crate's skip step `echo`es "...forbid
/// cargo publish". Matching prose classified those jobs as publishers.
/// Comments and log lines are not code — this repo has paid for that lesson
/// more than once.
fn code_lines(body: &str) -> Vec<&str> {
    body.lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#'))
        .filter(|l| !l.starts_with("echo ") && !l.starts_with("run: echo "))
        .collect()
}

/// Every `cargo publish` invocation in a job's code, as the text from
/// `cargo publish` to the end of its line.
fn cargo_publishes(body: &str) -> Vec<String> {
    code_lines(body)
        .into_iter()
        .filter_map(|l| l.find("cargo publish").map(|i| l[i..].to_string()))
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
    let root = include_str!("../Cargo.toml");
    members
        .into_iter()
        .filter(|(name, dir, manifest)| {
            assert!(
                root.contains(&format!("\"{dir}\"")),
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
        .filter(|(_, b)| {
            let code = code_lines(b).join("\n");
            let publishes_server = cargo_publishes(b)
                .iter()
                .any(|inv| published_package(inv).is_none_or(|p| !members.contains(&p.as_str())));
            publishes_server
                || code.contains("docker/build-push-action")
                // `gcloud builds submit --no-source` uploads no tree and compiles
                // nothing (publish-ar copies the already-stamped GHCR image), so
                // there is nothing for it to stamp.
                || (code.contains("gcloud builds submit") && !code.contains("--no-source"))
        })
        .collect();
    assert!(
        !builders.is_empty(),
        "no server-artifact job found in release.yml — the detector is \
         matching nothing, which would make this guard vacuously green"
    );

    for (job, b) in &builders {
        assert!(
            code_lines(b).join("\n").contains("ci/stamp-version.sh"),
            "release.yml job `{job}` builds or publishes a server artifact but \
             never runs ci/stamp-version.sh. The artifact would ship carrying \
             the version in the committed Cargo.toml floor, which is stale by \
             design since the bot stopped pushing to main."
        );
    }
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
        for inv in cargo_publishes(&b) {
            seen += 1;
            assert!(
                !inv.contains("--allow-dirty"),
                "release.yml job `{job}` runs `{inv}`. Publish from a clean \
                 checkout instead of disabling cargo's dirty-tree check."
            );
        }
    }
    assert!(
        seen > 0,
        "found no `cargo publish` in release.yml — this guard is vacuously green"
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
