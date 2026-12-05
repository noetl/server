//! Compile step: validate the playbook and embed it. A playbook that the shared
//! parser refuses, or that is not pure (RFC §7.2), fails the BUILD, so neither
//! an invalid nor an impure module can exist. Parser warnings (unknown keys,
//! ignored fields) are printed as cargo warnings and, by default, do not fail
//! the build.
//!
//! Opt-in strict mode: with `NOETL_PBC_STRICT=1` (or `true`), any parser
//! warning fails the build with "cannot be compiled to WASM (NOETL_PBC_STRICT)"
//! and the list of warnings, so a typo such as `next.arcs[].whne` cannot become
//! an unconditional transition in a module (noetl/server#621).
use std::{env, fs, path::PathBuf};

fn main() {
    let src = env::var("NOETL_PBC_PLAYBOOK").unwrap_or_else(|_| {
        format!(
            "{}/examples/sum.yaml",
            env::var("CARGO_MANIFEST_DIR").unwrap()
        )
    });
    println!("cargo:rerun-if-env-changed=NOETL_PBC_PLAYBOOK");
    println!("cargo:rerun-if-env-changed=NOETL_PBC_STRICT");
    println!("cargo:rerun-if-changed={src}");
    let strict = env::var("NOETL_PBC_STRICT")
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true"))
        .unwrap_or(false);
    let yaml = fs::read_to_string(&src).unwrap_or_else(|e| panic!("{src}: {e}"));
    // The shared parser (what the server runs), then purity: a playbook the
    // server would refuse, or one that is not pure, fails the build. Parser
    // warnings are printed as cargo warnings; they fail the build only in
    // strict mode (review r14, noetl/server#621).
    let compiled = noetl_orchestrate_core::catalog::compile_check(&yaml)
        .unwrap_or_else(|e| panic!("{src} cannot be compiled to WASM: {e}"));
    let warnings: Vec<String> = compiled
        .warnings
        .iter()
        .map(|w| format!("{} at {}: {}", w.rule, w.path, w.message).replace(['\r', '\n'], " "))
        .collect();
    for w in &warnings {
        println!("cargo:warning={src}: {w}");
    }
    if strict && !warnings.is_empty() {
        panic!(
            "{src} cannot be compiled to WASM (NOETL_PBC_STRICT): {} parser warning(s):\n  {}",
            warnings.len(),
            warnings.join("\n  ")
        );
    }
    let value = compiled.value;
    let digest = noetl_orchestrate_core::dsl::digest(&value);
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    fs::write(
        out.join("playbook.json"),
        noetl_orchestrate_core::dsl::canonical_json(&value),
    )
    .unwrap();
    fs::write(out.join("digest.txt"), &digest).unwrap();
}
