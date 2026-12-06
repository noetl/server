#!/usr/bin/env bash
# Compile two versions of examples/sum to WASM, prove an impure playbook does
# not compile, prove parser warnings are printed (and fail the build only under
# NOETL_PBC_STRICT=1), then run the hot-reload host test (noetl/ai-meta#548
# Phase 3).
# Also: a pure-rhai playbook compiles to a module with ZERO imports, and a
# rhai step that calls a host-only function (http_get) is refused.
set -euo pipefail
cd "$(dirname "$0")/.."
OUT=${OUT:-$PWD/target/pbc}; mkdir -p "$OUT"
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$PWD/target}
# The greps below match cargo's plain "warning: ..." text. CI sets CARGO_TERM_COLOR=always,
# which wraps "warning" in ANSI codes and made them miss; keep the output plain here.
export CARGO_TERM_COLOR=never
build() {  # build <yaml> <out.wasm>
  NOETL_PBC_PLAYBOOK="$PWD/$1" cargo build -q --release --target wasm32-unknown-unknown
  cp "$CARGO_TARGET_DIR/wasm32-unknown-unknown/release/noetl_playbook_wasm.wasm" "$2"
  echo "compiled $1 -> $2 ($(wc -c < "$2" | tr -d ' ') bytes, sha256 $(shasum -a 256 "$2" | cut -c1-16)…)"
}
build examples/sum.yaml "$OUT/sum_v1.wasm"
build examples/sum_v2.yaml "$OUT/sum_v2.wasm"
refuse() {  # refuse <yaml>: build.rs must fail it (impure, or refused by the shared parser)
  local log="$OUT/$(basename "$1" .yaml).log"
  if NOETL_PBC_PLAYBOOK="$PWD/$1" cargo build -q --release --target wasm32-unknown-unknown 2> "$log"; then
    echo "FAIL: $1 compiled"; exit 1
  fi
  grep -q "cannot be compiled to WASM: " "$log" || { echo "FAIL: $1 failed for another reason"; cat "$log"; exit 1; }
  grep -o "cannot be compiled to WASM: .*" "$log" | head -1 | sed "s|^|$1 refused as expected: |"
}
refuse examples/impure.yaml
refuse examples/nonfinite.yaml
refuse examples/target_shaped.yaml
# Parser warnings (noetl/server#621): a pure playbook with a `whne` typo
# compiles by default and the build prints the unknown-key warning (no -q, so
# cargo shows build-script warnings; the playbook path differs from the last
# build, so build.rs reruns); NOETL_PBC_STRICT=1 refuses it.
TYPO=examples/warnings/typo_whne.yaml
WARN="unknown_key at workflow\[0\]\.next\.arcs\[0\]\.whne"
log="$OUT/typo_whne.log"
if ! env -u NOETL_PBC_STRICT NOETL_PBC_PLAYBOOK="$PWD/$TYPO" \
    cargo build --release --target wasm32-unknown-unknown 2> "$log"; then
  echo "FAIL: $TYPO did not compile by default"; cat "$log"; exit 1
fi
grep -q "warning: .*$WARN" "$log" || { echo "FAIL: $TYPO: no unknown_key warning"; cat "$log"; exit 1; }
grep -o "$WARN.*" "$log" | head -1 | sed "s|^|$TYPO compiled with warning: |"
log="$OUT/typo_whne_strict.log"
if NOETL_PBC_STRICT=1 NOETL_PBC_PLAYBOOK="$PWD/$TYPO" \
    cargo build -q --release --target wasm32-unknown-unknown 2> "$log"; then
  echo "FAIL: $TYPO compiled under NOETL_PBC_STRICT=1"; exit 1
fi
grep -q "cannot be compiled to WASM (NOETL_PBC_STRICT): " "$log" && grep -q "$WARN" "$log" \
  || { echo "FAIL: $TYPO strict build failed for another reason"; cat "$log"; exit 1; }
echo "$TYPO refused under NOETL_PBC_STRICT=1 as expected"
build examples/pure_rhai.yaml "$OUT/pure_rhai.wasm"
python3 ci/wasm_imports.py --none "$OUT/pure_rhai.wasm"
refuse examples/impure_rhai.yaml
# Pure playbooks that fail at run time: `run` must trap (a step failure), not
# return {"error": ...} bytes the worker would report as success.
build examples/failing/throw_rhai.yaml "$OUT/throw_rhai.wasm"
python3 ci/wasm_imports.py --none "$OUT/throw_rhai.wasm"
build examples/failing/loop_forever.yaml "$OUT/loop_forever.wasm"
build examples/failing/grow_forever.yaml "$OUT/grow_forever.wasm"
python3 ci/wasm_imports.py --none "$OUT/grow_forever.wasm"
PBC_V1="$OUT/sum_v1.wasm" PBC_V2="$OUT/sum_v2.wasm" PBC_RHAI="$OUT/pure_rhai.wasm" \
  PBC_THROW="$OUT/throw_rhai.wasm" PBC_LOOP="$OUT/loop_forever.wasm" \
  PBC_GROW="$OUT/grow_forever.wasm" \
  cargo test -q --test hot_reload -- --nocapture
