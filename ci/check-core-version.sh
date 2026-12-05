#!/usr/bin/env bash
# Fail when orchestrate-core/ changed since the last release without a
# noetl-orchestrate-core version bump.
#
# ⚠ WHY (server PR #613 review r5). publish-crate skips the upload when the
# version in orchestrate-core/Cargo.toml is already on crates.io. A version
# string proves nothing about the source behind it: change the parser, forget
# the bump, and the server ships the new dialect while every CLI build keeps
# resolving the OLD crate under the same version. That is exactly the
# server/CLI dialect split the shared parser exists to remove, and nothing
# would fail. So any change under orchestrate-core/ since the last release tag
# needs a new core version.
#
# Base = the newest v* tag that is an ancestor of HEAD, ignoring tags that
# point AT HEAD (on a tag-push release run the new tag itself is HEAD). The
# comparison includes uncommitted changes, so it can be run before committing.
#
# Needs the tags in the checkout (actions/checkout with fetch-depth: 0).
# Run from the repository root. Wired into .github/workflows/test.yml and
# release.yml (publish-crate); guarded by tests/release_pipeline_guards.rs.
set -euo pipefail

CORE_DIR="orchestrate-core"
MANIFEST="${CORE_DIR}/Cargo.toml"

core_version() {
  grep -m1 -E '^version = "' | cut -d'"' -f2
}

AT_HEAD="$(git tag --points-at HEAD --list 'v*')"
BASE=""
while IFS= read -r t; do
  [[ -z "${t}" ]] && continue
  if ! grep -Fxq "${t}" <<<"${AT_HEAD}"; then
    BASE="${t}"
    break
  fi
done < <(git tag --merged HEAD --list 'v*' --sort=-v:refname)

if [[ -z "${BASE}" ]]; then
  echo "check-core-version: no earlier v* release tag is reachable from HEAD." >&2
  echo "  The checkout probably has no tags (use actions/checkout with fetch-depth: 0, or git fetch --tags)." >&2
  exit 1
fi

NOW="$(core_version < "${MANIFEST}")"
if [[ -z "${NOW}" ]]; then
  echo "check-core-version: could not read the version from ${MANIFEST}" >&2
  exit 1
fi

if ! git cat-file -e "${BASE}:${MANIFEST}" 2>/dev/null; then
  echo "check-core-version: ${MANIFEST} does not exist at ${BASE}; nothing to compare (core ${NOW})."
  exit 0
fi
THEN="$(git show "${BASE}:${MANIFEST}" | core_version)"

if git diff --quiet "${BASE}" -- "${CORE_DIR}/"; then
  echo "check-core-version: ${CORE_DIR}/ unchanged since ${BASE} (core ${NOW}); OK."
  exit 0
fi

# ⚠ A strict SemVer INCREASE, not merely "different" (server PR #616 review
# r1): from 0.2.0, a downgrade to 0.1.1 is never selected by `^0.2`
# consumers, and 0.2.0-alpha.1 has LOWER precedence than 0.2.0. Precedence per
# semver.org §11: numeric major.minor.patch, then a prerelease sorts below the
# release, prerelease identifiers compare numerically when both are numeric,
# numeric < alphanumeric, otherwise ASCII; a shorter identifier list that is a
# prefix sorts first. Build metadata (+...) is ignored.
#
# ⚠ Syntax is strict SemVer 2.0 (server PR #616 review r3): no leading zeros
# in major/minor/patch or in numeric prerelease identifiers, no empty
# identifiers (`1.2.3-alpha..1`), ASCII only. `01.2.3` or `1.2.3-01` would
# otherwise compare as 1.2.3 / numeric 1 and could pass as an "increase".
# Exit codes: 0 = NOW > THEN, 1 = not an increase, 2 = invalid syntax.
semver_gt() {
  python3 - "$1" "$2" <<'PY'
import re, sys

# The official semver.org regular expression (numbered-group form).
SEMVER = re.compile(
    r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)"
    r"(?:-((?:0|[1-9][0-9]*|[0-9]*[a-zA-Z-][0-9a-zA-Z-]*)"
    r"(?:\.(?:0|[1-9][0-9]*|[0-9]*[a-zA-Z-][0-9a-zA-Z-]*))*))?"
    r"(?:\+([0-9a-zA-Z-]+(?:\.[0-9a-zA-Z-]+)*))?",
    re.ASCII,
)

def key(v):
    m = SEMVER.fullmatch(v)
    if not m:
        print(f"check-core-version: not a valid SemVer 2.0 version: {v!r}", file=sys.stderr)
        sys.exit(2)
    core = tuple(int(x) for x in m.group(1, 2, 3))
    if m.group(4) is None:
        return core, (1,)
    ids = tuple(
        (0, int(i), "") if re.fullmatch(r"[0-9]+", i, re.ASCII) else (1, 0, i)
        for i in m.group(4).split(".")
    )
    return core, (0, ids)

now, then = key(sys.argv[1]), key(sys.argv[2])
sys.exit(0 if now > then else 1)
PY
}

set +e
semver_gt "${NOW}" "${THEN}"
GT=$?
set -e
if [[ "${GT}" -eq 2 ]]; then
  echo "::error::invalid noetl-orchestrate-core version: ${MANIFEST} says ${NOW} (at ${BASE}: ${THEN}); both must be strict SemVer 2.0 (no leading zeros, no empty identifiers)."
  exit 1
fi
if [[ "${GT}" -ne 0 && "${GT}" -ne 1 ]]; then
  echo "::error::check-core-version: the SemVer comparison itself failed (exit ${GT}; is python3 on PATH?)."
  exit 1
fi
if [[ "${GT}" -eq 1 ]]; then
  echo "::error::bump noetl-orchestrate-core: ${CORE_DIR}/ changed since ${BASE} but ${MANIFEST} says ${NOW}, which is not a SemVer increase over ${THEN}."
  echo "  crates.io versions are immutable, so the release would skip the upload (or publish a version consumers never select) and CLI builds would keep the old crate." >&2
  echo "  Changed files:" >&2
  git diff --name-only "${BASE}" -- "${CORE_DIR}/" | sed 's/^/    /' >&2
  exit 1
fi

echo "check-core-version: ${CORE_DIR}/ changed since ${BASE} and the version moved ${THEN} -> ${NOW}; OK."
