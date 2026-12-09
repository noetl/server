//! NoETL Control Plane Server
//!
//! An async Rust server that provides the control plane API for NoETL,
//! handling workflow orchestration, catalog management, and event processing.

use axum::{
    extract::DefaultBodyLimit,
    routing::{delete, get, post, put},
    Router,
};
use std::net::SocketAddr;
use tokio::net::TcpListener;
use tower_http::cors::{Any, CorsLayer};
use tower_http::trace::TraceLayer;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

use noetl_server::{
    config::{AppConfig, DatabaseConfig, ShardingConfig},
    db::{create_pool, DbPool, DbPoolMap},
    handlers,
    services::{
        CatalogService, CredentialService, ExecutionService, KeychainService, ReplayService,
        ResultStoreService, RuntimeService,
    },
    state::AppState,
};

// NOTE (noetl/ai-meta#61, Phase 1a): the hardcoded all-zeros
// DEFAULT_ENCRYPTION_KEY was REMOVED.  A publicly-known / shared default key
// is equivalent to no encryption and fails security review.  The server now
// fails closed when no key is configured (see `resolve_encryption_key`).

/// Initialize tracing/logging.
fn init_tracing() {
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,noetl_control_plane=debug,tower_http=debug".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();
}

/// Build the application router with all routes.
#[allow(clippy::too_many_arguments)]
fn build_router(
    state: AppState,
    db_pool: DbPool,
    catalog_service: CatalogService,
    credential_service: CredentialService,
    keychain_service: KeychainService,
    execution_service: ExecutionService,
    runtime_service: RuntimeService,
    replay_service: ReplayService,
    result_store_service: ResultStoreService,
    wallet_cipher: noetl_server::crypto::EnvelopeCipher,
    ehgraph_routes: Option<Router>,
) -> Router {
    // Built here, before `state` and `execution_service` move into their route
    // groups; merged below with the other optional routers.
    let mcp_routes = handlers::mcp_server::mcp_server_enabled()
        .then(|| handlers::mcp_server::routes(state.clone(), execution_service.clone()));
    let agent_routes = handlers::agent_endpoint::agent_endpoint_enabled()
        .then(|| handlers::agent_endpoint::routes(state.clone(), execution_service.clone()));
    // NoETL instances: register, discover, hand off (build plan item 9). Both routers are
    // empty unless NOETL_INSTANCE_REGISTRY=true.
    let (instance_routes, instance_admin_routes, instance_state) =
        noetl_server::instances::routes(&db_pool);
    // Cross-cluster catalog discovery (noetl/ai-meta#548 Phase 2): off unless
    // NOETL_CATALOG_DISCOVERY=true with CAS, the registry and a peer key.
    let catalog_peer_routes =
        noetl_server::services::catalog_peer::init(db_pool.clone(), instance_state);
    // Cross-instance execution (noetl/ai-meta#548 follow-up): delegated calls
    // and the serving side. Off unless NOETL_CATALOG_REMOTE_CALLS / _SERVE with
    // CAS, pinning and discovery; needs catalog_peer::init above.
    let catalog_remote_routes =
        noetl_server::services::catalog_remote::routes(state.clone(), execution_service.clone());

    // CORS configuration - allow all origins for development
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);

    // Object-store backend + cell endpoint registry (RFC noetl/ai-meta#104
    // Phase C).  Both are env-driven (default off → Postgres object backend,
    // single-cell seed), built once here and cloned into their route state.
    let object_backend = noetl_server::services::object_backend::ObjectBackend::from_env();
    let cell_registry =
        noetl_server::services::cell_registry::CellRegistry::from_env(&object_backend);

    // Health check routes (no auth required)
    let mut health_routes = Router::new()
        .route("/health", get(handlers::health_check))
        .route("/api/health", get(handlers::api_health))
        // noetl/server#443 — readiness must exercise a real read path, not just
        // liveness. `/api/health` stayed 200 while `/api/catalog/list` 500'd.
        .route("/api/health/ready", get(handlers::health::readiness))
        .route("/api/pool/status", get(handlers::health::pool_status));
    // Prometheus metrics endpoint — gated by AppConfig.disable_metrics
    // per agents/rules/observability.md.  Default-on; ingress / netpol
    // can restrict reach in prod.
    if !state.config.disable_metrics {
        health_routes = health_routes.route("/metrics", get(handlers::health::metrics));
    }
    let health_routes = health_routes.with_state(state.clone());

    // Catalog routes
    let catalog_routes = Router::new()
        .route("/api/catalog/register", post(handlers::catalog::register))
        .route(
            "/api/catalog/register/batch",
            post(handlers::catalog::register_batch),
        )
        .route("/api/catalog/delete", post(handlers::catalog::delete))
        .route("/api/catalog/list", post(handlers::catalog::list))
        .route("/api/catalog/restore", post(handlers::catalog::restore))
        .route(
            "/api/catalog/resource",
            post(handlers::catalog::get_resource),
        )
        // ui_schema route — wildcard tail because the Python contract
        // `GET /api/catalog/{path:path}/ui_schema` accepts slash-bearing
        // paths (e.g. `system/outbox_publisher`).  The handler routes
        // by suffix: only requests whose tail ends with `/ui_schema`
        // are served; everything else returns 404.
        .route("/api/catalog/{*tail}", get(handlers::catalog::ui_schema))
        .with_state(catalog_service);
    // Content-addressed catalog (noetl/ai-meta#548): only when the flag is on
    // AND its tables were found at boot, so a database without them never
    // serves a route that would 500.
    let catalog_routes = if noetl_server::services::catalog_cas::ready() {
        catalog_routes.merge(handlers::catalog_cas::routes(db_pool.clone()))
    } else {
        catalog_routes
    };

    // Credential routes
    let credential_routes = Router::new()
        .route(
            "/api/credentials",
            post(handlers::credentials::create_or_update),
        )
        .route("/api/credentials", get(handlers::credentials::list))
        .route(
            "/api/credentials/{identifier}",
            get(handlers::credentials::get),
        )
        .route(
            "/api/credentials/{identifier}",
            delete(handlers::credentials::delete),
        )
        .with_state(credential_service.clone());

    // Synchronous auth fast-path routes (noetl/ai-meta#167).  These run the
    // exact `auth0_validate_session` / `auth0_login` logic **in-process** —
    // resolving the `pg_auth` credential and hitting the auth Postgres directly
    // — instead of dispatching a multi-hop off-server drive that the gateway's
    // hard ~15s auth deadline could outrun under load (the recurring lockout).
    // Inert unless the gateway opts in with `NOETL_AUTH_SYNC=true`, so the
    // routes are a purely additive, reversible surface.
    let auth_routes = Router::new()
        .route(
            "/api/auth/session/validate",
            post(handlers::auth::validate_session),
        )
        .route("/api/auth/login", post(handlers::auth::login))
        // Per-turn authorization gate (noetl/ai-meta#168): the byte-identical
        // `check_playbook_access` session + role/grant lookup, run in-process so
        // the pre-planner access check can't fall to the drive and drop the turn
        // ("Load failed").  Same NOETL_AUTH_SYNC opt-in as validate/login.
        .route(
            "/api/auth/check-playbook-access",
            post(handlers::auth::check_playbook_access),
        )
        // Gateway auth providers (spec 2026-10-21-gateway-auth-providers): a
        // provider playbook verified the caller; mint their session. 404
        // unless NOETL_AUTH_MINT_KEY is set; 403 without the gateway's key.
        .route(
            "/api/auth/provider-session",
            post(handlers::auth_provider::provider_session),
        )
        .route("/api/auth/logout", post(handlers::auth_provider::logout))
        .with_state(credential_service.clone());

    // Sealed-credential endpoint (Secrets Wallet Phase 5b, noetl/ai-meta#61).
    // Returns a SealedEnvelope (X25519-sealed credential JSON) addressed to
    // the worker named via `?worker_id=<name>`.  Defense-in-depth on top of
    // Phase-4 mTLS — cleartext never enters the response body.
    let sealed_credential_routes = Router::new()
        .route(
            "/api/credentials/{identifier}/sealed",
            get(handlers::credentials::get_sealed),
        )
        .with_state(handlers::credentials::SealedCredentialDeps {
            credentials: credential_service.clone(),
            runtime: runtime_service.clone(),
        });

    // Cross-region broker endpoint (Secrets Wallet Phase 6e, noetl/ai-meta#61).
    // Peer-server side of the cross-region broker — receives a request from a
    // sibling server whose local residency policy denied a credential,
    // resolves the credential locally subject to ITS own residency + provider
    // chain, and returns a SealedEnvelope addressed directly to the
    // requesting worker's pubkey.  Cleartext never leaves this server's
    // memory.  Internal-only endpoint; production gates via peer-cert mTLS.
    let cross_region_routes = Router::new()
        .route(
            "/api/internal/cross-region/resolve",
            post(handlers::cross_region::resolve),
        )
        .with_state(handlers::cross_region::CrossRegionDeps {
            credentials: credential_service.clone(),
        });

    // Wallet KEK rotation endpoints (Secrets Wallet Phase 7a.2,
    // noetl/ai-meta#61).  POST /api/internal/wallet/rotate-kek runs a
    // batched re-wrap pass; GET /api/internal/wallet/key-status reports
    // per-version row counts so an operator can confirm rotation
    // completion before retiring an old KEK version.
    let wallet_rotate_service = noetl_server::services::wallet_rotate::WalletRotateService::new(
        db_pool.clone(),
        wallet_cipher.clone(),
    );
    let wallet_rotate_routes = Router::new()
        .route(
            "/api/internal/wallet/rotate-kek",
            post(handlers::wallet_rotate::rotate_kek),
        )
        .route(
            "/api/internal/wallet/key-status",
            get(handlers::wallet_rotate::key_status),
        )
        .with_state(handlers::wallet_rotate::WalletRotateDeps {
            service: wallet_rotate_service,
        });

    // Secret-audit query endpoint (Secrets Wallet Phase 7b.2,
    // noetl/ai-meta#61).  GET /api/internal/secret-audit returns
    // bounded rows from `noetl.secret_audit` (table created at
    // startup via `db::queries::secret_audit::ensure_table`).
    let secret_audit_routes = Router::new()
        .route(
            "/api/internal/secret-audit",
            get(handlers::secret_audit::query),
        )
        .with_state(handlers::secret_audit::SecretAuditDeps {
            pool: db_pool.clone(),
        });

    // Container Tool Callback endpoint (Round 2 of
    // noetl/ai-meta#43, noetl/server#140).  POST
    // /api/internal/container-callback/{execution_id}/{step}
    // consumes the watcher's POST and emits a call.done event;
    // returns 202 even on stale callbacks (no matching execution).
    let container_callback_routes = Router::new()
        .route(
            "/api/internal/container-callback/{execution_id}/{step}",
            post(handlers::container_callback::container_callback),
        )
        .with_state(state.clone());

    // CQRS read-model advance endpoint (noetl/ai-meta#103 phase 2b).  The
    // system/projector playbook posts the execution_ids from a noetl_events
    // stream batch; the server recomputes + saves each one's
    // projection_snapshot.  Carries AppState (needs pools + snowflake), so it's
    // a separate router from the DbPool-stated internal group above.
    let projection_routes = Router::new()
        .route(
            "/api/internal/projection/advance",
            post(handlers::internal::projection_advance),
        )
        // CQRS write-path cutover (#103 phase 2d): materialize noetl.event from
        // native producer events (normalized via the shared ingest path).
        .route(
            "/api/internal/events/materialize",
            post(handlers::internal::events_materialize),
        )
        // noetl/ai-meta#362 (d) — the one-root invariant, read-only.
        //
        // ⚠ Behind the internal-token gate rather than open, deliberately. It
        // touches nothing, but it enumerates execution ids, and this codebase has
        // already shipped two endpoints that returned more than intended without
        // authentication (noetl/ai-meta#303, #312). Read-only is still a surface.
        //
        // ⚠ It lives in THIS router because this one carries `AppState`; the
        // `internal_routes` group next to it is stated on `Pool<Postgres>`. Two
        // routers under one `/api/internal/` prefix with different state types is a
        // trap worth naming — putting it in the wrong one compiles as a confusing
        // mismatch on every OTHER route in the group.
        .route(
            "/api/internal/chain/invariant",
            get(handlers::chain_populate::chain_invariant),
        )
        // events/project (the materializer's row-shape writer) carries AppState
        // so it can fire the relocated orchestrator trigger after materializing
        // a batch under NOETL_EVENT_INGEST_PUBLISH_ONLY (#103 phase 2d-3).
        .route(
            "/api/internal/events/project",
            post(handlers::internal::events_project),
        )
        // The landing spot for events `noetl.event` will never accept.  Same
        // internal-token gate as its sibling: this writes durable rows, and a
        // caller's ack decision depends on its answer.
        // ⚠ Do NOT reformat this file. `tests/auth_gate_wiring.rs` searches it for
        // the literal `.merge(<name>.layer(`, so rustfmt splitting a merge across
        // lines makes 12 privileged routers read as UNGATED. Observed on this very
        // change: one `cargo fmt` run turned that guard red.
        .route(
            "/api/internal/events/dead-letter",
            post(handlers::internal::events_dead_letter)
                // The reader for the same table. Until this existed the table was
                // write-only: the only other SELECT reads back the rows an insert
                // just wrote. Since parking ACKS the poison, a parked row is the
                // only remaining copy of that event (noetl/ai-meta#422).
                // Metadata only — never payloads; see the handler.
                .get(handlers::internal::events_dead_letter_list),
        )
        .with_state(state.clone());

    // Keychain routes
    let keychain_routes = Router::new()
        .route(
            "/api/keychain/{catalog_id}/{keychain_name}",
            get(handlers::keychain::get),
        )
        .route(
            "/api/keychain/{catalog_id}/{keychain_name}",
            post(handlers::keychain::set),
        )
        .route(
            "/api/keychain/{catalog_id}/{keychain_name}",
            delete(handlers::keychain::delete),
        )
        .route(
            "/api/keychain/catalog/{catalog_id}",
            get(handlers::keychain::list_by_catalog),
        )
        .with_state(keychain_service);

    // Execution routes (v2 event-driven)
    let execution_routes = Router::new()
        .route("/api/execute", post(handlers::execute))
        .route("/api/execute/batch", post(handlers::execute_batch))
        .route("/api/events", post(handlers::handle_event))
        // noetl/ai-meta#561: one tool's call.done + command.completed in one
        // request (worker NOETL_WORKER_FUSE_LIFECYCLE; inert unless called).
        .route("/api/events/seq", post(handlers::events::handle_event_seq))
        // JSON (worker batch) → handlers::events::handle_batch_events, unchanged;
        // application/vnd.apache.arrow.file (`noetl push`, § H.11.5) → the EHDB
        // event-log import, off unless NOETL_EVENTS_ARROW_INGEST=enabled.
        .route(
            "/api/events/batch",
            post(handlers::events_arrow::batch_dispatch),
        )
        .route("/api/commands/{event_id}", get(handlers::get_command))
        .route(
            "/api/commands/{event_id}/claim",
            post(handlers::events::claim_command),
        );
    // noetl/ai-meta#558: worker-local drive. Mounted only with the flag on, so a
    // worker probing it against a flag-off server gets 404 and stays on today's path.
    let execution_routes = if state.config.server_advance_api {
        tracing::warn!(
            tail_cap = state.config.local_drive_tail_cap,
            claim_ttl_ms = state.config.local_drive_claim_ttl_ms,
            "NOETL_SERVER_ADVANCE_API=ON — workers may drive their own next step \
             (POST /api/executions/{{id}}/advance, noetl/ai-meta#558)"
        );
        execution_routes.route(
            "/api/executions/{execution_id}/advance",
            post(handlers::advance::advance),
        )
    } else {
        execution_routes
    };
    // adiona/frontend#122: a parked step's `__orchestrate__` drive result rides
    // inline and can exceed axum's 2 MB default; see the constant's doc comment.
    // Layered after the optional advance route so it covers that route too.
    let execution_routes = execution_routes
        .layer(DefaultBodyLimit::max(
            handlers::events::EXECUTION_ROUTES_BODY_LIMIT_BYTES,
        ))
        .with_state(state.clone());

    // Subscription lifecycle routes (noetl/ai-meta#90 Phase 2).  A
    // `kind: Subscription` is registered + activated here; the continuous
    // runtime drives pause/resume/drain/deactivate, each event-logged.
    let subscription_routes = Router::new()
        .route(
            "/api/subscriptions",
            get(handlers::subscription::list).post(handlers::subscription::register),
        )
        .route(
            "/api/subscriptions/register",
            post(handlers::subscription::register),
        )
        .route("/api/subscriptions/{id}", get(handlers::subscription::get))
        .route(
            "/api/subscriptions/{id}/{action}",
            post(handlers::subscription::lifecycle),
        )
        .with_state(state.clone());

    // Execution management routes
    let executions_routes = Router::new()
        .route("/api/executions", get(handlers::executions::list))
        .route(
            "/api/executions/{execution_id}",
            get(handlers::executions::get),
        )
        .route(
            "/api/executions/{execution_id}/status",
            get(handlers::executions::get_status),
        )
        .route(
            "/api/executions/{execution_id}/cancel",
            post(handlers::executions::cancel),
        )
        .route(
            "/api/executions/{execution_id}/cancellation-check",
            get(handlers::executions::cancellation_check),
        )
        .route(
            "/api/executions/{execution_id}/finalize",
            post(handlers::executions::finalize),
        );
    // noetl/ai-meta#559: the completion long poll. Mounted only with the flag on,
    // so a tool probing it against a flag-off server gets a plain 404 and polls.
    let executions_routes = if state.config.execution_wait {
        tracing::warn!(
            "NOETL_EXECUTION_WAIT=ON — GET /api/executions/{{id}}/wait serves awaited \
             children their completion as soon as it is written (noetl/ai-meta#559)"
        );
        executions_routes.route(
            "/api/executions/{execution_id}/wait",
            get(handlers::executions::wait),
        )
    } else {
        executions_routes
    };
    let executions_routes = executions_routes.with_state(execution_service.clone());

    // EHDB Data Query Interface (noetl/ai-meta#178).  Read-only query
    // API over NoETL platform read-model data under `/api/ehdb/...`.
    // The server stays control-plane: projection / read-model tiers are
    // served DIRECTLY from the read-model store (via `ExecutionService`);
    // raw data-plane tier queries route to the worker (stubbed seam at
    // `/api/ehdb/tiers/{tier}`).  No EHDB data-plane engine is linked into
    // this binary — the control-plane guard stays intact.  See
    // `handlers::ehdb`.
    let ehdb_routes = Router::new()
        .route("/api/ehdb", get(handlers::ehdb::index))
        .route("/api/ehdb/executions", get(handlers::ehdb::list_executions))
        .route(
            "/api/ehdb/executions/{execution_id}",
            get(handlers::ehdb::get_execution_state),
        )
        .route(
            "/api/ehdb/executions/{execution_id}/events",
            get(handlers::ehdb::list_execution_events),
        )
        .route("/api/ehdb/events", get(handlers::ehdb::scan_events))
        .with_state(execution_service.clone());

    // Raw data-plane tier queries (`/api/ehdb/tiers/{tier}`) are a separate
    // router because they carry a distinct state: the server does NOT open tier
    // storage (control-plane guard), it relays the read straight to the worker's
    // data-plane query port over HTTP (`NOETL_EHDB_WORKER_QUERY_URL`, the
    // worker-service :9090).  Reads do not ride the NATS drive.
    let ehdb_tier_routes = Router::new()
        .route(
            "/api/ehdb/tiers/{tier}",
            get(handlers::ehdb::raw_tier_query),
        )
        .with_state(handlers::ehdb::TierRelayState::from_env());

    // KV/object shadow parity (noetl/ai-meta#348 prerequisite 2). Its own state
    // because it reads BOTH sides — the authoritative store through
    // `ObjectBackend` (which serves GCS and Postgres alike; reading it with SQL
    // would be blind on prod, noetl/server#438) and the shadow tier through the
    // same worker relay the route above uses. Read-only: it compares, it never
    // writes, and it cannot promote a tier — `kv` and `object` stay out of
    // `SERVE_WIRED_TIERS` and three tests in noetl/worker fail if that changes.
    let ehdb_object_parity_routes = Router::new()
        .route(
            "/api/ehdb/object-parity/{tier}",
            get(handlers::ehdb_object_parity::object_parity),
        )
        .with_state(handlers::ehdb_object_parity::ObjectParityDeps {
            pool: db_pool.clone(),
            backend: object_backend.clone(),
            relay: handlers::ehdb::TierRelayState::from_env(),
        });

    // Cross-store parity (noetl/ai-meta#258).  Carries `AppState` rather than
    // the relay state because it reads BOTH sides — the authoritative
    // `noetl.event` log through the pools, and the EHDB tier through the same
    // worker relay the route above uses.  Default-off: with
    // `NOETL_EHDB_CROSSSTORE_PARITY_ENABLED` unset both routes answer 501 with
    // the reason.
    // ai-meta#307's verify-before-serve gate. Its OWN router so it can carry the
    // #303 auth gate, which `ehdb_parity_routes` does not: the sibling
    // comparators report on an execution id the caller already has, while this
    // one ENUMERATES recently-completed ids. That is a new capability, small but
    // real, and it should not be the thing that quietly widens an
    // unauthenticated surface. Shadow-mode today, so gating costs nothing now
    // and covers this route by construction when #303 enforcement lands.
    // noetl/ai-meta#455 P1-P4 — the discovery surface over the D8 runtime registry.
    //
    // ⚠ GATED. These routes ENUMERATE service ids and contracts, and enumeration is a
    // capability distinct from reporting on an id the caller already holds — the same
    // reasoning that gated `ehdb_equivalence_routes` below and `ehdb_object_parity_routes`.
    // Archived event history (noetl/ai-meta#459 P5).
    //
    // ⚠ GATED alongside the topology routes: the by-date route ENUMERATES executions, and
    // enumeration is a capability distinct from reporting on an id the caller already
    // holds — the same reasoning applied to runtime_topology_routes below.
    //
    // ⚠⚠ Read-only by construction. There is no delete on the ArchiveStore trait, so no
    // route here can remove archived history even if one were added carelessly: once the
    // hot part is pruned the archive is the surviving copy.
    let archive_read_routes = Router::new()
        .route(
            "/api/archive/executions",
            get(handlers::archive_read::list_by_date),
        )
        .route(
            "/api/archive/executions/{execution_id}",
            get(handlers::archive_read::get_execution),
        )
        .with_state(handlers::archive_read::ArchiveReadDeps {
            store: noetl_server::services::event_archive::open_archive_store(),
            configured_bucket: std::env::var("NOETL_EHDB_ARCHIVE_BUCKET").ok(),
        });

    let runtime_topology_routes = Router::new()
        .route(
            "/api/runtime/topology",
            get(handlers::runtime_topology::topology),
        )
        .route("/api/runtime/watch", get(handlers::runtime_topology::watch))
        // How a worker / gateway / EHDB instance joins. Per
        // agents/rules/data-access-boundary.md, `noetl.runtime` is server-owned, so a
        // member registers through this API rather than opening its own D8 store — and a
        // member writing its own store would be invisible to the topology above anyway.
        .route(
            "/api/runtime/register",
            post(handlers::runtime_topology::register),
        )
        .route(
            "/api/runtime/deregister",
            post(handlers::runtime_topology::deregister),
        );

    let ehdb_equivalence_routes = Router::new()
        .route(
            "/api/ehdb/projection-recovery/equivalence",
            get(handlers::ehdb_projection_fold::equivalence_endpoint),
        )
        // ai-meta#311 step 2 — the catalog log's fold-vs-source verifier. Same
        // router, so it inherits the #303 gate for the same reason: it
        // enumerates catalog content rather than answering about one id the
        // caller already holds.
        .route(
            "/api/catalog-log/verify",
            get(handlers::catalog_log::verify_endpoint),
        )
        .route(
            "/api/catalog-log/coverage",
            get(handlers::catalog_log::coverage_endpoint),
        )
        .route(
            "/api/catalog-log/backfill",
            post(handlers::catalog_log::backfill_endpoint),
        )
        // ai-meta#308 cleanup track. In the gated router deliberately: it
        // enumerates table sizes and can create/drop a scratch table, so it is
        // not the shape of thing to leave open — which is the whole point of it
        // existing rather than reaching for /api/postgres/execute (#312).
        .route(
            "/api/admin/dead-data/report",
            get(handlers::dead_data::report_endpoint),
        )
        .route(
            "/api/admin/dead-data/rehearse",
            post(handlers::dead_data::rehearse_endpoint),
        )
        .with_state(state.clone());

    let ehdb_parity_routes = Router::new()
        // ai-meta#265 — the projection tier's comparator. Its own paths rather
        // than a `tier` path segment on the event log's: the two return
        // different report shapes (versions and checksums, not events), and one
        // endpoint that changed shape by segment would be a route a client has
        // to branch on anyway.
        .route(
            "/api/ehdb/projection-parity/executions/{execution_id}",
            get(handlers::ehdb_projection_parity::compare_execution_endpoint),
        )
        .route(
            "/api/ehdb/projection-fold/executions/{execution_id}",
            get(handlers::ehdb_projection_fold::compare_sources_endpoint),
        )
        .route(
            "/api/ehdb/projection-fold/determinism/{execution_id}",
            get(handlers::ehdb_projection_fold::determinism_endpoint),
        )
        .route(
            "/api/ehdb/projection-fold/diff/{execution_id}",
            get(handlers::ehdb_projection_fold::fold_diff_endpoint),
        )
        .route(
            "/api/ehdb/projection-recovery/{execution_id}",
            get(handlers::ehdb_projection_fold::recovery_compare_endpoint),
        )
        .route(
            "/api/ehdb/projection-refold/executions/{execution_id}",
            get(handlers::ehdb_projection_fold::refold_endpoint),
        )
        .route(
            "/api/ehdb/projection-parity/self-test",
            get(handlers::ehdb_projection_parity::self_test_endpoint),
        )
        .route(
            "/api/ehdb/parity/executions/{execution_id}",
            get(handlers::ehdb_parity::compare_execution_endpoint),
        )
        .route(
            "/api/ehdb/embedded/verify/{execution_id}",
            get(handlers::ehdb_embedded_verify::verify_execution),
        )
        .route(
            "/api/ehdb/repair/executions/{execution_id}",
            post(handlers::ehdb_tier_repair::repair_execution_endpoint),
        )
        // noetl/ai-meta#326.  Repairs the AUTHORITATIVE log from two agreeing
        // sources -- the opposite direction from the route above, and the reason
        // it refuses to act on a single one.  Dry run unless `?apply=true`.
        .route(
            "/api/ehdb/repair/parent-execution-id/{execution_id}",
            post(handlers::ehdb_parent_backfill::backfill_endpoint),
        )
        .route(
            "/api/ehdb/parity/self-test",
            get(handlers::ehdb_parity::self_test_endpoint),
        )
        .with_state(state.clone());

    // Replay engine routes (Phase D R5 of noetl/ai-meta#49 →
    // noetl/server#148).  Round 1 ships `GET /api/replay/state`
    // with the minimal `execution` projection.  Service uses
    // `state.pools` for shard-aware reads.
    let replay_routes = Router::new()
        .route("/api/replay/state", get(handlers::replay::replay_state))
        .with_state(replay_service);

    // Result-store routes (noetl/ai-meta#70).
    //
    // `PUT /api/result/{execution_id}` — worker calls this after a step
    // result exceeds the inline budget; stores JSON + mints a
    // `noetl://` URI.
    // `GET /api/result/resolve?ref=<uri>` — tools::result_fetch HTTP
    // fallback; returns the stored payload body directly.
    //
    // NOTE: axum matches routes in registration order within a Router.
    // `GET /api/result/resolve` must be registered BEFORE any wildcard
    // path like `GET /api/result/{execution_id}/{step_name}` (future
    // endpoints) to avoid shadowing.  Keeping resolve in its own Router
    // guarantees order isolation.
    let result_store_routes = Router::new()
        .route(
            "/api/result/{execution_id}",
            put(handlers::result_store::put_result),
        )
        .route(
            "/api/result/resolve",
            get(handlers::result_store::resolve_ref),
        )
        // Workers stage over-budget tool results via PUT; payloads can
        // reach 10s of MB (e.g. test_storage_tiers generates 15 MB).
        // Axum's default 2 MB body limit rejects these with HTTP 413,
        // which breaks the `_ref` propagation path (noetl/ai-meta#69).
        // 64 MB is generous enough for any realistic tool result while
        // still bounding memory.
        .layer(DefaultBodyLimit::max(64 * 1024 * 1024))
        .with_state(handlers::result_store::ResultStoreDeps {
            service: result_store_service,
            mint_authoritative: state.config.result_mint_authoritative,
            dual_write: state.config.result_store_dual_write,
        });

    // Variable routes (transient table)
    let variable_routes = Router::new()
        .route("/api/vars/{execution_id}", get(handlers::variables::list))
        .route("/api/vars/{execution_id}", post(handlers::variables::set))
        .route(
            "/api/vars/{execution_id}",
            delete(handlers::variables::cleanup),
        )
        .route(
            "/api/vars/{execution_id}/{var_name}",
            get(handlers::variables::get),
        )
        .route(
            "/api/vars/{execution_id}/{var_name}",
            delete(handlers::variables::delete_var),
        )
        .with_state(db_pool.clone());

    // Runtime/Worker pool routes
    let runtime_routes = Router::new()
        .route(
            "/api/worker/pool/register",
            post(handlers::runtime::register_pool),
        )
        .route(
            "/api/worker/pool/deregister",
            delete(handlers::runtime::deregister_pool),
        )
        .route(
            "/api/worker/pool/heartbeat",
            post(handlers::runtime::heartbeat),
        )
        .route("/api/worker/pools", get(handlers::runtime::list_pools))
        // NOTE: `/api/runtimes` (no-filter list) was a Rust-side innovation
        // with no Python equivalent — removed for Phase A parity per #49
        // constraint #2 ("byte-identical contracts during migration").
        // Handler `runtime::list_all` retained for the eventual Python-side
        // backport; see noetl/server follow-up issue.
        .with_state(runtime_service);

    // Sharding diagnostic — Phase F R3b-1 of noetl/ai-meta#49.
    // Public endpoint; pure math; no auth gate.  Pair with the
    // gateway twin (Phase F R3b-2) and the integration test
    // (R3b-3 in noetl/ops) for the end-to-end drift-guard.
    let sharding_routes = Router::new()
        .route(
            "/api/runtime/shard-info",
            get(handlers::sharding::get_shard_info),
        )
        .with_state(state.clone());

    // Database routes
    // noetl/ai-meta#312 — staged, not chosen. `open` (the default) builds
    // exactly the router that exists today; the other four options from the
    // issue are reachable by setting NOETL_DATABASE_ROUTES_AUTH.
    //
    // Split into two groups because the whole decision turns on whether
    // `db/init` and `db/validate` are gated: those are what a local
    // `noetl db init` calls with no token, while `/api/postgres/execute` has no
    // caller outside developer test scripts.
    let db_policy = handlers::db_routes_policy::policy();
    let execute_route = Router::new()
        .route(
            "/api/postgres/execute",
            post(handlers::database::execute_postgres),
        )
        .with_state(db_pool.clone());
    let init_validate_routes = Router::new()
        .route("/api/db/init", post(handlers::database::init_database))
        .route(
            "/api/db/validate",
            get(handlers::database::validate_database),
        )
        .with_state(db_pool.clone());
    let execute_route = if db_policy.gates_execute() {
        execute_route.layer(axum::middleware::from_fn_with_state(
            "internal",
            noetl_server::auth_gate::gate,
        ))
    } else {
        execute_route
    };
    let init_validate_routes = if db_policy.gates_init_validate() {
        init_validate_routes.layer(axum::middleware::from_fn_with_state(
            "internal",
            noetl_server::auth_gate::gate,
        ))
    } else {
        init_validate_routes
    };
    let database_routes = execute_route.merge(init_validate_routes);

    // Internal API — system worker pool only.  Gated by the
    // ``RequireInternalApiToken`` extractor in
    // ``handlers::internal`` which constant-time-compares the
    // request bearer token to ``NOETL_INTERNAL_API_TOKEN``.  Mirror of
    // the Python implementation in
    // ``repos/noetl/noetl/server/api/internal/`` (noetl v4.10.0).
    // Tracks noetl/server#11 → noetl/ai-meta#49 Phase C.
    let internal_routes = Router::new()
        .route(
            "/api/internal/outbox/claim",
            post(handlers::internal::outbox_claim),
        )
        .route(
            "/api/internal/outbox/mark-published",
            post(handlers::internal::outbox_mark_published),
        )
        .route(
            "/api/internal/outbox/mark-failed",
            post(handlers::internal::outbox_mark_failed),
        )
        .route(
            "/api/internal/outbox/pending-count",
            get(handlers::internal::outbox_pending_count),
        )
        .route(
            "/api/internal/cleanup/purge",
            post(handlers::internal::cleanup_purge),
        )
        // Plug-in module registry (noetl/ai-meta#105 Round 4) — the live
        // PluginSource backend the system worker pool's wasmtime host fetches
        // from. Catch-all `{*path}` so `system/materialiser`-style paths resolve.
        .route(
            "/api/internal/plugins/{*path}",
            post(handlers::plugins::register).get(handlers::plugins::fetch),
        )
        .with_state(db_pool.clone());

    // Object store (noetl/ai-meta#105 Round 5; backend selector noetl/ai-meta#104
    // Phase C) — server-mediated backend for a plug-in's `noetl.object_put`
    // capability (the Feather tier), keyed by the §7 physical object key. Its own
    // group because it carries the resolved `ObjectBackend` (Postgres | GCS) in
    // state alongside the pool.
    let object_store_routes = Router::new()
        .route(
            "/api/internal/objects/{*key}",
            put(handlers::objects::put).get(handlers::objects::get),
        )
        // Producer-staged result-tier objects (noetl/ai-meta#104) carry the
        // same over-budget tool results the `PUT /api/result/{execution_id}`
        // route accepts — 10s of MB (e.g. test_storage_tiers stages a 15 MB
        // `test_large_storage` result). Without a matching limit this route
        // inherits axum's 2 MB default and 413s the write; producer-staging
        // swallows the error (best-effort), so the tier object silently never
        // lands and a later `artifact get` resolves 404. Mirror the 64 MB cap
        // the result-store route uses.
        .layer(DefaultBodyLimit::max(64 * 1024 * 1024))
        .with_state(handlers::objects::ObjectStoreDeps {
            pool: db_pool.clone(),
            backend: object_backend.clone(),
        });

    // Model/dataset/eval/release registry (noetl/ai-meta#146 G3) — the typed,
    // versioned catalog index the SLM MLOps stages write to, built on the #104
    // object backend. Its own group (carries the RegistryService, which holds the
    // snowflake generator + object backend). Mounted only under
    // NOETL_REGISTRY_ENABLED so default deployments carry no new route.
    let registry_routes = if noetl_server::registry_enabled() {
        let registry_service = noetl_server::services::RegistryService::new(
            db_pool.clone(),
            state.snowflake.clone(),
            object_backend.clone(),
        );
        Some(
            Router::new()
                .route(
                    "/api/internal/registry/register",
                    post(handlers::registry::register),
                )
                .route("/api/internal/registry/list", get(handlers::registry::list))
                .route(
                    "/api/internal/registry/resolve",
                    get(handlers::registry::resolve),
                )
                .with_state(handlers::registry::RegistryDeps {
                    service: registry_service,
                }),
        )
    } else {
        None
    };

    // Cell endpoint registry (noetl/ai-meta#104 Phase C) — the read-side cell map
    // the resolve-by-URN path consults. Single-cell seed today; fail-safe miss.
    let cell_routes = Router::new()
        .route("/api/internal/cells", get(handlers::cells::list_cells))
        .with_state(handlers::cells::CellRegistryDeps {
            registry: cell_registry,
        });

    // Result-tier GC (noetl/ai-meta#104 Phase F) — the conservative, dry-run-first
    // sweeper that reclaims only provably-dead tier objects (execution aged out of
    // the event log; never a live-referenced object). Gated `NOETL_RESULT_TIER_GC`
    // (default off → no-op). Carries the pool (liveness query) + the object backend
    // (list + delete) in state.
    let result_tier_routes = Router::new()
        .route(
            "/api/internal/result-tier/gc",
            post(handlers::result_tier::gc),
        )
        .with_state(handlers::result_tier::ResultTierDeps {
            pool: db_pool.clone(),
            backend: object_backend.clone(),
        });

    // Sink-state feed (noetl/ai-meta#199 Slice B) — workers report / clear
    // pending-sink executions here; the result-tier GC reads the set. Internal-
    // only, service-account gated like the result-tier GC route.
    let sink_state_routes = Router::new()
        .route(
            "/api/internal/sink-state/mark",
            post(handlers::sink_state::mark),
        )
        .route(
            "/api/internal/sink-state/confirm",
            post(handlers::sink_state::confirm),
        )
        .route(
            "/api/internal/sink-state/release",
            post(handlers::sink_state::release),
        )
        .with_state(handlers::sink_state::SinkStateDeps {
            pool: db_pool.clone(),
        });

    // Gateway push-ingress config endpoint (noetl/ai-meta#90 Phase 3).  The
    // gateway calls GET /api/internal/ingress/{listener} (service-account
    // gated) to resolve a push subscription's verify scheme + Wallet-resolved
    // secret + dispatch + directive allowlist, so it can verify-then-forward a
    // webhook/Pub-Sub-push delivery without holding a DB connection
    // (data-access-boundary.md).  Carries its own deps state (control-plane
    // state + credential service).
    let ingress_routes = Router::new()
        .route(
            "/api/internal/ingress/{listener}",
            get(handlers::ingress::get_ingress_config),
        )
        .with_state(handlers::ingress::IngressDeps {
            state: state.clone(),
            credentials: credential_service.clone(),
        });

    // System monitoring routes
    let system_routes = Router::new()
        .route("/api/status", get(handlers::system::get_status))
        .route("/api/threads", get(handlers::system::get_threads))
        .route(
            "/api/profiler/status",
            get(handlers::system::get_profiler_status),
        )
        .route(
            "/api/profiler/memory/start",
            post(handlers::system::start_memory_profiler),
        )
        .route(
            "/api/profiler/memory/stop",
            post(handlers::system::stop_memory_profiler),
        )
        .with_state(state);

    // Dashboard routes
    let dashboard_routes = Router::new()
        .route("/api/dashboard/stats", get(handlers::dashboard::get_stats))
        .route(
            "/api/dashboard/widgets",
            get(handlers::dashboard::get_widgets),
        )
        .with_state(db_pool);

    // Combine all routes
    let mut app = Router::new()
        // noetl/ai-meta#303 — the privileged route groups carry a router-level
        // bearer gate.  It is a LAYER, not an extractor, precisely because the
        // existing per-handler extractor could be (and was) forgotten: on prod
        // `/api/credentials/{id}?include_data=true` answered 200 with decrypted
        // credential data and no Authorization header, reachable from the user
        // worker pool.  Two `/api/internal/*` routes were open for the same
        // reason, which makes the prefix a claim rather than a control.
        //
        // Default mode is SHADOW: nothing is rejected, and every request that
        // WOULD be rejected is counted by group.  Promotion to enforce is an env
        // change, made per group once its shadow counters have sat at zero; the
        // code default flips last (staged plan in `auth_gate`'s module docs).
        .merge(health_routes)
        .merge(catalog_routes)
        .merge(
            credential_routes.layer(axum::middleware::from_fn_with_state(
                "credentials",
                noetl_server::auth_gate::gate,
            )),
        )
        .merge(auth_routes)
        .merge(
            sealed_credential_routes.layer(axum::middleware::from_fn_with_state(
                "credentials",
                noetl_server::auth_gate::gate,
            )),
        )
        .merge(
            cross_region_routes.layer(axum::middleware::from_fn_with_state(
                "internal",
                noetl_server::auth_gate::gate,
            )),
        )
        .merge(
            wallet_rotate_routes.layer(axum::middleware::from_fn_with_state(
                "internal",
                noetl_server::auth_gate::gate,
            )),
        )
        .merge(
            secret_audit_routes.layer(axum::middleware::from_fn_with_state(
                "internal",
                noetl_server::auth_gate::gate,
            )),
        )
        .merge(
            container_callback_routes.layer(axum::middleware::from_fn_with_state(
                "internal",
                noetl_server::auth_gate::gate,
            )),
        )
        .merge(
            projection_routes.layer(axum::middleware::from_fn_with_state(
                "internal",
                noetl_server::auth_gate::gate,
            )),
        )
        .merge(keychain_routes.layer(axum::middleware::from_fn_with_state(
            "keychain",
            noetl_server::auth_gate::gate,
        )))
        .merge(execution_routes)
        .merge(executions_routes)
        .merge(ehdb_routes)
        .merge(ehdb_tier_routes)
        // GATED, and the distinction is the codebase's own: the sibling
        // comparators report on an execution id the caller already has, while
        // this one ENUMERATES object keys under a prefix. Keys carry tenant,
        // project and execution ids, so enumeration is a new capability — small
        // but real — and noetl/ai-meta#312 is what happens when one of those
        // ships unauthenticated because nobody argued about it.
        .merge(
            ehdb_object_parity_routes.layer(axum::middleware::from_fn_with_state(
                "internal",
                noetl_server::auth_gate::gate,
            )),
        )
        .merge(ehdb_parity_routes)
        .merge(
            ehdb_equivalence_routes.layer(axum::middleware::from_fn_with_state(
                "internal",
                noetl_server::auth_gate::gate,
            )),
        )
        .merge(
            runtime_topology_routes.layer(axum::middleware::from_fn_with_state(
                "internal",
                noetl_server::auth_gate::gate,
            )),
        )
        // Enumerates NoETL instances, so gated like the topology above (item 9).
        .merge(
            instance_admin_routes.layer(axum::middleware::from_fn_with_state(
                "internal",
                noetl_server::auth_gate::gate,
            )),
        )
        .merge(
            archive_read_routes.layer(axum::middleware::from_fn_with_state(
                "internal",
                noetl_server::auth_gate::gate,
            )),
        )
        .merge(subscription_routes)
        .merge(replay_routes)
        .merge(result_store_routes)
        .merge(variable_routes)
        .merge(runtime_routes)
        .merge(sharding_routes)
        .merge(database_routes)
        .merge(internal_routes.layer(axum::middleware::from_fn_with_state(
            "internal",
            noetl_server::auth_gate::gate,
        )))
        .merge(
            object_store_routes.layer(axum::middleware::from_fn_with_state(
                "internal",
                noetl_server::auth_gate::gate,
            )),
        )
        .merge(cell_routes.layer(axum::middleware::from_fn_with_state(
            "internal",
            noetl_server::auth_gate::gate,
        )))
        .merge(
            result_tier_routes.layer(axum::middleware::from_fn_with_state(
                "internal",
                noetl_server::auth_gate::gate,
            )),
        )
        .merge(
            sink_state_routes.layer(axum::middleware::from_fn_with_state(
                "internal",
                noetl_server::auth_gate::gate,
            )),
        )
        .merge(ingress_routes.layer(axum::middleware::from_fn_with_state(
            "internal",
            noetl_server::auth_gate::gate,
        )))
        .merge(system_routes)
        .merge(dashboard_routes);

    // Flag-gated registry group (noetl/ai-meta#146 G3) — merged only when
    // NOETL_REGISTRY_ENABLED is set.
    if let Some(registry_routes) = registry_routes {
        // noetl/ai-meta#312 — these serve `/api/internal/registry/*`, and
        // `handlers::registry`'s own doc comment already describes them as
        // "service-account-gated like the rest of the internal API". They were
        // not. The prefix is what `internal_routes` uses and THAT router is
        // gated, so anyone auditing by path would have concluded these were
        // protected.
        //
        // Gated independently of the #312 auth-model decision, which is about
        // `database_routes`: these have no caller anywhere in the tree, the
        // worker already sends `NOETL_INTERNAL_API_TOKEN` to sibling
        // `/api/internal/*` routes, and the group is behind
        // `NOETL_REGISTRY_ENABLED`, which is unset on prod — so this closes a
        // latent exposure without changing anything that runs.
        app = app.merge(registry_routes.layer(axum::middleware::from_fn_with_state(
            "internal",
            noetl_server::auth_gate::gate,
        )));
    }

    // Embedded ehgraph `noetl-cluster` (noetl/ehgraph E2/E4). `None` unless
    // NOETL_EHGRAPH_EMBEDDED=true. Its routes carry ehgraph's own per-namespace
    // bearer grants, so they are not behind the internal-token gate. A refused
    // open mounts a 503 router here that says why.
    // DSL knowledge base (ai-meta RFC `dsl-knowledge-base.md`, Phase 1) — the
    // playbook schema + tool-kind manifest this process accepts, read-only and
    // stateless. Mounted only under NOETL_DSL_KB=true, so a default deployment
    // carries no new route. Listed in `tests/auth_gate_wiring.rs`
    // PUBLIC_BY_DESIGN: it reflects compiled grammar, no data, no credentials.
    if handlers::dsl::dsl_kb_enabled() {
        let dsl_routes = handlers::dsl::routes();
        app = app.merge(dsl_routes);
    }

    // Playbooks served over MCP (interop RFC Phase 5, noetl/ai-meta#539):
    // `POST /api/mcp` and `/api/mcp/{*path}` answer `initialize`, `ping`,
    // `tools/list` and `tools/call` for playbooks that opt in with
    // `metadata.expose.mcp` or a `kind: Mcp` resource with `spec.serve: true`.
    // Mounted only under NOETL_MCP_SERVER=true. Same capability as
    // `execution_routes`, narrowed to opted-in playbooks, so it is listed in
    // `tests/auth_gate_wiring.rs` PUBLIC_BY_DESIGN; per-user filtering is the
    // gateway's (`may_execute`).
    if let Some(mcp_routes) = mcp_routes {
        app = app.merge(mcp_routes);
    }

    // Playbooks as agents with completion callbacks (build plan item 7,
    // noetl/ai-meta#539): agent cards, `POST /api/agents/send`,
    // `GET /api/agents/tasks/{id}`. Mounted only under NOETL_AGENT_ENDPOINT=true;
    // callbacks go only to NOETL_AGENT_CALLBACK_ORIGINS. Listed in
    // `tests/auth_gate_wiring.rs` PUBLIC_BY_DESIGN beside `mcp_routes`.
    if let Some(agent_routes) = agent_routes {
        app = app.merge(agent_routes);
    }

    // Signed instance routes (build plan item 9): every request is an ML-DSA-87 signed
    // envelope bound to its route, this control plane and a fresh nonce, so the signature is
    // the authentication. Instances hold no internal token. Listed in
    // `tests/auth_gate_wiring.rs` PUBLIC_BY_DESIGN.
    app = app.merge(instance_routes);
    // Catalog discovery (noetl/ai-meta#548 Phase 2). `/api/catalog/peer/resolve` is a
    // signed envelope admitted by the instance gate (PUBLIC_BY_DESIGN, like the routes
    // above); `/api/catalog/locate` carries the internal token in its extractor.
    if let Some(catalog_peer_routes) = catalog_peer_routes {
        app = app.merge(catalog_peer_routes);
    }
    // Cross-instance execution. `/api/catalog/peer/execute|execution` are signed
    // envelopes admitted by the instance gate (purposes catalog.execute /
    // catalog.execution); `/api/catalog/remote/calls/{id}` is the read surface
    // the caller's own workers poll, like `/api/executions/{id}`.
    if let Some(catalog_remote_routes) = catalog_remote_routes {
        app = app.merge(catalog_remote_routes);
    }

    if let Some(ehgraph_routes) = ehgraph_routes {
        app = app.nest(noetl_server::ehgraph_embedded::MOUNT, ehgraph_routes);
    }

    app.layer(TraceLayer::new_for_http()).layer(cors)
}

/// Resolve the at-rest encryption key (noetl/ai-meta#61, Phase 1a).
///
/// Security policy:
/// - `NOETL_ENCRYPTION_KEY` (base64-encoded 32-byte key) is the supported
///   source of a real key. When set + non-empty, it is used.
/// - When absent/empty, the server **fails closed** (refuses to start) —
///   the old silent fallback to a hardcoded all-zeros key is removed.
/// - The only exception is the explicit non-production escape hatch
///   `NOETL_ALLOW_INSECURE_DEFAULT_KEY=true` (for kind / local dev), which
///   generates a **random ephemeral** key (never a shared/known constant)
///   and logs a loud warning. Credentials encrypted under it do NOT survive
///   a restart — set `NOETL_ENCRYPTION_KEY` for stable dev data.
///
/// Pure helper (env-free) so it is unit-testable without mutating process env.
fn resolve_encryption_key(key_env: Option<String>, allow_insecure: bool) -> anyhow::Result<String> {
    if let Some(k) = key_env {
        if !k.trim().is_empty() {
            return Ok(k);
        }
    }
    if allow_insecure {
        use base64::Engine as _;
        use rand::RngCore;
        let mut key = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut key);
        let b64 = base64::engine::general_purpose::STANDARD.encode(key);
        tracing::warn!(
            "NOETL_ENCRYPTION_KEY is not set and NOETL_ALLOW_INSECURE_DEFAULT_KEY is \
             enabled: generated a RANDOM ephemeral key for this process. Encrypted \
             credentials will NOT decrypt after a restart. Never use in production."
        );
        return Ok(b64);
    }
    anyhow::bail!(
        "NOETL_ENCRYPTION_KEY is not set. Refusing to start: the insecure all-zeros \
         default key was removed (noetl/ai-meta#61). Provide a base64-encoded 32-byte \
         key via NOETL_ENCRYPTION_KEY (production), or set \
         NOETL_ALLOW_INSECURE_DEFAULT_KEY=true for ephemeral non-production use."
    )
}

/// Read the encryption key from the environment, applying the fail-closed
/// policy in `resolve_encryption_key`.
fn get_encryption_key() -> anyhow::Result<String> {
    let key_env = std::env::var("NOETL_ENCRYPTION_KEY").ok();
    let allow_insecure = std::env::var("NOETL_ALLOW_INSECURE_DEFAULT_KEY")
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false);
    resolve_encryption_key(key_env, allow_insecure)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Load environment variables from .env file if present
    dotenvy::dotenv().ok();

    // noetl/ai-meta#267 Tier 2 — hydrate <VAR> from <VAR>_FILE for the three
    // bootstrap secrets, BEFORE any thread is spawned and before any config is
    // read.  Inert unless a *_FILE variable is set.  Placement is load-bearing
    // and pinned by file_env::tests::hydrate_is_called_at_the_top_of_main.
    let secret_sources = noetl_server::secrets::file_env::hydrate();

    // Initialize tracing
    init_tracing();

    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        "Starting NoETL Control Plane"
    );

    // Report WHERE each bootstrap secret came from — never what it is.
    for (var, source) in &secret_sources {
        noetl_server::metrics::record_secret_source(var, source.as_str());
        tracing::info!(
            target: "noetl_server::secrets",
            var, source = source.as_str(),
            "bootstrap secret source resolved"
        );
    }

    // noetl/ai-meta#303 — pin the auth-gate series for the mode this process is
    // actually in, so a 0 means "has not happened" rather than "old binary".
    {
        use noetl_server::auth_gate::ModeSource;
        let (m, source) = noetl_server::auth_gate::mode_with_source();
        noetl_server::metrics::init_internal_auth_series(m.as_str());
        tracing::info!(
            target: "noetl_server::auth_gate",
            mode = m.as_str(),
            "internal auth gate mode"
        );
        // noetl/noetl#84 F1: an UNSET or unrecognised mode silently means
        // shadow. Say so, so it cannot be mistaken for an explicit choice. The
        // raw value is not logged (a misplaced token must not reach the log).
        if source != ModeSource::Explicit {
            tracing::warn!(
                target: "noetl_server::auth_gate",
                mode = m.as_str(),
                reason = if source == ModeSource::Unset { "unset" } else { "unrecognized" },
                "NOETL_INTERNAL_AUTH_MODE is unset or not one of shadow|enforce|off: the \
                 internal auth gate fell back to shadow, so privileged routes \
                 (credentials, keychain, internal) are NOT rejected without a token. \
                 The default will become enforce in a future release (staged plan, \
                 noetl/noetl#84); set NOETL_INTERNAL_AUTH_MODE explicitly."
            );
        }
    }

    noetl_server::metrics::init_executions_limit_series();

    // Publish the version and pin the known label sets, unconditionally and
    // before any configuration branch can skip them.  `Registry::gather` prunes
    // empty metric families, so a labelled metric is ABSENT from /metrics until
    // a child series exists — and absent cannot be told apart from "this binary
    // is too old to have it".  The version line above answers that question in
    // the log, which is exactly the wrong place: it scrolls away, on a workload
    // whose /metrics is what anyone actually queries (noetl/ai-meta#238).
    noetl_server::metrics::init_build_info();
    noetl_server::metrics::init_ehdb_command_publish_failed_series();
    noetl_server::metrics::init_event_ingest_publish_skipped_series();
    // noetl/ai-meta#155 — pin the emit-path phase split.
    noetl_server::metrics::init_event_ingest_phase_series();
    noetl_server::metrics::init_nonconvergence_sweep_series();
    noetl_server::metrics::init_orphan_sweep_series();
    // noetl/ai-meta#342 — pin the repair-sweep series so a healthy sweep reads 0
    // rather than being absent. Unconditional: pinning inside the armed branch
    // would leave the series missing on exactly the configuration whose silence
    // someone would be trying to read.
    noetl_server::metrics::pin_ehdb_mirror_repair_outcomes();
    noetl_server::metrics::init_reconcile_giveup_series();
    noetl_server::metrics::init_db_pool_series();
    noetl_server::metrics::init_ehdb_publish_deferred_series();
    noetl_server::metrics::init_sink_state_series();
    noetl_server::metrics::init_catalog_delete_series();
    noetl_server::metrics::init_parity_and_dedup_series();
    noetl_server::metrics::init_ehdb_crossstore_series();
    // noetl/ai-meta#332 step 5 — pinned so an unrun shadow reads 0, not absent.
    noetl_server::metrics::init_embedded_shadow_series();
    noetl_server::metrics::init_chain_populate_series();
    // noetl/ai-meta#506 — pinned even when the sweeper is off, so `hours` reads 0.
    noetl_server::metrics::init_chain_retention_series();
    noetl_server::metrics::init_floor_refinement_series();
    // noetl/ai-meta#455 — pinned so "the server never registered itself" reads as
    // `registered` staying 0 rather than as an absent series. Before this, the
    // registry's only evidence of not running was silence.
    noetl_server::metrics::init_runtime_registry_series();
    noetl_server::metrics::init_instance_series();
    noetl_server::metrics::init_ehdb_retention_series();
    noetl_server::metrics::init_replica_reality_series();
    // noetl/ai-meta#366 — pin the chain-certificate series so a zero reads as a
    // zero rather than as an absent family (see init_chain_cert_series).
    noetl_server::metrics::init_chain_cert_series();
    noetl_server::metrics::init_chain_head_hydrate_series();
    noetl_server::metrics::init_projected_unlinked_series();
    noetl_server::metrics::init_chain_root_invariant_series();
    noetl_server::metrics::init_materialize_outcome_series();
    noetl_server::metrics::init_embedded_read_series();
    noetl_server::metrics::init_projection_serve_refusal_series();
    noetl_server::metrics::init_ehdb_eventlog_mirror_series();
    noetl_server::metrics::init_ehdb_eventlog_mirror_queue_series();
    noetl_server::metrics::init_ehdb_projection_series();
    noetl_server::metrics::init_result_tier_gc_series();
    noetl_server::metrics::init_credential_seal_series();
    noetl_server::metrics::init_system_plugin_seed_series();
    noetl_server::metrics::init_secret_refresh_series();
    noetl_server::metrics::init_command_row_insert_series();
    noetl_server::metrics::init_unlabelled_series();
    noetl_server::handlers::auth_verify::init_verify_series();

    // Load configuration
    // A malformed NOETL_* value is fatal. Every field has a default, so this
    // only fails on a value that does not parse. Falling back to
    // `AppConfig::default()` here would silently reset EVERY field, which is
    // how the 2026-11-16 outage started. envy names the variable without the
    // NOETL_ prefix ("... provided by EVENT_PUBLISH_BATCH").
    let app_config = AppConfig::from_env().map_err(|e| {
        tracing::error!(error = %e, "Invalid NOETL_* app config; refusing to start");
        anyhow::anyhow!("invalid NOETL_* app config (variable NOETL_<name>): {e}")
    })?;

    let db_config = DatabaseConfig::from_env().unwrap_or_else(|e| {
        tracing::warn!(error = %e, "Failed to load database config, using defaults");
        DatabaseConfig::default()
    });

    tracing::info!(
        host = %app_config.host,
        port = app_config.port,
        debug = app_config.debug,
        "Configuration loaded"
    );

    // Create database connection pool (legacy single pool — kept
    // as the cluster-wide pool in DbPoolMap's fallback branch
    // and as `AppState.db` for handlers that haven't migrated
    // to the pool map yet, per R4-2).
    let db_pool = create_pool(&db_config).await?;

    // Phase F R4-2 of noetl/ai-meta#49: load sharding config
    // and build the DbPoolMap.  When NOETL_SHARDS is empty
    // (today's default), DbPoolMap::new short-circuits to a
    // single-pool fallback that wraps `db_pool` itself —
    // behaviour bit-identical to pre-R4 single-host deployments.
    let sharding_config = match ShardingConfig::from_env() {
        Ok(c) => {
            noetl_server::metrics::set_sharding_config_parse_failed(false);
            c
        }
        Err(e) => {
            // The fallback is safe but SILENT: an operator who configured
            // sharding gets none of it.  The gauge survives the boot this
            // warning describes (noetl/ai-meta#238).
            noetl_server::metrics::set_sharding_config_parse_failed(true);
            tracing::warn!(
                error = %e,
                "Failed to parse NOETL_SHARDS / NOETL_CLUSTER_DSN; falling back to single-pool mode"
            );
            ShardingConfig::default()
        }
    };
    let pools = if sharding_config.is_disabled() {
        DbPoolMap::from_single_pool(db_pool.clone())
    } else {
        DbPoolMap::new(&db_config, &sharding_config).await?
    };
    tracing::info!(
        shard_count = pools.shard_count(),
        single_pool_mode = pools.is_single_pool(),
        "Database pool map ready"
    );

    // Connect to NATS (optional)

    // Get encryption key (fails closed if unset; see resolve_encryption_key).
    let encryption_key = get_encryption_key()?;

    // Create application state first so the snowflake generator
    // (Phase F R1.5 of noetl/ai-meta#49) is initialized once and
    // shared with the services below.  Services that need to mint
    // ids take a clone of `state.snowflake` (an `Arc`).
    let state = AppState::new(db_pool.clone(), pools, app_config.clone());
    // ⭐⭐ Chain-head hydration. Without it the chain edge is stamped from a
    // per-process, non-durable map, so after a restart the next event for a
    // still-running execution becomes a second chain ROOT — measured in kind
    // 2026-09-28 as 534 of 595 executions carrying more than one null-prev root
    // (noetl/ai-meta#357). Installed unconditionally: a correct chain link is not a
    // feature to gate, and with no chain store armed it only makes the existing
    // `prev_event_id` column right.
    state.chain_heads.set_hydrator(Some(std::sync::Arc::new(
        noetl_server::db::queries::event_chain::PgChainHeadHydrator::new(db_pool.clone()),
    )));

    // Background reconcile poller (noetl/ai-meta#101 block b): periodically
    // force-advances any cached execution that got stuck on a missed
    // non-triggering straggler, so the orchestrator never permanently stalls
    // under DB backpressure (e.g. a small Cloud SQL tier behind PgBouncer).
    handlers::events::spawn_orchestrator_reconciler(state.clone());
    // noetl/ai-meta#561: re-drive local-drive claims whose worker went away.
    if state.config.server_advance_api && state.config.local_drive_sweep {
        handlers::advance::spawn_claim_sweeper(state.clone());
    }
    // noetl/ai-meta#559 2b: resume parked awaits (wake-driven + a 5 s sweep).
    if state.config.playbook_await_park {
        tracing::warn!(
            "NOETL_PLAYBOOK_AWAIT_PARK=ON — awaiting kind: playbook steps may park and free \
             their slot; the server resumes them (noetl/ai-meta#559)"
        );
        noetl_server::services::await_park::spawn(state.clone());
    }

    // Orphaned-command guardrail sweep (zombie-exec fix; refs #154/#161/#163):
    // terminates append-only (playbook.failed) any RUNNING execution whose head
    // outstanding command.claimed is owned by a dead worker (rolled/crashed pod
    // absent or stale in noetl.runtime) — so a worker roll auto-recovers instead
    // of re-driving __orchestrate__ forever.  Default OFF
    // (NOETL_ORPHAN_SWEEP_ENABLED); the task spawns but scans nothing until ops
    // flips it on, so this is behavior-neutral until enabled.
    handlers::orphan_sweep::spawn_orphan_command_sweep(state.clone());

    // Systemic non-convergence sweep (noetl/ai-meta#227 part B): terminates
    // append-only (playbook.failed) any execution whose watermark — its newest
    // event of any type — has not moved for the grace period, while no live
    // worker holds an outstanding command and no external callback is pending.
    // Covers the shapes the orphan sweep above is structurally blind to (never
    // claimed, no successor issued, imported history), which is most of them.
    // Default OFF (NOETL_NONCONVERGENCE_SWEEP_ENABLED); behavior-neutral until
    // ops flips it on.
    handlers::nonconvergence_sweep::spawn_nonconvergence_sweep(state.clone());

    // EHDB cross-store parity sampler (noetl/ai-meta#258).  Default-off; the
    // task returns immediately unless NOETL_EHDB_CROSSSTORE_PARITY_ENABLED is
    // set AND the interval is non-zero.
    // Arm the async mirror queue before the listener binds, so the gauge that
    // says whether this process is async is true from the first scrape rather
    // than from the first mirrored event.
    handlers::ehdb_eventlog_mirror_queue::init();
    // #265 G3 — the projection tier's own queue, with its own window. Passed
    // the tolerance rather than reading it inside, so the pairing check is a
    // pure function the tests can drive without a process. Publishing the
    // window here too means the running value is readable off /metrics instead
    // of off the Deployment spec, which is a different representation and can
    // disagree with what the process actually parsed.
    let projection_lag_tolerance = handlers::ehdb_projection_parity::parity_lag_tolerance_secs();
    noetl_server::metrics::set_ehdb_projection_parity_lag_tolerance(projection_lag_tolerance);
    handlers::ehdb_projection_mirror_queue::init(projection_lag_tolerance);
    // Publish the comparator's window so the ops alert reads the configured
    // value instead of a copy of it (noetl/ai-meta#155).
    noetl_server::metrics::set_ehdb_crossstore_parity_lag_tolerance(
        state.config.ehdb_crossstore_parity_lag_tolerance_secs,
    );
    handlers::ehdb_parity::spawn_crossstore_parity_sampler(state.clone());
    handlers::ehdb_projection_parity::spawn_projection_parity_sampler(state.clone());
    // noetl/ai-meta#362 — publish the one-root invariant on /metrics.
    //
    // ⚠ Without this the gauge only moves when someone calls the gated endpoint, so
    // on a running cluster it sits at 0 — indistinguishable from healthy.
    handlers::chain_populate::spawn_root_invariant_sampler(state.clone());
    // noetl/ai-meta#506 — delete chain partitions nothing will read again. Default
    // OFF (`NOETL_CHAIN_RETENTION_HOURS`); the store refills ~17k inodes/day without it.
    handlers::chain_retention::spawn_chain_retention_sweeper(state.clone());
    // noetl/ai-meta#317 — sample the shared pool so exhaustion is visible.
    // Cheap: two atomic reads off the sqlx handle every 15s, no query.
    {
        let st = state.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(15)).await;
                let p = st.pools.cluster();
                noetl_server::metrics::set_db_pool(p.size() as i64, p.num_idle() as i64);
            }
        });
    }

    // CQRS write-path cutover (noetl/ai-meta#103 phase 2d-3): when
    // `NOETL_EVENT_INGEST_PUBLISH_ONLY` is on, server-originated events publish to
    // `noetl_events` instead of INSERTing — the materializer is the sole writer.
    // Loud at startup because it changes the durability boundary.  Every
    // server-originated producer — including ExecutionService cancel/finalize —
    // now routes through the chokepoint, so the server writes ZERO noetl.event
    // rows under the gate (the materializer is the only writer).
    if app_config.event_ingest_publish_only {
        if state.ehdb_event_publisher.is_some() {
            tracing::warn!(
                target: "noetl_server::startup",
                "NOETL_EVENT_INGEST_PUBLISH_ONLY=ON — ALL server-originated noetl.event writes PUBLISH to the EHDB events feed (the materializer is the sole writer; the server writes zero event rows)"
            );
        } else {
            tracing::error!(
                target: "noetl_server::startup",
                "NOETL_EVENT_INGEST_PUBLISH_ONLY set but NO event transport is configured — falling back to synchronous INSERT (gate inert). Set NOETL_EVENT_BUS=ehdb + NOETL_EVENT_BUS_WRITER_ADDRS."
            );
        }
    }

    // Create services. The wallet's envelope cipher is built once over the
    // configured KEK provider (NOETL_KMS_PROVIDER: `local` default, or
    // `gcp-kms` over Cloud KMS — noetl/ai-meta#61 Phase 2) and shared between
    // the credential and keychain services.
    let catalog_service = CatalogService::new(db_pool.clone());
    let wallet_cipher = noetl_server::crypto::build_envelope_cipher(&encryption_key)?;
    let wallet_cipher_for_router = wallet_cipher.clone();

    // Secrets Wallet Phase 7b.2 — `noetl.secret_audit` table is owned
    // entirely by noetl/server (no other component writes to it), so a
    // CREATE TABLE IF NOT EXISTS at startup is the right shape — no
    // out-of-band migration step required for first-boot deployments.
    noetl_server::db::queries::secret_audit::ensure_table(&db_pool).await?;

    // Result-store MVP (noetl/ai-meta#70) — same idempotent startup-DDL
    // pattern as secret_audit above.  The table is server-owned end-to-end;
    // no out-of-band migration required.
    noetl_server::db::queries::result_store::ensure_table(&db_pool).await?;
    // Sink-state feed (noetl/ai-meta#199 Slice B) — the server-visible set of
    // executions holding un-sunk business context, so the result-tier GC never
    // reclaims it. Same idempotent startup-DDL pattern; server-owned end-to-end.
    noetl_server::db::queries::sink_pending::ensure_table(&db_pool).await?;
    // Plug-in module registry (noetl/ai-meta#105 Round 4) — the durable backing
    // for the system worker pool's wasmtime PluginSource.  Same idempotent
    // startup-DDL pattern; server-owned end-to-end.
    noetl_server::db::queries::plugin_module::ensure_table(&db_pool).await?;
    // Catalog soft delete (noetl/ai-meta#237) — `archived_at` lets an entry
    // with execution history be retired without violating the append-only
    // event FK that makes a hard delete impossible.  Additive, nullable,
    // defaults NULL, so it is a no-op for every existing row.
    //
    // ⚠ NON-FATAL by design.  `noetl.catalog` is NOT owned by the role the
    // server connects as (kind: owner `demo`, connection `noetl`), and Postgres
    // requires ownership to ALTER a table.  Making this fatal crash-looped the
    // server on first boot — caught in kind before it reached production.
    //
    // A server that cannot add an OPTIONAL column must still start: the column
    // only enables soft delete, and every other code path is unaffected by its
    // absence.  Same shape as `seed_system_plugins` below, which is non-fatal
    // for the same reason.
    //
    // When the column is missing, the archive path reports a clear, actionable
    // error rather than a 500 (see `services::catalog::archive`).  Adding it
    // needs a privileged role and is an operator action.
    if let Err(e) = noetl_server::db::queries::catalog::ensure_archived_column(&db_pool).await {
        tracing::warn!(
            error = %e,
            "could not ensure noetl.catalog.archived_at (needs table ownership); \
             soft delete will report it is unavailable until an operator adds the column"
        );
    }
    // Content-addressed catalog tables (noetl/ai-meta#548). Best-effort create,
    // then detect: absent tables leave every CAS flag behaving as off.
    noetl_server::services::catalog_cas::ensure_schema(&db_pool).await;
    noetl_server::services::catalog_remote::ensure_schema(&db_pool).await;
    // noetl/ai-meta#559 2b: the parked-await table; only with the flag on.
    if state.config.playbook_await_park {
        noetl_server::services::await_park::ensure_schema(&db_pool).await;
    }
    if noetl_server::services::catalog_cas::ready() {
        let pool = db_pool.clone();
        tokio::spawn(async move {
            let n = noetl_server::services::catalog_cas::backfill_digests(&pool, 20_000).await;
            tracing::info!(rows = n, "catalog CAS digest backfill done");
        });
    }
    // Seed built-in system plug-ins (noetl/ai-meta#108 slice 3) — the
    // server-owned `system/orchestrate` (+ future built-ins) compiled to wasm32
    // and baked into the image are registered into noetl.plugin_module on boot,
    // so the worker pool can fetch them without an out-of-band operator POST.
    // Non-fatal: a seed failure must not block the server from starting.
    match noetl_server::system_plugins::seed_system_plugins(&db_pool).await {
        Ok(0) => {}
        Ok(n) => tracing::info!(count = n, "seeded built-in system plug-ins"),
        Err(e) => tracing::warn!(error = %e, "failed to seed system plug-ins; continuing"),
    }
    // Object store (noetl/ai-meta#105 Round 5) — durable Feather tier backing a
    // plug-in's `noetl.object_put`. Same idempotent startup-DDL pattern.
    noetl_server::db::queries::object_store::ensure_table(&db_pool).await?;
    // Model/dataset/eval/release registry (noetl/ai-meta#146 G3) — the typed,
    // versioned catalog index the SLM MLOps stages write to, built on the #104
    // object backend.  Additive + flag-gated: the table is created (and the
    // `/api/internal/registry/*` routes mounted) only when
    // NOETL_REGISTRY_ENABLED is set, so default deployments see no new schema.
    if noetl_server::registry_enabled() {
        noetl_server::db::queries::registry::ensure_table(&db_pool).await?;
        tracing::info!("registry (#146 G3) enabled: noetl.registry ready");
    }
    // Opt-in subscription dedup window (noetl/ai-meta#90 Phase 7, RFC §10
    // OQ1) — same idempotent startup-DDL pattern.  The table is server-owned
    // (only /api/execute writes it) and bounded by age; dedup is opt-in per
    // subscription so the table stays empty unless a critical stream uses it.
    noetl_server::db::queries::subscription_dedup::ensure_table(&db_pool).await?;
    // One-level event chain (RFC #115 Phase 2, noetl/ai-meta#115 §4) — add the
    // additive `prev_event_id` link to noetl.event + noetl.command so the
    // populate-on-emit code never writes a column the running DB is missing
    // (the gate-off INSERT binds an explicit column list).  Idempotent; the
    // the schema this expects is db/ddl/postgres/schema_ddl.sql in this repo
    // (still provisioned from noetl/noetl's copy until ops repoints).
    noetl_server::db::queries::event_chain::ensure_columns(&db_pool).await?;
    // Provision the dead-letter landing spot the same way: idempotent, and a
    // permission failure is logged rather than fatal.  Without the table the
    // materializer refuses to ack poison, so the drain stays blocked instead of
    // dropping an event — safe, but it needs to be visible in the log.
    noetl_server::db::queries::event_dead_letter::ensure_table(&db_pool).await?;
    // kind: Subscription (noetl/ai-meta#90 Phase 2) — seed the `subscription`
    // resource kind so a catalog register doesn't trip the
    // `noetl.catalog.kind -> noetl.resource(name)` FK.  Idempotent.
    noetl_server::db::queries::catalog::ensure_builtin_kinds(&db_pool).await?;
    // Keychain is the execution-scoped cache for credential resolution
    // (Secrets Wallet Phase 3c), so it is built first + shared into the
    // credential service.
    let keychain_service = KeychainService::new(db_pool.clone(), wallet_cipher.clone());
    let credential_service =
        CredentialService::new(db_pool.clone(), wallet_cipher, keychain_service.clone());
    // `db://` catalog sources resolve their credential alias here (#548).
    noetl_server::services::catalog_sources::set_credentials(credential_service.clone());
    // Phase F R4-4b: ExecutionService now takes the DbPoolMap so
    // its per-execution methods route via pool_for(execution_id)
    // and `list()` fan-outs via for_each_shard.  In single-pool
    // fallback mode this is the same handle as db_pool.
    // Pass the full `state` so the service's cancel/finalize paths can
    // route their noetl.event writes through the emit_event chokepoint
    // (noetl/ai-meta#103 2d-3) — honouring NOETL_EVENT_INGEST_PUBLISH_ONLY.
    let execution_service =
        ExecutionService::new(state.pools.clone(), state.snowflake.clone(), state.clone());

    // noetl/ai-meta#459 — the archive pass.
    //
    // ⚠⚠ THIS SPAWN IS THE PIECE THAT WAS MISSING. P1-P6 shipped the config, the archive,
    // the verify, the floor, the prune and the retrieval API, and nothing called any of
    // them: `archive_execution_indexed`, `verify_archived`, `archive_state`, `export_floor`
    // and `export_scan` all had ZERO callers outside their own module. So
    // `NOETL_EHDB_ARCHIVE_ENABLED=true` would have archived nothing while every flag and
    // metric read exactly as a working deployment does.
    //
    // A no-op unless the bucket AND the flag are both set, so this line changes nothing
    // until an operator asks for it.
    noetl_server::services::event_archive::spawn_archive_pass(execution_service.clone());
    // noetl/ai-meta#460 B2 — the OTHER half of the age-seal trigger. Without this spawn the
    // configured `seal_max_age` never fires on an idle shard, which is the only shard it
    // exists for.
    if let Some(engine) = noetl_server::handlers::ehdb_embedded::engine_handle() {
        noetl_server::handlers::ehdb_embedded::spawn_tail_replication_task(engine.clone());
        noetl_server::handlers::ehdb_embedded::spawn_age_seal_task(engine);
    }
    // Same TTL the orphan / nonconvergence sweeps enforce, so the pool report
    // and dispatch can never disagree about which workers are alive.
    let runtime_service = RuntimeService::new(
        db_pool.clone(),
        state.snowflake.clone(),
        state.config.orphan_worker_ttl_secs,
    );

    // Phase D R5 Round 1 (noetl/ai-meta#49 → noetl/server#148).
    // Replay engine — per-execution event reconstruction; uses
    // `state.pools` for shard-aware reads of `noetl.event`.
    let replay_service = ReplayService::new(state.pools.clone());

    // Result-store service (noetl/ai-meta#70).  Uses the cluster-wide
    // pool (same as catalog / credential) because `noetl.result_store`
    // is a server-owned table — not per-execution-shard.  The
    // `execution_id` column is present for data locality but the
    // table itself is cluster-scoped in the MVP.
    let result_store_service = ResultStoreService::new(db_pool.clone(), state.snowflake.clone());

    // Build the router
    // noetl/ai-meta#342 — the mirror-repair sweep. A no-op unless armed, so the
    // decision lives in one place (the flag), not split across a call site.
    noetl_server::handlers::ehdb_mirror_repair_sweep::spawn(state.clone());

    // noetl/ai-meta#455 P1-P4 — register this instance in the D8 runtime registry and
    // keep its lease renewed.
    //
    // ⚠ Before the listener binds, so an instance is discoverable from the moment it can
    // serve rather than one heartbeat later.
    //
    // ⚠ Neither call can fail a start: `self_register` swallows and logs, and the
    // heartbeat task is spawned only when the store opened. A registry that can take the
    // server down would be a liability rather than a capability — the same posture the
    // embedded shadow is written under.
    noetl_server::runtime_registry::self_register();
    noetl_server::runtime_registry::spawn_heartbeat();

    // Embedded ehgraph `noetl-cluster` (noetl/ehgraph E2/E4). Inert unless
    // NOETL_EHGRAPH_EMBEDDED=true. Opened before the listener binds so the graph is
    // reachable from the first request. A refusal (no single-writer declaration, a
    // multi-replica config, a newer on-disk format) is logged at ERROR and served as
    // 503 under its mount. It never takes the control plane down.
    let ehgraph = noetl_server::ehgraph_embedded::Embedded::start(&app_config).await;
    let ehgraph_routes = ehgraph.router();

    let app = build_router(
        state,
        db_pool,
        catalog_service,
        credential_service,
        keychain_service,
        execution_service,
        runtime_service,
        replay_service,
        result_store_service,
        wallet_cipher_for_router,
        ehgraph_routes,
    );

    // Bind to address
    let addr: SocketAddr = app_config.bind_address().parse()?;

    // Phase 4a (noetl/ai-meta#61): opt-in TLS / mTLS listener.  Plain HTTP
    // (unchanged default) unless NOETL_TLS_CERT + NOETL_TLS_KEY are set;
    // NOETL_TLS_CLIENT_CA additionally requires + verifies client certs (mTLS),
    // so the worker↔server credential channel is authenticated + encrypted.
    match noetl_server::tls::tls_params_from_env()? {
        Some(params) => {
            let mtls = params.mtls();
            let server_config = noetl_server::tls::build_server_config(&params)?;
            let rustls_config = axum_server::tls_rustls::RustlsConfig::from_config(
                std::sync::Arc::new(server_config),
            );
            tracing::info!(address = %addr, tls = true, mtls, "Server listening (TLS)");
            let handle = axum_server::Handle::new();
            let shutdown_handle = handle.clone();
            tokio::spawn(async move {
                shutdown_signal().await;
                shutdown_handle.graceful_shutdown(Some(std::time::Duration::from_secs(10)));
            });
            axum_server::bind_rustls(addr, rustls_config)
                .handle(handle)
                .serve(app.into_make_service())
                .await?;
        }
        None => {
            let listener = TcpListener::bind(addr).await?;
            tracing::info!(address = %addr, "Server listening");
            axum::serve(listener, app)
                .with_graceful_shutdown(shutdown_signal())
                .await?;
        }
    }

    // The mirror queue holds authoritative events that are not yet in the tier.
    // Dropping them on SIGTERM would produce a permanent `missing_event`
    // divergence on a `primary`-serving tier with nothing pointing at the cause
    // (noetl/ai-meta#155). Bounded, and a no-op when the queue is disabled.
    noetl_server::handlers::ehdb_eventlog_mirror_queue::flush_on_shutdown().await;
    // A snapshot still queued at exit never reaches the tier, and the
    // comparator reports it as a divergence for as long as the row lives.
    noetl_server::handlers::ehdb_projection_mirror_queue::flush().await;
    // Drain in-flight graph calls and release the data-directory lock, so a
    // restart or a restore never finds the directory still held.
    ehgraph.shutdown().await;

    tracing::info!("Server shutdown complete");

    Ok(())
}

/// Wait for shutdown signal (Ctrl+C or SIGTERM).
async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("Failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("Failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {
            tracing::info!("Received Ctrl+C, starting graceful shutdown");
        }
        _ = terminate => {
            tracing::info!("Received SIGTERM, starting graceful shutdown");
        }
    }
}

#[cfg(test)]
mod encryption_key_tests {
    use super::resolve_encryption_key;

    #[test]
    fn uses_explicit_key_when_present() {
        let k = resolve_encryption_key(Some("dGVzdC1rZXk=".to_string()), false).unwrap();
        assert_eq!(k, "dGVzdC1rZXk=");
    }

    #[test]
    fn fails_closed_when_absent_and_not_insecure() {
        assert!(resolve_encryption_key(None, false).is_err());
    }

    #[test]
    fn fails_closed_when_empty_and_not_insecure() {
        assert!(resolve_encryption_key(Some("   ".to_string()), false).is_err());
    }

    #[test]
    fn insecure_escape_hatch_generates_a_key() {
        // Random ephemeral key (base64 of 32 bytes) when the explicit flag is on.
        let k = resolve_encryption_key(None, true).unwrap();
        assert!(!k.is_empty());
        // Two calls produce different keys (random, not a shared constant).
        let k2 = resolve_encryption_key(None, true).unwrap();
        assert_ne!(k, k2);
    }

    #[test]
    fn explicit_key_wins_over_insecure_flag() {
        let k = resolve_encryption_key(Some("ZXhwbGljaXQ=".to_string()), true).unwrap();
        assert_eq!(k, "ZXhwbGljaXQ=");
    }
}
