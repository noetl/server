#!/usr/bin/env bash
# Usage: ci/verify-published-core.sh <version>
#
# Fail unless the noetl-orchestrate-core <version> already on crates.io was
# built from the same source as orchestrate-core/ in this checkout.
#
# ⚠ WHY (server PR #616 review r1). publish-crate skips the upload when the
# version is already on crates.io, and ci/check-core-version.sh only proves the
# version moved since the previous release tag. A version published by hand
# from commit A, followed by commit B that changes the parser without a bump,
# passes both: the server ships B while every CLI build resolves A under the
# same version — the dialect split the shared crate exists to prevent. Version
# presence is not proof of content, so compare the content.
#
# How: download the published .crate (its sha256 checked against the sparse
# index `cksum`), `cargo package` the local crate (clean tree, --no-verify), and
# `diff -r` the two unpacked trees. Removed from BOTH trees before the diff,
# at the package root only (server PR #616 review r5: `diff --exclude` matches
# a basename at any depth, so it would also hide a changed nested Cargo.toml):
#   * <root>/Cargo.toml            cargo's normalised manifest (rewritten on
#                                  package, depends on the cargo version);
#                                  Cargo.toml.orig, the manifest as written, IS
#                                  compared, and so is every nested Cargo.toml;
#   * <root>/.cargo_vcs_info.json  records the commit sha it was packaged from.
#
# Run from the repository root. Needs curl, jq, tar, sha256sum/shasum, cargo.
# Scratch files go to $RUNNER_TEMP (or a mktemp dir), never into the checkout.
# Wired into .github/workflows/release.yml (publish-crate); guarded by
# tests/release_pipeline_guards.rs and exercised offline by
# tests/verify_published_core_script.rs.
#
# Test seams (server PR #616 review r3). Unset in CI, so the production path is
# the real crates.io + a fresh `cargo package`:
#   NOETL_CRATES_INDEX_URL   sparse-index root   (default https://index.crates.io)
#   NOETL_CRATES_STATIC_URL  .crate download root (default https://static.crates.io/crates)
#   NOETL_CORE_LOCAL_CRATE   a prebuilt local .crate used INSTEAD of `cargo package`
# (The `cargo package` branch itself is exercised offline too, against a tiny
# temp workspace, in tests/verify_published_core_script.rs.)
# file:// URLs work (curl). release.yml must never set these (guard test).
set -euo pipefail

CRATE="noetl-orchestrate-core"
INDEX_URL="${NOETL_CRATES_INDEX_URL:-https://index.crates.io}"
STATIC_URL="${NOETL_CRATES_STATIC_URL:-https://static.crates.io/crates}"
VER="${1:-}"
if [[ ! "${VER}" =~ ^[0-9]+\.[0-9]+\.[0-9]+([-+][0-9A-Za-z.+-]+)?$ ]]; then
  echo "usage: $0 <version>   (got '${VER}')" >&2
  exit 2
fi

WORK="$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/verify-core.XXXXXX")"
trap 'rm -rf "${WORK}"' EXIT
mkdir -p "${WORK}/published" "${WORK}/local"

sha256() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | cut -d' ' -f1
  else
    shasum -a 256 "$1" | cut -d' ' -f1
  fi
}

# 1. The published .crate, checked against the index checksum.
curl -fsS --retry 5 --retry-delay 3 -A 'noetl-release-ci' -o "${WORK}/index" \
  "${INDEX_URL}/no/et/${CRATE}"
WANT="$(jq -r --arg v "${VER}" 'select(.vers == $v) | .cksum' "${WORK}/index")"
if [[ -z "${WANT}" ]]; then
  echo "::error::${CRATE} ${VER} is not on the crates.io sparse index; nothing to verify against."
  exit 1
fi
curl -fsS --retry 5 --retry-delay 3 -A 'noetl-release-ci' -o "${WORK}/published.crate" \
  "${STATIC_URL}/${CRATE}/${CRATE}-${VER}.crate"
GOT="$(sha256 "${WORK}/published.crate")"
if [[ "${GOT}" != "${WANT}" ]]; then
  echo "::error::downloaded ${CRATE}-${VER}.crate has sha256 ${GOT}, the index says ${WANT}; refusing to compare."
  exit 1
fi

# 2. The local crate, packaged exactly as `cargo publish` would upload it. The
#    version in orchestrate-core/Cargo.toml must be the one being verified.
LOCAL_VER="$(grep -m1 -E '^version = "' orchestrate-core/Cargo.toml | cut -d'"' -f2)"
if [[ "${LOCAL_VER}" != "${VER}" ]]; then
  echo "::error::orchestrate-core/Cargo.toml says ${LOCAL_VER}, asked to verify ${VER}."
  exit 1
fi
if [[ -n "${NOETL_CORE_LOCAL_CRATE:-}" ]]; then
  LOCAL_CRATE="${NOETL_CORE_LOCAL_CRATE}"
  echo "verify-published-core: TEST SEAM: using prebuilt ${LOCAL_CRATE} instead of cargo package." >&2
else
  cargo package -p "${CRATE}" --no-verify --quiet --target-dir "${WORK}/target"
  LOCAL_CRATE="${WORK}/target/package/${CRATE}-${VER}.crate"
fi

# 3. Unpack both (the .crate tarballs hold a single <name>-<ver>/ directory)
#    and compare.
#    Only the two root-level generated files are dropped; nothing is excluded
#    by name, so a nested Cargo.toml (or .cargo_vcs_info.json) is compared.
tar -xzf "${WORK}/published.crate" -C "${WORK}/published"
tar -xzf "${LOCAL_CRATE}" -C "${WORK}/local"
for tree in "${WORK}/published/${CRATE}-${VER}" "${WORK}/local/${CRATE}-${VER}"; do
  if [[ ! -d "${tree}" ]]; then
    echo "::error::a .crate does not hold ${CRATE}-${VER}/ (${tree#"${WORK}"/})."
    exit 1
  fi
  rm -f "${tree}/Cargo.toml" "${tree}/.cargo_vcs_info.json"
done
if ! diff -r \
  "${WORK}/published/${CRATE}-${VER}" "${WORK}/local/${CRATE}-${VER}" >"${WORK}/diff"; then
  echo "::error::core source differs from published ${VER}; bump the version in orchestrate-core/Cargo.toml."
  echo "  Differences (published vs this checkout):" >&2
  sed -e "s#${WORK}/published/#published:#g" -e "s#${WORK}/local/#local:#g" "${WORK}/diff" | head -200 >&2
  exit 1
fi
echo "verify-published-core: ${CRATE} ${VER} on crates.io matches orchestrate-core/ in this checkout."
