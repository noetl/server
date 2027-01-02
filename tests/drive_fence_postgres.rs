//! The drive fence on Postgres: what its SQL does when several replicas claim
//! at once. The rules themselves are tested in `services::drive_fence`, without
//! a database.
//!
//! Skipped unless `NOETL_TEST_DATABASE_URL` is set, like
//! `result_tier_newest_postgres.rs`.
//!
//! ```text
//! NOETL_TEST_DATABASE_URL=postgres://postgres@127.0.0.1:55499/noetl_claim_test \
//!   cargo test --test drive_fence_postgres -- --nocapture
//! ```

use std::sync::atomic::{AtomicI64, Ordering::SeqCst};

use noetl_server::services::drive_fence::{
    apply_once, database_time, Claim, Origin, Outcome, PgLedgers, Written, LEDGER_STEP,
};
use noetl_server::snowflake::SnowflakeGenerator;
use sqlx::PgPool;

/// The columns the fence uses, as in `db/ddl/postgres/schema_ddl.sql`.
const TABLE: &str = r#"
    CREATE TABLE IF NOT EXISTS noetl.command (
        command_id BIGINT NOT NULL,
        event_id BIGINT NOT NULL,
        execution_id BIGINT NOT NULL,
        catalog_id BIGINT NOT NULL,
        step_name TEXT NOT NULL,
        status TEXT NOT NULL DEFAULT 'PENDING',
        completed_at TIMESTAMPTZ,
        meta JSONB,
        created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
        updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
        PRIMARY KEY (execution_id, command_id)
    )"#;

fn new_id() -> i64 {
    static IDS: std::sync::OnceLock<SnowflakeGenerator> = std::sync::OnceLock::new();
    IDS.get_or_init(|| SnowflakeGenerator::new(1).unwrap())
        .generate()
        .unwrap()
}

async fn dispatch(pool: &PgPool, execution_id: i64) -> i64 {
    let id = new_id();
    sqlx::query(
        "INSERT INTO noetl.command (command_id, event_id, execution_id, catalog_id, step_name) \
         VALUES ($1, $2, $3, 1, '__orchestrate__')",
    )
    .bind(new_id())
    .bind(id)
    .bind(execution_id)
    .execute(pool)
    .await
    .unwrap();
    id
}

/// One reply, which would issue one command.
async fn reply(
    pool: &PgPool,
    execution_id: i64,
    origin: Origin,
    input: Option<(u64, u64)>,
    issued: &AtomicI64,
) -> Outcome<()> {
    let input = input.map(|(facts, commands)| {
        serde_json::from_value(serde_json::json!({"facts": facts, "commands": commands})).unwrap()
    });
    let claim = Claim {
        id: new_id(),
        origin,
        input,
        first_seq: None,
    };
    let write = async {
        issued.fetch_add(1, SeqCst);
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let commands = 1;
        Ok((
            (),
            Written {
                commands,
                ..Default::default()
            },
        ))
    };
    let catalog_id = 1;
    let ledgers = PgLedgers { pool, catalog_id };
    apply_once(&ledgers, execution_id, claim, write)
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replicas_agree_through_the_command_table() {
    let Ok(url) = std::env::var("NOETL_TEST_DATABASE_URL") else {
        return;
    };
    // Two replicas: nothing in common but the database.
    let a = PgPool::connect(&url).await.unwrap();
    let b = PgPool::connect(&url).await.unwrap();
    for sql in ["CREATE SCHEMA IF NOT EXISTS noetl", TABLE] {
        sqlx::query(sql).execute(&a).await.unwrap();
    }

    for round in 0..40 {
        let execution = new_id();
        // The first claim of an execution creates its ledger, in a race too.
        for turn in 1..=3 {
            let issued = AtomicI64::new(0);
            let (one, two) = (dispatch(&a, execution).await, dispatch(&b, execution).await);
            let begun = database_time(&b).await.unwrap();
            let seen = (round % 2 == 0).then_some((0, turn));
            let of = |pool, origin| reply(pool, execution, origin, seen, &issued);
            let outcomes = tokio::join!(
                of(&a, Origin::Command(one)),
                of(&b, Origin::Command(one)),
                of(&a, Origin::Command(two)),
                of(&b, Origin::Command(two)),
                of(&b, Origin::Begun(begun)),
            );
            assert_eq!(issued.load(SeqCst), 1, "{outcomes:?}");
            for pool in [&a, &b] {
                for origin in [
                    Origin::Command(one),
                    Origin::Command(two),
                    Origin::Begun(begun),
                ] {
                    let late = reply(pool, execution, origin, seen, &issued).await;
                    assert_eq!(late, Outcome::Void);
                }
            }
            assert_eq!(issued.load(SeqCst), 1);
        }

        // One ledger, which counts as no work in progress.
        let rows: Vec<(String, bool)> = sqlx::query_as(
            "SELECT status, completed_at IS NULL FROM noetl.command \
             WHERE execution_id = $1 AND step_name = $2",
        )
        .bind(execution)
        .bind(LEDGER_STEP)
        .fetch_all(&a)
        .await
        .unwrap();
        assert_eq!(rows, [("COMPLETED".to_string(), true)]);
    }

    // The end is on record, and lets the retention job collect the ledger.
    let execution = new_id();
    let id = dispatch(&a, execution).await;
    let claim = Claim {
        id: new_id(),
        origin: Origin::Command(id),
        input: None,
        first_seq: None,
    };
    let end = async {
        let ended = true;
        Ok((
            (),
            Written {
                ended,
                ..Default::default()
            },
        ))
    };
    let catalog_id = 1;
    let ledgers = PgLedgers {
        pool: &a,
        catalog_id,
    };
    apply_once(&ledgers, execution, claim, end).await.unwrap();
    let issued = AtomicI64::new(0);
    let next = dispatch(&b, execution).await;
    let after = reply(&b, execution, Origin::Command(next), None, &issued).await;
    assert_eq!(after, Outcome::Ended);
    let collectable: bool = sqlx::query_scalar(
        "SELECT completed_at IS NOT NULL FROM noetl.command \
         WHERE execution_id = $1 AND command_id = $1",
    )
    .bind(execution)
    .fetch_one(&a)
    .await
    .unwrap();
    assert!(collectable);
}
