//! The non-convergence sweep must not treat an execution as stalled while a
//! loop iteration still waits for its callback.
//!
//! The defect (follow-up of noetl/server#674): the candidate query cleared the
//! parked flag on any later `call.done` of the same step, so one iteration's
//! callback exposed its still-parked siblings to `playbook.failed`.
//!
//! Skipped unless `NOETL_TEST_DATABASE_URL` is set, like
//! `cancel_spellings_status_and_sweep_postgres.rs`.  The CI-runnable guards are
//! `handlers::nonconvergence_sweep::callback_replay_tests`.
//!
//! ```text
//! NOETL_TEST_DATABASE_URL=postgres://postgres@127.0.0.1:55499/noetl_claim_test \
//!   cargo test --test sweep_awaiting_callback_postgres -- --nocapture
//! ```

use noetl_server::handlers::nonconvergence_sweep::candidate_callback_states;
use serde_json::{json, Value};

const DDL: &str = include_str!("../db/ddl/postgres/schema_ddl.sql");
const GRACE_SECS: i64 = 60;

async fn pool() -> Option<sqlx::PgPool> {
    let url = std::env::var("NOETL_TEST_DATABASE_URL").ok()?;
    let pool = sqlx::PgPool::connect(&url).await.expect("connect");
    sqlx::query("CREATE SCHEMA IF NOT EXISTS noetl")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(DDL).execute(&pool).await.expect("apply DDL");
    sqlx::query("INSERT INTO noetl.resource (name) VALUES ('Playbook') ON CONFLICT DO NOTHING")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO noetl.catalog (catalog_id, path, version, kind, content)
         VALUES (1, 'test/sweep-callback', 1, 'Playbook', 'apiVersion: noetl.io/v2')
         ON CONFLICT DO NOTHING",
    )
    .execute(&pool)
    .await
    .unwrap();
    Some(pool)
}

/// Insert a history of `(event_type, result.context, meta)` in order, one
/// second apart, all of it older than the grace.
async fn seed(pool: &sqlx::PgPool, execution_id: i64, events: &[(&str, Value, Value)]) {
    for (i, (event_type, context, meta)) in events.iter().enumerate() {
        sqlx::query(
            "INSERT INTO noetl.event
               (execution_id, catalog_id, event_id, event_type, node_name, status,
                result, meta, created_at)
             VALUES ($1, 1, $2, $3, 'fetch', 'COMPLETED', $4, $5,
                     NOW() - INTERVAL '1 second' * $6)",
        )
        .bind(execution_id)
        .bind(execution_id + i as i64)
        .bind(event_type)
        .bind(json!({ "status": "COMPLETED", "context": context }))
        .bind(meta)
        .bind(600 - i as i64)
        .execute(pool)
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn one_iterations_callback_does_not_expose_its_parked_sibling() {
    let Some(pool) = pool().await else {
        eprintln!("skipped: NOETL_TEST_DATABASE_URL not set");
        return;
    };
    let command = |cid: &str| json!({ "command_id": cid });
    let parked = |cid: &str| {
        let context = json!({ "command_id": cid, "pending_callback": true });
        ("command.completed", context, json!({}))
    };
    let callback = |job: &str| {
        let context = json!({ "terminal_state": "succeeded", "job_name": job });
        let meta = json!({ "resumed_by": "container_callback" });
        ("call.done", context, meta)
    };

    let base = (chrono::Utc::now().timestamp_micros() % 1_000_000_000_000) * 1_000;
    let (one, both, never) = (base + 100, base + 200, base + 300);

    let mut events = vec![
        ("playbook_started", json!({}), json!({})),
        ("step.enter", json!({ "iterations_expected": 2 }), json!({})),
        ("command.issued", json!({}), command("i0")),
        ("command.issued", json!({}), command("i1")),
        parked("i0"),
        parked("i1"),
        callback("job-0"),
    ];
    seed(&pool, one, &events).await;
    events.push(callback("job-1"));
    seed(&pool, both, &events).await;
    // Control: an ordinary execution is not even shortlisted.
    let ordinary = [
        ("playbook_started", json!({}), json!({})),
        ("command.issued", json!({}), command("c")),
        ("call.done", command("c"), json!({})),
        ("command.completed", command("c"), json!({})),
    ];
    seed(&pool, never, &ordinary).await;

    let states = candidate_callback_states(&pool, GRACE_SECS, 1_000_000)
        .await
        .unwrap();
    let state_of = |id: i64| {
        states
            .iter()
            .find(|(execution_id, _, _)| *execution_id == id)
            .map(|(_, shortlisted, parked)| (*shortlisted, *parked))
            .expect("every seeded execution must be a candidate")
    };
    assert_eq!(state_of(one), (true, true), "i1 still waits");
    assert_eq!(state_of(both), (true, false), "both were called back");
    assert_eq!(state_of(never), (false, false), "never parked");
}
