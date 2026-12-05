//! Executable fixtures for `ci/check-core-version.sh` (server PR #616 review
//! r1): build scratch git repositories with a previous `v*` release tag, change
//! `orchestrate-core/`, and run the real script against them.
//!
//! A change under orchestrate-core/ must come with a STRICT SemVer increase of
//! the noetl-orchestrate-core version. "Different" is not enough: a downgrade is
//! never selected by `^x.y` consumers, and a prerelease of the same version has
//! lower precedence than the release.
//!
//! Needs `git`, `bash` and `python3` on PATH (all present on ubuntu-latest and
//! the build hosts). A missing tool fails the test instead of skipping it: a
//! guard that silently skips is a guard that cannot fail.

use std::path::Path;
use std::process::{Command, Output};

const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/ci/check-core-version.sh");

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        // Isolated from the developer's / runner's git config (signing, hooks,
        // default branch...).
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "tag.gpgsign=false",
        ])
        .args(args)
        .output()
        .expect("git is required for these fixtures");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn write_core(dir: &Path, version: &str, src: &str) {
    let core = dir.join("orchestrate-core");
    std::fs::create_dir_all(core.join("src")).unwrap();
    std::fs::write(
        core.join("Cargo.toml"),
        format!("[package]\nname = \"noetl-orchestrate-core\"\nversion = \"{version}\"\nedition = \"2021\"\n"),
    )
    .unwrap();
    std::fs::write(core.join("src/lib.rs"), src).unwrap();
}

/// A repository whose `v1.0.0` tag carries core `then`; HEAD carries core
/// `now`, with the core source changed when `changed` is set. Returns the
/// script's output, run from the repository root.
fn run(then: &str, now: &str, changed: bool) -> Output {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    git(d, &["init", "-q", "-b", "main"]);
    write_core(d, then, "pub fn parse() {}\n");
    git(d, &["add", "-A"]);
    git(d, &["commit", "-q", "-m", "release"]);
    git(d, &["tag", "v1.0.0"]);
    let src = if changed {
        "pub fn parse() { /* new dialect */ }\n"
    } else {
        "pub fn parse() {}\n"
    };
    write_core(d, now, src);
    std::fs::write(d.join("README"), "unrelated change\n").unwrap();
    git(d, &["add", "-A"]);
    git(d, &["commit", "-q", "-m", "next"]);
    exec(d)
}

fn exec(d: &Path) -> Output {
    Command::new("bash")
        .arg(SCRIPT)
        .current_dir(d)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("bash is required for these fixtures")
}

fn describe(o: &Output) -> String {
    format!(
        "exit {:?}\nstdout: {}\nstderr: {}",
        o.status.code(),
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

#[test]
fn core_changed_requires_a_strict_semver_increase() {
    // (previous release, HEAD, core source changed, script must pass)
    let cases: &[(&str, &str, bool, bool)] = &[
        // Unchanged source: any version is fine (nothing to publish).
        ("0.2.0", "0.2.0", false, true),
        // Changed source:
        ("0.2.0", "0.2.0", true, false),                  // equal
        ("0.2.0", "0.1.9", true, false),                  // downgrade
        ("0.2.0", "0.1.10", true, false),                 // downgrade, numeric not lexical
        ("0.2.0", "0.2.0-alpha.1", true, false), // prerelease of the same version sorts lower
        ("0.2.0", "0.2.0+build.2", true, false), // build metadata does not change precedence
        ("0.2.0-alpha.10", "0.2.0-alpha.2", true, false), // numeric identifiers compare numerically
        ("0.2.0-alpha.1", "0.2.0-alpha", true, false), // a shorter prefix sorts first
        ("0.2.0-beta", "0.2.0-alpha", true, false), // ASCII order of alphanumerics
        ("0.2.0-alpha", "0.2.0-1", true, false), // numeric < alphanumeric
        ("0.2.0", "0.2.1", true, true),          // patch bump
        ("0.2.0", "0.3.0", true, true),          // minor bump
        ("0.9.0", "0.10.0", true, true),         // numeric, not lexical
        ("0.2.0", "0.3.0-rc.1", true, true),     // prerelease of a HIGHER version
        ("0.2.0-rc.1", "0.2.0", true, true),     // release above its prerelease
        ("0.2.0-alpha.2", "0.2.0-alpha.10", true, true),
        ("0.2.0-alpha", "0.2.0-alpha.1", true, true),
        ("0.2.0-1", "0.2.0-alpha", true, true),
    ];
    for &(then, now, changed, pass) in cases {
        let o = run(then, now, changed);
        assert_eq!(
            o.status.success(),
            pass,
            "{then} -> {now} (core changed: {changed}) should {}:\n{}",
            if pass { "pass" } else { "FAIL" },
            describe(&o)
        );
        if !pass {
            assert!(
                String::from_utf8_lossy(&o.stdout).contains("bump noetl-orchestrate-core"),
                "{then} -> {now}: failed for the wrong reason:\n{}",
                describe(&o)
            );
        }
    }
}

/// ⚠ Strict SemVer 2.0 syntax (server PR #616 review r3). Each `now` below is
/// numerically HIGHER than 0.2.0 if parsed leniently, so a lenient parser
/// would let it pass as an increase. Invalid syntax on either side fails with
/// its own message, not the bump message.
#[test]
fn invalid_semver_syntax_is_rejected() {
    let invalid_now = [
        "01.2.3",         // leading zero, major
        "0.03.0",         // leading zero, minor
        "0.2.01",         // leading zero, patch
        "0.3.0-01",       // leading zero, numeric prerelease identifier
        "0.3.0-alpha.01", // leading zero, later numeric identifier
        "0.3.0-alpha..1", // empty identifier
        "0.3.0-",         // empty prerelease
        "0.3.0-alpha.",   // trailing empty identifier
        "0.3.0+",         // empty build metadata
        "0.3.0+build..1", // empty build identifier
        "0.3.0-alpha_1",  // character outside [0-9A-Za-z-]
        "0.3",            // missing patch
        "v0.3.0",         // prefix
        "0.3.0-\u{0661}", // non-ASCII digit
    ];
    for now in invalid_now {
        let o = run("0.2.0", now, true);
        assert!(
            !o.status.success(),
            "0.2.0 -> {now} must fail:\n{}",
            describe(&o)
        );
        assert!(
            String::from_utf8_lossy(&o.stdout).contains("invalid noetl-orchestrate-core version"),
            "0.2.0 -> {now}: failed for the wrong reason:\n{}",
            describe(&o)
        );
    }
    // An invalid version at the base tag fails the same way.
    let o = run("0.02.0", "0.3.0", true);
    assert!(!o.status.success(), "{}", describe(&o));
    assert!(
        String::from_utf8_lossy(&o.stdout).contains("invalid noetl-orchestrate-core version"),
        "{}",
        describe(&o)
    );
    // Valid edge cases stay valid: zero identifiers, hyphens, alphanumerics
    // that start with digits, and build metadata with leading zeros (allowed
    // by §10).
    for now in [
        "0.3.0-0",
        "0.3.0-0.alpha",
        "0.3.0-x-y-z.--",
        "0.3.0-0a.1",
        "0.3.0+001",
        "0.3.0-rc.1+build.007",
        "1.0.0",
    ] {
        let o = run("0.2.0", now, true);
        assert!(
            o.status.success(),
            "0.2.0 -> {now} must pass:\n{}",
            describe(&o)
        );
    }
}

/// On a tag-push release run the new tag points AT HEAD; the base must be the
/// previous release, otherwise the diff is empty and anything passes.
#[test]
fn a_tag_at_head_is_not_the_base() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    git(d, &["init", "-q", "-b", "main"]);
    write_core(d, "0.2.0", "pub fn parse() {}\n");
    git(d, &["add", "-A"]);
    git(d, &["commit", "-q", "-m", "release"]);
    git(d, &["tag", "v1.0.0"]);
    write_core(d, "0.2.0", "pub fn parse() { /* new */ }\n");
    git(d, &["add", "-A"]);
    git(d, &["commit", "-q", "-m", "next"]);
    git(d, &["tag", "v1.1.0"]);
    let o = exec(d);
    assert!(!o.status.success(), "{}", describe(&o));
    assert!(
        String::from_utf8_lossy(&o.stdout).contains("since v1.0.0"),
        "{}",
        describe(&o)
    );
}

/// No reachable release tag (a shallow checkout) is an error, not a pass.
#[test]
fn no_release_tag_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    git(d, &["init", "-q", "-b", "main"]);
    write_core(d, "0.2.0", "pub fn parse() {}\n");
    git(d, &["add", "-A"]);
    git(d, &["commit", "-q", "-m", "only"]);
    let o = exec(d);
    assert!(!o.status.success(), "{}", describe(&o));
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("no earlier v* release tag"),
        "{}",
        describe(&o)
    );
}
