//! The repo has two toolchain pins: the root `rust-toolchain.toml` and the nested
//! `plugins/playbook-wasm/rust-toolchain.toml` (same pin plus the wasm32 target,
//! so only that plug-in provisions it). rustup's closest-file lookup makes the
//! nested file REPLACE the root one in that directory, so the two channels must
//! move together. This fails when only one is bumped.

fn channel(toml: &str) -> String {
    toml.lines()
        .find_map(|l| {
            let l = l.trim();
            l.strip_prefix("channel")
                .and_then(|r| r.trim_start().strip_prefix('='))
                .map(|v| v.trim().trim_matches('"').to_string())
        })
        .expect("a `channel = ...` line")
}

#[test]
fn the_playbook_wasm_pin_matches_the_root_pin() {
    let root = channel(include_str!("../rust-toolchain.toml"));
    let nested = channel(include_str!("../plugins/playbook-wasm/rust-toolchain.toml"));
    assert_eq!(
        root, nested,
        "plugins/playbook-wasm/rust-toolchain.toml must pin the same channel as the root rust-toolchain.toml"
    );
}

#[test]
fn only_the_playbook_wasm_pin_names_the_wasm32_target() {
    assert!(
        !include_str!("../rust-toolchain.toml").contains("wasm32"),
        "the root toolchain must not provision wasm32 for every build"
    );
    assert!(include_str!("../plugins/playbook-wasm/rust-toolchain.toml")
        .contains("wasm32-unknown-unknown"));
}
