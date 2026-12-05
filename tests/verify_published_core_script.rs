//! Offline behaviour tests for `ci/verify-published-core.sh` (server PR #616
//! review r3).
//!
//! The script is the content check behind publish-crate's "already on
//! crates.io" skip and its publish-race recovery. A string-shape test cannot
//! tell an early `exit 0` or a broken comparison from the real thing, so these
//! run the REAL script against temp fixtures: a sparse-index file and a
//! `.crate` archive served through `file://` URLs, plus a prebuilt local
//! `.crate` in place of `cargo package`, all through the script's documented
//! test seams (`NOETL_CRATES_INDEX_URL`, `NOETL_CRATES_STATIC_URL`,
//! `NOETL_CORE_LOCAL_CRATE`; release.yml never sets them, see
//! tests/release_pipeline_guards.rs).
//!
//! The `real_cargo_package_*` tests (review r5) drop the prebuilt-crate seam
//! and run the script's real `cargo package` branch on a tiny temp git
//! workspace, offline, with the cargo that runs the tests.
//!
//! Needs `bash`, `curl`, `jq`, `tar`, `git` and `sha256sum` or `shasum` on
//! PATH (all present on ubuntu-latest and the build hosts). A missing tool fails the test
//! instead of skipping it: a guard that silently skips cannot fail.

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/ci/verify-published-core.sh");
const CRATE: &str = "noetl-orchestrate-core";
const VER: &str = "0.2.0";

/// The files of one packaged crate, as `cargo package` lays them out.
#[derive(Clone)]
struct Pkg(Vec<(&'static str, String)>);

impl Pkg {
    fn base() -> Self {
        Pkg(vec![
            (
                "Cargo.toml",
                format!(
                    "# normalised by cargo\n[package]\nedition = \"2021\"\nname = \"{CRATE}\"\nversion = \"{VER}\"\n"
                ),
            ),
            (
                "Cargo.toml.orig",
                format!("[package]\nname = \"{CRATE}\"\nversion = \"{VER}\"\nedition = \"2021\"\n"),
            ),
            (
                ".cargo_vcs_info.json",
                "{\"git\":{\"sha1\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"},\"path_in_vcs\":\"orchestrate-core\"}\n".into(),
            ),
            ("Cargo.lock", "version = 3\n".into()),
            ("src/lib.rs", "pub fn parse() {}\n".into()),
            ("src/parse.rs", "pub fn validate() {}\n".into()),
        ])
    }

    fn with(mut self, name: &'static str, body: &str) -> Self {
        match self.0.iter_mut().find(|(n, _)| *n == name) {
            Some(f) => f.1 = body.to_string(),
            None => self.0.push((name, body.to_string())),
        }
        self
    }

    fn without(mut self, name: &str) -> Self {
        self.0.retain(|(n, _)| *n != name);
        self
    }

    /// Write `<CRATE>-<VER>/...` under a scratch dir and tar.gz it to `out`.
    fn archive(&self, scratch: &Path, out: &Path) {
        let top = format!("{CRATE}-{VER}");
        let root = scratch.join(&top);
        for (name, body) in &self.0 {
            let p = root.join(name);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        }
        std::fs::create_dir_all(out.parent().unwrap()).unwrap();
        let st = Command::new("tar")
            .env("COPYFILE_DISABLE", "1") // no macOS ._ files
            .arg("-czf")
            .arg(out)
            .arg("-C")
            .arg(scratch)
            .arg(&top)
            .status()
            .expect("tar is required for these fixtures");
        assert!(st.success(), "tar failed building {}", out.display());
    }
}

fn sha256_hex(p: &Path) -> String {
    hex::encode(Sha256::digest(std::fs::read(p).unwrap()))
}

struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    index: PathBuf,
    statik: PathBuf,
    local_crate: PathBuf,
    runner_temp: PathBuf,
}

/// What the index lists for the published crate.
enum Index {
    /// The published archive's real sha256.
    Correct,
    /// A different (well-formed) checksum.
    WrongChecksum,
    /// Only an older version; `VER` is missing.
    Missing,
}

/// `published` goes to the fake static.crates.io, `local` stands in for
/// `cargo package` of this checkout, whose orchestrate-core/Cargo.toml says
/// `checkout_ver`.
fn fixture(published: &Pkg, local: &Pkg, index: Index, checkout_ver: &str) -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let t = tmp.path().to_path_buf();
    let root = t.join("checkout");
    std::fs::create_dir_all(root.join("orchestrate-core")).unwrap();
    std::fs::write(
        root.join("orchestrate-core/Cargo.toml"),
        format!(
            "[package]\nname = \"{CRATE}\"\nversion = \"{checkout_ver}\"\nedition = \"2021\"\n"
        ),
    )
    .unwrap();

    let statik = t.join("static");
    let published_crate = statik.join(CRATE).join(format!("{CRATE}-{VER}.crate"));
    published.archive(&t.join("scratch-published"), &published_crate);
    let local_crate = t.join("local").join(format!("{CRATE}-{VER}.crate"));
    local.archive(&t.join("scratch-local"), &local_crate);

    let real = sha256_hex(&published_crate);
    let older = format!(
        "{{\"name\":\"{CRATE}\",\"vers\":\"0.1.0\",\"deps\":[],\"cksum\":\"{}\",\"features\":{{}},\"yanked\":false}}\n",
        "1".repeat(64)
    );
    let entry = |ck: &str| {
        format!(
            "{{\"name\":\"{CRATE}\",\"vers\":\"{VER}\",\"deps\":[],\"cksum\":\"{ck}\",\"features\":{{}},\"yanked\":false}}\n"
        )
    };
    let lines = match index {
        Index::Correct => format!("{older}{}", entry(&real)),
        Index::WrongChecksum => format!("{older}{}", entry(&"0".repeat(64))),
        Index::Missing => older,
    };
    let index_dir = t.join("index");
    let index_file = index_dir.join("no/et").join(CRATE);
    std::fs::create_dir_all(index_file.parent().unwrap()).unwrap();
    std::fs::write(index_file, lines).unwrap();

    let runner_temp = t.join("runner-temp");
    std::fs::create_dir_all(&runner_temp).unwrap();
    Fixture {
        _tmp: tmp,
        root,
        index: index_dir,
        statik,
        local_crate,
        runner_temp,
    }
}

fn url(p: &Path) -> String {
    format!("file://{}", p.display())
}

fn exec(f: &Fixture, ver: &str) -> Output {
    Command::new("bash")
        .arg(SCRIPT)
        .arg(ver)
        .current_dir(&f.root)
        .env("NOETL_CRATES_INDEX_URL", url(&f.index))
        .env("NOETL_CRATES_STATIC_URL", url(&f.statik))
        .env("NOETL_CORE_LOCAL_CRATE", &f.local_crate)
        .env("RUNNER_TEMP", &f.runner_temp)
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

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// Every run must actually go through the seam (not a real `cargo package`)
/// and leave nothing behind in the scratch dir (the EXIT trap).
fn ran_through_seam(f: &Fixture, o: &Output) {
    assert!(
        stderr(o).contains("TEST SEAM: using prebuilt"),
        "the run did not use the prebuilt local crate:\n{}",
        describe(o)
    );
    let left: Vec<_> = std::fs::read_dir(&f.runner_temp).unwrap().collect();
    assert!(
        left.is_empty(),
        "scratch files left in RUNNER_TEMP: {left:?}"
    );
}

fn assert_differs(o: &Output, file: &str) {
    assert_eq!(o.status.code(), Some(1), "{}", describe(o));
    assert!(
        stdout(o).contains(&format!(
            "core source differs from published {VER}; bump the version"
        )),
        "{}",
        describe(o)
    );
    assert!(
        stderr(o).contains(file),
        "the diff output does not name {file}:\n{}",
        describe(o)
    );
}

#[test]
fn equal_content_passes() {
    let f = fixture(&Pkg::base(), &Pkg::base(), Index::Correct, VER);
    let o = exec(&f, VER);
    assert_eq!(o.status.code(), Some(0), "{}", describe(&o));
    assert!(
        stdout(&o).contains(&format!("{CRATE} {VER} on crates.io matches")),
        "{}",
        describe(&o)
    );
    ran_through_seam(&f, &o);
}

#[test]
fn changed_source_fails() {
    let local = Pkg::base().with("src/lib.rs", "pub fn parse() { /* new dialect */ }\n");
    let f = fixture(&Pkg::base(), &local, Index::Correct, VER);
    let o = exec(&f, VER);
    assert_differs(&o, "src/lib.rs");
    ran_through_seam(&f, &o);
}

#[test]
fn added_or_removed_files_fail() {
    let added = Pkg::base().with("src/router.rs", "pub fn route() {}\n");
    let f = fixture(&Pkg::base(), &added, Index::Correct, VER);
    let o = exec(&f, VER);
    assert_differs(&o, "router.rs");

    let removed = Pkg::base().without("src/parse.rs");
    let f = fixture(&Pkg::base(), &removed, Index::Correct, VER);
    let o = exec(&f, VER);
    assert_differs(&o, "parse.rs");
}

#[test]
fn checksum_mismatch_fails_before_comparing() {
    // Identical content: only the checksum is wrong, so a pass here would mean
    // the checksum is not checked.
    let f = fixture(&Pkg::base(), &Pkg::base(), Index::WrongChecksum, VER);
    let o = exec(&f, VER);
    assert_eq!(o.status.code(), Some(1), "{}", describe(&o));
    assert!(
        stdout(&o).contains("refusing to compare"),
        "{}",
        describe(&o)
    );
    assert!(!stdout(&o).contains("matches"), "{}", describe(&o));
}

#[test]
fn missing_version_fails() {
    let f = fixture(&Pkg::base(), &Pkg::base(), Index::Missing, VER);
    let o = exec(&f, VER);
    assert_eq!(o.status.code(), Some(1), "{}", describe(&o));
    assert!(
        stdout(&o).contains("is not on the crates.io sparse index"),
        "{}",
        describe(&o)
    );
}

#[test]
fn missing_archive_fails() {
    let f = fixture(&Pkg::base(), &Pkg::base(), Index::Correct, VER);
    std::fs::remove_file(f.statik.join(CRATE).join(format!("{CRATE}-{VER}.crate"))).unwrap();
    let o = exec(&f, VER);
    assert_ne!(o.status.code(), Some(0), "{}", describe(&o));
    assert!(!stdout(&o).contains("matches"), "{}", describe(&o));
}

/// Only cargo's normalised Cargo.toml and .cargo_vcs_info.json (commit sha)
/// may differ; Cargo.toml.orig and Cargo.lock ARE compared.
#[test]
fn manifest_only_differences() {
    let local = Pkg::base()
        .with(
            "Cargo.toml",
            &format!("# normalised by a newer cargo\n[package]\nname = \"{CRATE}\"\nversion = \"{VER}\"\nedition = \"2021\"\nreadme = false\n"),
        )
        .with(
            ".cargo_vcs_info.json",
            "{\"git\":{\"sha1\":\"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\"},\"path_in_vcs\":\"orchestrate-core\"}\n",
        );
    let f = fixture(&Pkg::base(), &local, Index::Correct, VER);
    let o = exec(&f, VER);
    assert_eq!(
        o.status.code(),
        Some(0),
        "normalised Cargo.toml / .cargo_vcs_info.json differences must be ignored:\n{}",
        describe(&o)
    );

    let orig = Pkg::base().with(
        "Cargo.toml.orig",
        &format!("[package]\nname = \"{CRATE}\"\nversion = \"{VER}\"\nedition = \"2021\"\n\n[features]\nmcp = []\n"),
    );
    let f = fixture(&Pkg::base(), &orig, Index::Correct, VER);
    assert_differs(&exec(&f, VER), "Cargo.toml.orig");

    let lock = Pkg::base().with("Cargo.lock", "version = 4\n");
    let f = fixture(&Pkg::base(), &lock, Index::Correct, VER);
    assert_differs(&exec(&f, VER), "Cargo.lock");

    // Ignored manifest differences do not mask a real source change.
    let both = local.with("src/lib.rs", "pub fn parse() { /* new */ }\n");
    let f = fixture(&Pkg::base(), &both, Index::Correct, VER);
    assert_differs(&exec(&f, VER), "src/lib.rs");
}

/// #616 r5: only the ROOT generated Cargo.toml / .cargo_vcs_info.json are
/// dropped. `diff --exclude=Cargo.toml` used to hide every file of that name
/// at any depth, so a changed nested manifest (e.g. a test fixture crate, or
/// anything a hand publish slipped in) passed as "same content".
#[test]
fn nested_manifests_are_compared() {
    let published = Pkg::base()
        .with(
            "tests/fixture/Cargo.toml",
            "[package]\nname = \"fixture\"\n",
        )
        .with("tests/fixture/.cargo_vcs_info.json", "{}\n");
    let f = fixture(&published, &published, Index::Correct, VER);
    let o = exec(&f, VER);
    assert_eq!(o.status.code(), Some(0), "{}", describe(&o));

    let changed = published.clone().with(
        "tests/fixture/Cargo.toml",
        "[package]\nname = \"fixture\"\n\n[features]\nmcp = []\n",
    );
    let f = fixture(&published, &changed, Index::Correct, VER);
    let o = exec(&f, VER);
    assert_differs(&o, "tests/fixture/Cargo.toml");
    ran_through_seam(&f, &o);

    let vcs = published
        .clone()
        .with("tests/fixture/.cargo_vcs_info.json", "{\"changed\":1}\n");
    let f = fixture(&published, &vcs, Index::Correct, VER);
    assert_differs(&exec(&f, VER), "tests/fixture/.cargo_vcs_info.json");

    // Present on one side only: still a difference.
    let f = fixture(&published, &Pkg::base(), Index::Correct, VER);
    assert_differs(&exec(&f, VER), "tests");
}

/// A .crate whose top directory is not `<CRATE>-<VER>/` cannot be compared.
#[test]
fn archive_without_the_expected_top_directory_fails() {
    let f = fixture(&Pkg::base(), &Pkg::base(), Index::Correct, VER);
    // Re-pack the local crate under a different top directory.
    let scratch = f.root.parent().unwrap().join("scratch-wrong-top");
    let top = scratch.join("something-else");
    std::fs::create_dir_all(top.join("src")).unwrap();
    std::fs::write(top.join("src/lib.rs"), "pub fn parse() {}\n").unwrap();
    let st = Command::new("tar")
        .env("COPYFILE_DISABLE", "1")
        .arg("-czf")
        .arg(&f.local_crate)
        .arg("-C")
        .arg(&scratch)
        .arg("something-else")
        .status()
        .unwrap();
    assert!(st.success());
    let o = exec(&f, VER);
    assert_eq!(o.status.code(), Some(1), "{}", describe(&o));
    assert!(
        stdout(&o).contains(&format!("a .crate does not hold {CRATE}-{VER}/")),
        "{}",
        describe(&o)
    );
    assert!(!stdout(&o).contains("matches"), "{}", describe(&o));
}

// ---------------------------------------------------------------------------
// The real `cargo package` branch (#616 r5). No NOETL_CORE_LOCAL_CRATE: the
// script packages a tiny temp workspace (a git repo, so cargo also writes
// .cargo_vcs_info.json) with the same cargo that runs these tests, offline.
// The "published" .crate is produced the same way from an earlier commit and
// served through file:// index/static URLs.
// ---------------------------------------------------------------------------

fn run_ok(cmd: &mut Command) {
    let o = cmd.output().expect("failed to spawn");
    assert!(o.status.success(), "{cmd:?}\n{}", describe(&o));
}

fn git(dir: &Path, args: &[&str]) {
    run_ok(
        Command::new("git")
            .args([
                "-c",
                "user.name=verify-core-test",
                "-c",
                "user.email=verify-core-test@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args)
            .current_dir(dir),
    );
}

/// The cargo running this test, first on PATH, plus an offline, isolated env.
fn cargo_env(cmd: &mut Command) -> &mut Command {
    let cargo = PathBuf::from(env!("CARGO"));
    let mut path = vec![cargo.parent().unwrap().to_path_buf()];
    path.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    cmd.env("PATH", std::env::join_paths(path).unwrap())
        .env("CARGO_NET_OFFLINE", "true")
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_TARGET_DIR")
        .env_remove("NOETL_CORE_LOCAL_CRATE")
}

struct Workspace {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    index: PathBuf,
    statik: PathBuf,
    runner_temp: PathBuf,
}

fn write(p: &Path, body: &str) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, body).unwrap();
}

/// A git workspace with orchestrate-core/ = `<CRATE>` `VER` (no dependencies,
/// so packaging needs no registry), packaged once and "published".
fn workspace() -> Workspace {
    let tmp = tempfile::tempdir().unwrap();
    let t = tmp.path().to_path_buf();
    let root = t.join("checkout");
    write(
        &root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"orchestrate-core\"]\nresolver = \"2\"\n",
    );
    write(
        &root.join("orchestrate-core/Cargo.toml"),
        &format!(
            "[package]\nname = \"{CRATE}\"\nversion = \"{VER}\"\nedition = \"2021\"\n\
             description = \"verify-published-core test crate\"\nlicense = \"MIT\"\n"
        ),
    );
    write(
        &root.join("orchestrate-core/src/lib.rs"),
        "pub mod parse;\n",
    );
    write(
        &root.join("orchestrate-core/src/parse.rs"),
        "pub fn validate() {}\n",
    );
    write(&root.join(".gitignore"), "/target\n");
    git(&root, &["init", "-q"]);
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-q", "-m", "published"]);

    let target = t.join("publish-target");
    run_ok(
        cargo_env(&mut Command::new("cargo"))
            .args([
                "package",
                "-p",
                CRATE,
                "--no-verify",
                "--quiet",
                "--target-dir",
            ])
            .arg(&target)
            .current_dir(&root),
    );
    let statik = t.join("static");
    let published = statik.join(CRATE).join(format!("{CRATE}-{VER}.crate"));
    std::fs::create_dir_all(published.parent().unwrap()).unwrap();
    std::fs::copy(
        target.join("package").join(format!("{CRATE}-{VER}.crate")),
        &published,
    )
    .unwrap();
    let index = t.join("index");
    write(
        &index.join("no/et").join(CRATE),
        &format!(
            "{{\"name\":\"{CRATE}\",\"vers\":\"{VER}\",\"deps\":[],\"cksum\":\"{}\",\"features\":{{}},\"yanked\":false}}\n",
            sha256_hex(&published)
        ),
    );
    let runner_temp = t.join("runner-temp");
    std::fs::create_dir_all(&runner_temp).unwrap();
    Workspace {
        _tmp: tmp,
        root,
        index,
        statik,
        runner_temp,
    }
}

fn exec_real(w: &Workspace) -> Output {
    cargo_env(&mut Command::new("bash"))
        .arg(SCRIPT)
        .arg(VER)
        .current_dir(&w.root)
        .env("NOETL_CRATES_INDEX_URL", url(&w.index))
        .env("NOETL_CRATES_STATIC_URL", url(&w.statik))
        .env("RUNNER_TEMP", &w.runner_temp)
        .output()
        .expect("bash is required for these fixtures")
}

fn ran_cargo_package(w: &Workspace, o: &Output) {
    assert!(
        !stderr(o).contains("TEST SEAM"),
        "the run used the prebuilt-crate seam instead of cargo package:\n{}",
        describe(o)
    );
    let left: Vec<_> = std::fs::read_dir(&w.runner_temp).unwrap().collect();
    assert!(
        left.is_empty(),
        "scratch files left in RUNNER_TEMP: {left:?}"
    );
    assert!(
        !w.root.join("target").exists(),
        "cargo package wrote into the checkout instead of the scratch dir"
    );
}

#[test]
fn real_cargo_package_same_source_passes_across_commits() {
    let w = workspace();
    // A later commit that does not touch the crate: .cargo_vcs_info.json now
    // records another sha, which must be ignored.
    write(&w.root.join("README.md"), "unrelated\n");
    git(&w.root, &["add", "-A"]);
    git(&w.root, &["commit", "-q", "-m", "unrelated"]);
    let o = exec_real(&w);
    assert_eq!(o.status.code(), Some(0), "{}", describe(&o));
    assert!(
        stdout(&o).contains(&format!("{CRATE} {VER} on crates.io matches")),
        "{}",
        describe(&o)
    );
    ran_cargo_package(&w, &o);
}

#[test]
fn real_cargo_package_changed_source_fails() {
    let w = workspace();
    write(
        &w.root.join("orchestrate-core/src/parse.rs"),
        "pub fn validate() { /* new dialect, no version bump */ }\n",
    );
    git(
        &w.root,
        &["commit", "-q", "-am", "parser change without a bump"],
    );
    let o = exec_real(&w);
    assert_differs(&o, "src/parse.rs");
    ran_cargo_package(&w, &o);
}

#[test]
fn real_cargo_package_changed_manifest_fails() {
    let w = workspace();
    let m = w.root.join("orchestrate-core/Cargo.toml");
    let body = std::fs::read_to_string(&m).unwrap();
    write(&m, &format!("{body}\n[features]\nmcp = []\n"));
    git(&w.root, &["commit", "-q", "-am", "feature without a bump"]);
    let o = exec_real(&w);
    assert_differs(&o, "Cargo.toml.orig");
    ran_cargo_package(&w, &o);
}

#[test]
fn checkout_version_must_match_the_verified_version() {
    let f = fixture(&Pkg::base(), &Pkg::base(), Index::Correct, "0.2.1");
    let o = exec(&f, VER);
    assert_eq!(o.status.code(), Some(1), "{}", describe(&o));
    assert!(
        stdout(&o).contains("orchestrate-core/Cargo.toml says 0.2.1, asked to verify 0.2.0"),
        "{}",
        describe(&o)
    );
}

#[test]
fn malformed_version_argument_is_a_usage_error() {
    let f = fixture(&Pkg::base(), &Pkg::base(), Index::Correct, VER);
    for bad in ["", "0.2", "v0.2.0", "0.2.0; rm -rf /"] {
        let o = exec(&f, bad);
        assert_eq!(o.status.code(), Some(2), "`{bad}`:\n{}", describe(&o));
    }
}
