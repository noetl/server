# Agent instructions — noetl/server

## Build placement (Mount Shasta Ranch policy, owner decision 2026-11-27)

Compile where the target is native, on our own machines, not in the cloud:

- **Linux / amd64** (release binaries, `linux/amd64` images, `.deb`): the **AMD box**,
  `ssh kadyapam@10.50.0.89` (32 cores, 60 GB RAM; checkouts in `~/projects/noetl/ai-meta/repos/*`).
- **Apple Silicon** (`aarch64-apple-darwin` binaries, `linux/arm64` images for the Mac kind
  cluster): the **Mac Studio**, always through `~/.cargo-queue` (never bypass it).
- **GitHub Actions**: lightweight checks only (fmt, clippy, tests on PRs). Do not add heavy,
  multi-arch or matrix build jobs, and do not dispatch release workflows just to see whether
  something builds.
- **Google Cloud Build / Cloud Run**: no builds or deploys without the owner's explicit OK
  (this includes `gcb-build`).
- No cross-compiling: from the Mac, build Linux artifacts on the AMD box (`--remote amd`).

How (from `noetl/ops`, i.e. `ai-meta/repos/ops`):

```bash
scripts/local-build/noetl-local-build.sh --repos server,worker,cli          # native release binaries -> ~/noetl-build/out/
scripts/local-build/noetl-local-build.sh --repos server --image             # + podman image for this host's arch
scripts/local-build/noetl-local-build.sh --repos server --image --kind-load noetl   # + load into the local kind cluster
scripts/local-build/noetl-local-build.sh --repos server,worker --remote amd # on the Mac: run the Linux build on the AMD box
```

Kind deploys keep using `automation/development/noetl.yaml` (it builds native images on each host).
Full rule: noetl/ai-meta `agents/rules/build-placement.md`.

Apple Silicon / macOS release artifacts (owner decision 2026-11-28) are built on the Mac Studio, not on GitHub runners:
`noetl/ops scripts/local-build/noetl-publish-mac.sh --repo server --version X.Y.Z [--upload|--push]`. The release workflow skips
those jobs unless the repo variable `ARM_BUILDS_ON_GITHUB` is `true`.

### Heavy checks that are not in Actions: `plugins/playbook-wasm`

`plugins/playbook-wasm` (compiled playbooks, noetl/ai-meta#548) is a standalone crate whose
native tests pull the worker's `noetl-tools` graph (arrow, async-nats, axum, wasmtime) and whose
hot-reload check does several release wasm32 builds. Per the rule above that runs on the AMD box,
not in a GitHub Actions job. Run it before merging a change under `plugins/playbook-wasm/` or to the
rhai purity path (`orchestrate-core/src/catalog.rs`):

```bash
# from anywhere with ssh to the AMD box (clones the PUSHED ref into a temp dir there and removes it):
plugins/playbook-wasm/ci/heavy_checks.sh --remote amd [REF]
# or on the AMD box itself, in a checkout:
plugins/playbook-wasm/ci/heavy_checks.sh
```

It runs `cargo test --all-targets --locked`, then `ci/hot_reload.sh`, then the zero-import check of
`plugins/orchestrate` (a release `--locked` wasm32 build of the `system/orchestrate` plug-in, which
must import nothing; it links orchestrate-core without the `rhai-purity` feature, so no rhai),
and ends with a one-line `PASS`. Run it also before merging a change under `plugins/orchestrate/`
or to orchestrate-core's dependencies. The plug-in's `rust-toolchain.toml` (same channel as the root pin plus wasm32) is picked up
by rustup there; `tests/toolchain_pins.rs` fails if the two channels drift. The light part, the
orchestrate-core fixture-sync and purity tests, stays in the normal `test` job.

### Internal auth gate default stays `shadow` (noetl/noetl#84 F1)

Do not change the code default of `NOETL_INTERNAL_AUTH_MODE` (unset/unknown => `Mode::Shadow`)
ahead of the staged plan in `src/auth_gate.rs` (manifests set `enforce` -> workers send the
bearer -> credentials/keychain shadow counters at zero -> flip the default last). Local dev
needs no change.
