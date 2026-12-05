#!/usr/bin/env bash
# The heavy checks for plugins/playbook-wasm: native tests (incl. worker parity
# against noetl-tools' RhaiTool, which pulls arrow/async-nats/axum/wasmtime) and
# ci/hot_reload.sh (several release wasm32 builds, zero-import check, hot reload).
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
  # shellcheck disable=SC2029  # REF and REPO_URL are meant to expand locally.
  ssh "${AMD_HOST}" "set -euo pipefail
    [ -f \"\$HOME/.cargo/env\" ] && . \"\$HOME/.cargo/env\"
    T=\$(mktemp -d /tmp/noetl-server-heavy.XXXXXX)
    trap 'rm -rf \"\$T\"' EXIT
    git clone --quiet --filter=blob:none '${REPO_URL}' \"\$T/server\"
    git -C \"\$T/server\" checkout --quiet '${REF}'
    echo \"checking \$(git -C \"\$T/server\" rev-parse HEAD) on \$(hostname)\"
    bash \"\$T/server/plugins/playbook-wasm/ci/heavy_checks.sh\""
  exit $?
fi

[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
cd "$(dirname "$0")/.."
start=$(date +%s)
cargo test --all-targets --locked
CARGO_TERM_COLOR=always ci/hot_reload.sh
echo "playbook-wasm heavy checks: PASS ($(( $(date +%s) - start ))s, $(uname -m), rustc $(rustc --version | cut -d' ' -f2))"
