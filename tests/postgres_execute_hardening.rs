//! product-fix plan #2 — `/api/postgres/execute` runs on ONE connection, keeps
//! `search_path` transaction-local, enforces read-only in the database, and
//! applies a statement timeout and a row cap.
//!
//! Every test uses a pool with `max_connections = 1`, so "the next request"
//! deterministically gets the same connection: a leaked `search_path` would be
//! observed, not missed by luck.
//!
//! ⚠ Gated on `NOETL_TEST_DATABASE_URL` and skipped when absent, so CI without a
//! database stays green. Run locally:
//!   NOETL_TEST_DATABASE_URL=postgres://postgres:x@127.0.0.1:15443/postgres \
//!     cargo test --test postgres_execute_hardening -- --nocapture

use noetl_server::error::AppError;
use noetl_server::handlers::database::{
    quote_schema_identifier, run_statement, ExecuteError, ExecuteLimits,
};
use sqlx::postgres::PgPoolOptions;

async fn pool() -> Option<sqlx::PgPool> {
    let url = std::env::var("NOETL_TEST_DATABASE_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())?;
    Some(
        PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("connect"),
    )
}

const LIMITS: ExecuteLimits = ExecuteLimits {
    timeout_ms: 30_000,
    max_rows: 10_000,
};

async fn search_path(pool: &sqlx::PgPool) -> String {
    let rows = run_statement(pool, "SHOW search_path", None, false, LIMITS)
        .await
        .expect("SHOW search_path");
    rows[0]["search_path"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn schema_applies_and_does_not_leak_into_the_pool() {
    let Some(pool) = pool().await else {
        eprintln!("skipped: NOETL_TEST_DATABASE_URL not set");
        return;
    };
    sqlx::query("CREATE SCHEMA IF NOT EXISTS exec_hardening_s")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("CREATE TABLE IF NOT EXISTS exec_hardening_s.only_here (v int)")
        .execute(&pool)
        .await
        .unwrap();

    let before = search_path(&pool).await;
    let schema = quote_schema_identifier("exec_hardening_s").unwrap();

    let rows = run_statement(&pool, "SHOW search_path", Some(&schema), false, LIMITS)
        .await
        .unwrap();
    // The schema is always sent quoted, so SHOW reports it quoted.
    assert_eq!(rows[0]["search_path"], "\"exec_hardening_s\"");

    // An unqualified name resolves through the schema.
    run_statement(
        &pool,
        "SELECT count(*) AS n FROM only_here",
        Some(&schema),
        false,
        LIMITS,
    )
    .await
    .expect("unqualified table resolves via schema");

    // Same (only) connection, no schema: the old search_path is back.
    assert_eq!(search_path(&pool).await, before, "search_path leaked");

    // …and also after a failing statement under a schema.
    let _ = run_statement(
        &pool,
        "SELECT * FROM no_such_table_xyz",
        Some(&schema),
        false,
        LIMITS,
    )
    .await
    .unwrap_err();
    assert_eq!(
        search_path(&pool).await,
        before,
        "search_path leaked on error"
    );
}

#[tokio::test]
async fn read_only_transaction_refuses_a_write_the_keyword_check_allows() {
    let Some(pool) = pool().await else {
        eprintln!("skipped: NOETL_TEST_DATABASE_URL not set");
        return;
    };
    sqlx::query("CREATE SEQUENCE IF NOT EXISTS public.exec_hardening_seq")
        .execute(&pool)
        .await
        .unwrap();
    let sql = "SELECT nextval('public.exec_hardening_seq')";
    assert!(
        noetl_server::handlers::db_routes_policy::is_read_only(sql),
        "precondition: the keyword check lets this through"
    );

    let err = run_statement(&pool, sql, None, true, LIMITS)
        .await
        .unwrap_err();
    assert!(matches!(err, ExecuteError::ReadOnlyViolation), "{err:?}");

    // With a schema too (read-only must still be set first).
    let schema = quote_schema_identifier("public").unwrap();
    let err = run_statement(&pool, sql, Some(&schema), true, LIMITS)
        .await
        .unwrap_err();
    assert!(matches!(err, ExecuteError::ReadOnlyViolation), "{err:?}");

    // A real read still works read-only, with and without schema.
    run_statement(&pool, "SELECT 1 AS one", None, true, LIMITS)
        .await
        .unwrap();
    run_statement(&pool, "SELECT 1 AS one", Some(&schema), true, LIMITS)
        .await
        .unwrap();

    // The connection is not left read-only.
    let rows = run_statement(&pool, "SHOW transaction_read_only", None, false, LIMITS)
        .await
        .unwrap();
    assert_eq!(rows[0]["transaction_read_only"], "off");
}

/// A 25006 the request did not cause (role/database/session-level read-only,
/// under `open` / `gate_execute`) must keep the original database error rather
/// than be reported as the read-only policy refusal.
#[tokio::test]
async fn read_only_state_not_set_by_the_request_keeps_the_database_error() {
    let Some(setup) = pool().await else {
        eprintln!("skipped: NOETL_TEST_DATABASE_URL not set");
        return;
    };
    sqlx::query("CREATE SEQUENCE IF NOT EXISTS public.exec_hardening_seq2")
        .execute(&setup)
        .await
        .unwrap();
    setup.close().await;

    // Session-level read-only stands in for an operator's role/database setting.
    let url = std::env::var("NOETL_TEST_DATABASE_URL").unwrap();
    let ro_session = PgPoolOptions::new()
        .max_connections(1)
        .after_connect(|conn, _meta| {
            Box::pin(async move {
                sqlx::query("SET default_transaction_read_only = on")
                    .execute(conn)
                    .await
                    .map(|_| ())
            })
        })
        .connect(&url)
        .await
        .expect("connect");

    let sql = "SELECT nextval('public.exec_hardening_seq2')";
    let public = quote_schema_identifier("public").unwrap();
    for schema in [None, Some(public.as_str())] {
        let err = run_statement(&ro_session, sql, schema, false, LIMITS)
            .await
            .unwrap_err();
        match err {
            ExecuteError::Other(AppError::Database(sqlx::Error::Database(db))) => {
                assert_eq!(db.code().as_deref(), Some("25006"), "{db:?}")
            }
            other => panic!("schema={schema:?}: expected the original 25006, got {other:?}"),
        }
    }

    // When the request asked for read-only, the same 25006 is the policy refusal.
    let err = run_statement(&ro_session, sql, None, true, LIMITS)
        .await
        .unwrap_err();
    assert!(matches!(err, ExecuteError::ReadOnlyViolation), "{err:?}");
}

#[tokio::test]
async fn non_transactional_statement_still_works_without_schema() {
    let Some(pool) = pool().await else {
        eprintln!("skipped: NOETL_TEST_DATABASE_URL not set");
        return;
    };
    sqlx::query("CREATE TABLE IF NOT EXISTS public.pg_exec_hardening_vac (v int)")
        .execute(&pool)
        .await
        .unwrap();
    // VACUUM cannot run inside a transaction block.
    run_statement(
        &pool,
        "VACUUM public.pg_exec_hardening_vac",
        None,
        false,
        LIMITS,
    )
    .await
    .expect("VACUUM without schema runs outside a transaction");
}

#[tokio::test]
async fn statement_timeout_fires_with_and_without_a_transaction() {
    let Some(pool) = pool().await else {
        eprintln!("skipped: NOETL_TEST_DATABASE_URL not set");
        return;
    };
    let limits = ExecuteLimits {
        timeout_ms: 300,
        max_rows: 10,
    };
    // No transaction: client-side timeout.
    let err = run_statement(&pool, "SELECT pg_sleep(5)", None, false, limits)
        .await
        .unwrap_err();
    assert!(matches!(err, ExecuteError::Timeout { .. }), "{err:?}");

    // Transaction (read-only): server-side statement_timeout.
    let err = run_statement(&pool, "SELECT pg_sleep(5)", None, true, limits)
        .await
        .unwrap_err();
    assert!(matches!(err, ExecuteError::Timeout { .. }), "{err:?}");

    // The pool still works and the timeout did not leak.
    let rows = run_statement(&pool, "SHOW statement_timeout", None, false, LIMITS)
        .await
        .unwrap();
    assert_ne!(rows[0]["statement_timeout"], "300ms");
}

#[tokio::test]
async fn row_cap_fires_instead_of_truncating() {
    let Some(pool) = pool().await else {
        eprintln!("skipped: NOETL_TEST_DATABASE_URL not set");
        return;
    };
    let limits = ExecuteLimits {
        timeout_ms: 30_000,
        max_rows: 5,
    };
    let rows = run_statement(
        &pool,
        "SELECT generate_series(1, 5) AS n",
        None,
        false,
        limits,
    )
    .await
    .expect("exactly at the cap is fine");
    assert_eq!(rows.len(), 5);

    for read_only in [false, true] {
        let err = run_statement(
            &pool,
            "SELECT generate_series(1, 1000000) AS n",
            None,
            read_only,
            limits,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, ExecuteError::TooManyRows { max_rows: 5 }),
            "{err:?}"
        );
    }

    // The connection is usable afterwards.
    run_statement(&pool, "SELECT 1 AS one", None, false, LIMITS)
        .await
        .unwrap();
}

/// The row cap must not leave the pool's only connection draining a huge
/// result: the query below would take ~1000 s to finish (10 ms per row), so
/// the next request only gets a connection quickly if the capped one was
/// closed rather than returned.
#[tokio::test]
async fn row_cap_frees_the_connection_for_the_next_request() {
    let Some(pool) = pool().await else {
        eprintln!("skipped: NOETL_TEST_DATABASE_URL not set");
        return;
    };
    let limits = ExecuteLimits {
        timeout_ms: 30_000,
        max_rows: 5,
    };
    let slow = "SELECT n, pg_sleep(0.01)::text AS s FROM generate_series(1, 100000) AS n";
    for read_only in [false, true] {
        let err = run_statement(&pool, slow, None, read_only, limits)
            .await
            .unwrap_err();
        assert!(
            matches!(err, ExecuteError::TooManyRows { max_rows: 5 }),
            "{err:?}"
        );

        let next = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            run_statement(&pool, "SELECT 1 AS one", None, false, LIMITS),
        )
        .await
        .unwrap_or_else(|_| panic!("pool still busy after the row cap (read_only={read_only})"))
        .unwrap();
        assert_eq!(next[0]["one"], 1);
    }
}
