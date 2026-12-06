#!/usr/bin/env bash
# The heavy checks for plugins/playbook-wasm: native tests (incl. worker parity
# against noetl-tools' RhaiTool, which pulls arrow/async-nats/axum/wasmtime) and
# ci/hot_reload.sh (several release wasm32 builds, zero-import check, hot reload),
# plus plugins/orchestrate (the system/orchestrate plug-in): a release wasm32
# build that must have zero imports, then its tests (shadow_diff runs that
# build). noetl-rhai-pure 0.1.1 puts rhai in its graph
# via orchestrate-core; without rhai's `no_time` on wasm32 the module would import
# wasm-bindgen (web-time), which the worker host cannot satisfy.
#
# They run on the AMD box (MS-A2), NOT on GitHub Actions: AGENTS.md "Build
# placement" limits Actions to lightweight checks (fmt, clippy, tests on PRs).
#
#   ci/heavy_checks.sh                       run here (use this ON the AMD box)
#   ci/heavy_checks.sh --remote amd [REF]    from anywhere with ssh to the AMD box:
#                                            clone noetl/server at REF (default:
#                                            this checkout's HEAD, which must be
#                                            pushed) into a temp dir there, run
#                                            the checks, delete the temp dir
#
# Needs rustup on the host: plugins/playbook-wasm/rust-toolchain.toml pins the
# channel and adds the wasm32 target, rustup installs both on first use.
# Exit status is the checks' status; the last line is a one-line verdict.
set -euo pipefail
AMD_HOST="${AMD_HOST:-kadyapam@10.50.0.89}"
REPO_URL="${REPO_URL:-https://github.com/noetl/server.git}"

if [[ "${1:-}" == "--remote" ]]; then
  [[ "${2:-}" == "amd" ]] || { echo "usage: $0 [--remote amd [REF]]" >&2; exit 2; }
  REF="${3:-$(git rev-parse HEAD)}"
  # Shell-quoted for the remote (bash) command line, so a quote or space in
  # REF or REPO_URL stays one argument instead of breaking the command.
  q_ref=$(printf %q "$REF")
  q_url=$(printf %q "$REPO_URL")
  # shellcheck disable=SC2029  # q_ref and q_url are meant to expand locally.
  ssh "${AMD_HOST}" "set -euo pipefail
    [ -f \"\$HOME/.cargo/env\" ] && . \"\$HOME/.cargo/env\"
    T=\$(mktemp -d /tmp/noetl-server-heavy.XXXXXX)
    trap 'rm -rf \"\$T\"' EXIT
    git clone --quiet --filter=blob:none ${q_url} \"\$T/server\"
    git -C \"\$T/server\" checkout --quiet ${q_ref}
    echo \"checking \$(git -C \"\$T/server\" rev-parse HEAD) on \$(hostname)\"
    bash \"\$T/server/plugins/playbook-wasm/ci/heavy_checks.sh\""
  exit $?
fi

[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
cd "$(dirname "$0")/.."
start=$(date +%s)
cargo test --all-targets --locked
ci/hot_reload.sh
# Built from THIS directory (--manifest-path) so rustup uses this crate's
# rust-toolchain.toml, the one that provisions wasm32. CARGO_TARGET_DIR is
# unset for this crate so the output lands in plugins/orchestrate/target, the
# fixed path its tests/shadow_diff.rs loads the .wasm from (else it self-skips).
env -u CARGO_TARGET_DIR cargo build --release --target wasm32-unknown-unknown --locked --manifest-path ../orchestrate/Cargo.toml
orch_wasm="../orchestrate/target/wasm32-unknown-unknown/release/noetl_orchestrate_plugin.wasm"
python3 ci/wasm_imports.py --none "$orch_wasm" >/dev/null
echo "plugins/orchestrate wasm32: zero imports ($(wc -c < "$orch_wasm" | tr -d ' ') bytes)"
# Its native tests, incl. shadow_diff: the .wasm above run in wasmtime vs the native drive.
env -u CARGO_TARGET_DIR cargo test --locked --manifest-path ../orchestrate/Cargo.toml
echo "playbook-wasm heavy checks: PASS ($(( $(date +%s) - start ))s, $(uname -m), rustc $(rustc --version | cut -d' ' -f2))"
