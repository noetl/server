//! Session-validate decoding must accept `auth.users.user_id` as INT8 or INT4.
//!
//! https://github.com/noetl/server/issues/546 — `POST /api/auth/session/validate`
//! used to decode `user_id` as `i32` (INT4). Against the e2e auth schema
//! (`user_id BIGSERIAL`) sqlx failed with "Rust type i32 (as SQL type INT4) is
//! not compatible with SQL type INT8", and the gateway answered 502 on a
//! cache miss. Prod columns are believed to still be INT4, so the handlers
//! CAST `user_id` to `bigint` and decode as `i64` to accept both.
//!
//! ⚠ Gated on `NOETL_TEST_DATABASE_URL` and skipped when absent, so CI without
//! a database stays green. The unit-level JSON guard lives next to
//! `session_user_json` in `src/handlers/auth.rs`.
//!
//! Run locally:
//!   NOETL_TEST_DATABASE_URL=postgres://postgres:x@127.0.0.1:15443/postgres \
//!     cargo test --test auth_user_id_int8_decode -- --nocapture

use serial_test::serial;

async fn pool() -> Option<sqlx::PgPool> {
    let url = std::env::var("NOETL_TEST_DATABASE_URL").ok()?;
    Some(sqlx::PgPool::connect(&url).await.expect("connect"))
}

async fn decode_session(
    pool: &sqlx::PgPool,
    token: &str,
) -> (i64, String, Option<String>, Option<String>) {
    // Same SELECT (including ::bigint) and row type as `validate_session`.
    #[allow(clippy::type_complexity)]
    let row: Option<(
        i64,
        Option<String>,
        String,
        Option<String>,
        bool,
        Option<String>,
    )> = sqlx::query_as(
        r#"
        SELECT
            s.user_id::bigint,
            s.expires_at::text AS expires_at,
            u.email,
            u.display_name,
            CASE
                WHEN s.expires_at < NOW() THEN false
                WHEN NOT s.is_active THEN false
                WHEN NOT u.is_active THEN false
                ELSE true
            END AS session_valid,
            u.auth0_id
        FROM auth.sessions s
        JOIN auth.users u ON s.user_id = u.user_id
        WHERE s.session_token = $1
        "#,
    )
    .bind(token)
    .fetch_optional(pool)
    .await
    .expect("user_id must decode as i64 (INT4 or INT8)");

    let (decoded_id, _expires_at, email, display_name, session_valid, auth0_id) =
        row.expect("seeded session must be found");
    assert!(session_valid, "fresh session must be valid");
    (decoded_id, email, display_name, auth0_id)
}

async fn seed_user_and_session(pool: &sqlx::PgPool, user_id: i64, token: &str, email: &str) {
    sqlx::query("DELETE FROM auth.sessions WHERE session_token = $1")
        .bind(token)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM auth.users WHERE user_id = $1 OR email = $2")
        .bind(user_id)
        .bind(email)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        r#"
        INSERT INTO auth.users (user_id, auth0_id, email, display_name, is_active)
        VALUES ($1, $2, $3, $4, true)
        "#,
    )
    .bind(user_id)
    .bind(format!("auth0|{user_id}"))
    .bind(email)
    .bind("User 546")
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"
        INSERT INTO auth.sessions (user_id, session_token, expires_at, is_active)
        VALUES ($1, $2, NOW() + INTERVAL '1 hour', true)
        "#,
    )
    .bind(user_id)
    .bind(token)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
#[serial]
async fn session_validate_decodes_a_user_id_above_i32_max() {
    let Some(pool) = pool().await else {
        eprintln!("skipped: NOETL_TEST_DATABASE_URL not set");
        return;
    };

    sqlx::query("DROP SCHEMA IF EXISTS auth CASCADE")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("CREATE SCHEMA auth")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        r#"
        CREATE TABLE auth.users (
            user_id BIGSERIAL PRIMARY KEY,
            auth0_id VARCHAR(255) UNIQUE,
            email VARCHAR(255) NOT NULL,
            display_name VARCHAR(255),
            is_active BOOLEAN DEFAULT true
        )
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        r#"
        CREATE TABLE auth.sessions (
            session_id BIGSERIAL PRIMARY KEY,
            user_id BIGINT NOT NULL REFERENCES auth.users(user_id) ON DELETE CASCADE,
            session_token VARCHAR(255) UNIQUE NOT NULL,
            expires_at TIMESTAMPTZ NOT NULL,
            is_active BOOLEAN DEFAULT true
        )
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();

    let user_id: i64 = (i32::MAX as i64) + 1;
    let token = format!("tok-546-int8-{user_id}");
    seed_user_and_session(&pool, user_id, &token, "user546-int8@example.com").await;

    let (decoded_id, email, display_name, auth0_id) = decode_session(&pool, &token).await;
    assert_eq!(decoded_id, user_id);
    assert_eq!(email, "user546-int8@example.com");
    assert_eq!(display_name.as_deref(), Some("User 546"));
    assert_eq!(auth0_id.as_deref(), Some("auth0|2147483648"));
}

#[tokio::test]
#[serial]
async fn session_validate_still_decodes_int4_user_id() {
    let Some(pool) = pool().await else {
        eprintln!("skipped: NOETL_TEST_DATABASE_URL not set");
        return;
    };

    sqlx::query("DROP SCHEMA IF EXISTS auth CASCADE")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("CREATE SCHEMA auth")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        r#"
        CREATE TABLE auth.users (
            user_id SERIAL PRIMARY KEY,
            auth0_id VARCHAR(255) UNIQUE,
            email VARCHAR(255) NOT NULL,
            display_name VARCHAR(255),
            is_active BOOLEAN DEFAULT true
        )
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        r#"
        CREATE TABLE auth.sessions (
            session_id SERIAL PRIMARY KEY,
            user_id INTEGER NOT NULL REFERENCES auth.users(user_id) ON DELETE CASCADE,
            session_token VARCHAR(255) UNIQUE NOT NULL,
            expires_at TIMESTAMPTZ NOT NULL,
            is_active BOOLEAN DEFAULT true
        )
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();

    let user_id: i64 = 7;
    let token = "tok-546-int4-7";
    seed_user_and_session(&pool, user_id, token, "user546-int4@example.com").await;

    let (decoded_id, email, display_name, auth0_id) = decode_session(&pool, token).await;
    assert_eq!(decoded_id, 7);
    assert_eq!(email, "user546-int4@example.com");
    assert_eq!(display_name.as_deref(), Some("User 546"));
    assert_eq!(auth0_id.as_deref(), Some("auth0|7"));
}
