# NoETL Server (`noetl-server`)

Control-plane executable for distributed NoETL orchestration.

## Distribution Channels

- **Crates.io**: `noetl-server`
- **Container image**: recommended primary runtime channel (GHCR/GCR)
- **Cloud Build**: recommended for image builds and GKE deploy pipelines

## Release Checklist

1. Bump `version` in `Cargo.toml`.
2. Build and verify:
   - `cargo build --release`
3. Publish crate:
   - `cargo publish`
4. Build and push container image (`server`):
   - via Cloud Build or GitHub Actions.
5. Deploy image to target cluster and validate health endpoints.

## Notes

- This binary is typically deployed in Kubernetes; container distribution is the operational channel.
- Keep crate and container tags aligned to the same semantic version (`vX.Y.Z`).

## Internal auth gate (`NOETL_INTERNAL_AUTH_MODE`)

The credentials, keychain and `/api/internal/*` route groups carry a router-level bearer gate
(`src/auth_gate.rs`). Modes: `shadow` (default: check and count in
`noetl_internal_auth_total{group,outcome,mode}`, reject nothing), `enforce` (reject
missing/wrong `NOETL_INTERNAL_API_TOKEN`), `off` (no check, records nothing).

The default moves to `enforce` in stages (noetl/noetl#84 F1): (1) ops manifests set
`enforce`; (2) workers send the internal bearer; (3) the shadow counters for the credentials
and keychain groups read zero; (4) the code default flips, last. Until step 4 an unset or
unrecognised value still means `shadow`, and the server logs a startup WARN saying so.
Local dev changes nothing for now: leave it unset and you keep the open behaviour.
