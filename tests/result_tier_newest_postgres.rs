//! The legacy result-tier fallback serves the most recently WRITTEN JSON object
//! on the Postgres backend.
//!
//! The defect: the resolver listed 8 keys newest-first and took the last, i.e.
//! the OLDEST JSON object of the 8.
//!
//! Skipped unless `NOETL_TEST_DATABASE_URL` is set, like
//! `sweep_awaiting_callback_postgres.rs`. The GCS half, which CI runs, is
//! `result_tier_newest_gcs.rs`; pattern escaping is also unit-tested in
//! `src/db/queries/object_store.rs`.
//!
//! ```text
//! NOETL_TEST_DATABASE_URL=postgres://postgres@127.0.0.1:55499/noetl_claim_test \
//!   cargo test --test result_tier_newest_postgres -- --nocapture
//! ```

use std::sync::Arc;

use chrono::{Duration, TimeZone, Utc};
use noetl_server::db::queries::{object_store, result_store};
use noetl_server::services::object_backend::ObjectBackend;
use noetl_server::services::result_store::{
    parse_noetl_ref, parse_result_ref, NoetlRef, PutResultBody, ResultRef, ResultStoreService,
};
use noetl_server::snowflake::{SnowflakeGenerator, NOETL_EPOCH_MS};
use serde_json::{json, Value};
use sqlx::PgPool;

async fn pool() -> Option<PgPool> {
    // Concurrent `CREATE … IF NOT EXISTS` can collide, so set up once.
    static SETUP: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
    let url = std::env::var("NOETL_TEST_DATABASE_URL").ok()?;
    let pool = PgPool::connect(&url).await.expect("connect");
    SETUP
        .get_or_init(|| async {
            // The service must derive the default placement on this backend.
            for key in [
                "NOETL_OBJECT_STORE_BACKEND",
                "NOETL_RESULT_CELL_ENV",
                "NOETL_RESULT_CELL_REGION",
                "NOETL_RESULT_CELL",
                "NOETL_RESULT_SHARD_COUNT",
            ] {
                std::env::remove_var(key);
            }
            sqlx::query("CREATE SCHEMA IF NOT EXISTS noetl")
                .execute(&pool)
                .await
                .unwrap();
            object_store::ensure_table(&pool).await.unwrap();
            result_store::ensure_table(&pool).await.unwrap();
        })
        .await;
    Some(pool)
}

/// A fresh execution id, so reruns against one database do not collide.
fn new_execution_id() -> i64 {
    static IDS: std::sync::OnceLock<SnowflakeGenerator> = std::sync::OnceLock::new();
    IDS.get_or_init(|| SnowflakeGenerator::new(1).unwrap())
        .generate()
        .unwrap()
}

/// The step prefix `day` days from the execution's own date partition.
fn step_prefix(execution_id: i64, step: &str, day: i64) -> String {
    let shard =
        noetl_locator::shard_key("default", "default", Some(&execution_id.to_string()), 256);
    let mint_ms = (execution_id as u64 >> 22) + NOETL_EPOCH_MS;
    let date = Utc.timestamp_millis_opt(mint_ms as i64).unwrap() + Duration::days(day);
    format!(
        "noetl/env=dev/region=local/cell=local-0/shard=s{shard:04}/tenant=default/project=default/\
         date={}/execution={execution_id}/results/{step}/",
        date.format("%Y-%m-%d")
    )
}

/// Write `body` at `key`, last written `minute` minutes into a fixed past hour.
async fn put_at(pool: &PgPool, key: &str, minute: u32, body: Value) {
    let bytes = body.to_string().into_bytes();
    object_store::put(pool, key, "digest", "application/json", &bytes)
        .await
        .unwrap();
    sqlx::query("UPDATE noetl.object_store SET created_at = $2 WHERE object_key = $1")
        .bind(key)
        .bind(Utc.with_ymd_and_hms(2026, 9, 16, 10, minute, 0).unwrap())
        .execute(pool)
        .await
        .unwrap();
}

async fn newest(pool: &PgPool, prefix: &str) -> Option<(String, usize)> {
    ObjectBackend::Postgres
        .newest_json_key(pool, prefix)
        .await
        .unwrap()
}

fn service(pool: &PgPool) -> ResultStoreService {
    ResultStoreService::new(pool.clone(), Arc::new(SnowflakeGenerator::new(1).unwrap()))
}

/// A legacy ref with no `noetl.result_store` row.
fn rowless(execution_id: i64, name: &str) -> NoetlRef {
    NoetlRef {
        execution_id,
        name: name.to_string(),
        result_id: 1,
    }
}

#[tokio::test]
async fn the_newest_json_wins_among_many_mixed_keys_then_an_overwrite_does() {
    let Some(pool) = pool().await else {
        eprintln!("skipped: NOETL_TEST_DATABASE_URL not set");
        return;
    };
    let eid = new_execution_id();
    let prefix = step_prefix(eid, "emit", 0);
    assert_eq!(newest(&pool, &prefix).await, None);

    for frame in 0..10u32 {
        // Frame 1 was retried last; every Feather object is newer still.
        let minute = if frame == 1 { 30 } else { frame };
        let body = json!({ "frame": frame });
        put_at(&pool, &format!("{prefix}{frame}/0/1.json"), minute, body).await;
        let feather = format!("{prefix}{frame}/0/1.feather");
        put_at(&pool, &feather, 40 + frame, json!("feather")).await;
    }
    let want = format!("{prefix}1/0/1.json");
    assert_eq!(newest(&pool, &prefix).await, Some((want, 2)));
    let served = service(&pool)
        .resolve_legacy_from_tier(&rowless(eid, "emit"))
        .await
        .unwrap();
    assert_eq!(served, Some((json!({ "frame": 1 }), 2)));

    // A plain overwrite, with the timestamp the production write gives it.
    let overwritten = format!("{prefix}4/0/1.json");
    object_store::put(&pool, &overwritten, "d", "application/json", b"\"again\"")
        .await
        .unwrap();
    assert_eq!(newest(&pool, &prefix).await, Some((overwritten, 2)));
}

#[tokio::test]
async fn ties_go_to_the_greatest_key_on_both_postgres_lookups() {
    let Some(pool) = pool().await else {
        eprintln!("skipped: NOETL_TEST_DATABASE_URL not set");
        return;
    };
    let eid = new_execution_id();
    let prefix = step_prefix(eid, "emit", 0);
    // `/` sorts below `0` in byte order, so `10/0` wins. A locale that ignores
    // punctuation would pick `1/0`. The GCS test pins the same pair.
    for frame in [1, 10, 0] {
        put_at(&pool, &format!("{prefix}{frame}/0/1.json"), 0, json!(frame)).await;
    }
    let want = format!("{prefix}10/0/1.json");
    assert_eq!(newest(&pool, &prefix).await, Some((want, 2)));

    let (by_suffix, count) = object_store::get_result_tier_json_by_step(&pool, eid, "emit")
        .await
        .unwrap()
        .expect("the suffix lookup finds the step");
    assert_eq!((by_suffix.bytes.as_slice(), count), (b"10".as_slice(), 2));
}

#[tokio::test]
async fn wildcards_in_the_prefix_are_literal() {
    let Some(pool) = pool().await else {
        eprintln!("skipped: NOETL_TEST_DATABASE_URL not set");
        return;
    };
    let root = format!("test/newest/{}", new_execution_id());
    let want = format!(r"{root}/a_b%c\d/0/0/1.json");
    put_at(&pool, &want, 0, json!(1)).await;
    for decoy in [r"aXb%c\d", r"a_bXXc\d", r"a_b%c\d_offers"] {
        put_at(&pool, &format!("{root}/{decoy}/0/0/1.json"), 30, json!(2)).await;
    }
    let got = newest(&pool, &format!(r"{root}/a_b%c\d/")).await;
    assert_eq!(got, Some((want, 1)));
}

#[tokio::test]
async fn partition_order_then_the_suffix_fallback() {
    let Some(pool) = pool().await else {
        eprintln!("skipped: NOETL_TEST_DATABASE_URL not set");
        return;
    };
    let eid = new_execution_id();
    let service = service(&pool);
    let noetl_ref = rowless(eid, "emit");
    assert_eq!(service.resolve(&noetl_ref).await.unwrap(), None);

    // Added from the last place looked to the first, each OLDER than the one
    // before it: position decides, not age.
    let elsewhere = format!("noetl/env=other/execution={eid}/results/emit/");
    for (prefix, minute, body) in [
        (elsewhere, 40, "suffix"),
        (step_prefix(eid, "emit", 1), 30, "next"),
        (step_prefix(eid, "emit", -1), 20, "previous"),
        (step_prefix(eid, "emit", 0), 10, "derived"),
    ] {
        put_at(&pool, &format!("{prefix}0/0/1.json"), minute, json!(body)).await;
        let served = service.resolve(&noetl_ref).await.unwrap();
        assert_eq!(served, Some(json!(body)));
    }
}

#[tokio::test]
async fn a_stored_row_and_a_canonical_ref_ignore_newer_tier_objects() {
    let Some(pool) = pool().await else {
        eprintln!("skipped: NOETL_TEST_DATABASE_URL not set");
        return;
    };
    let eid = new_execution_id();
    let prefix = step_prefix(eid, "emit", 0);
    put_at(&pool, &format!("{prefix}0/0/1.json"), 0, json!("first")).await;
    put_at(&pool, &format!("{prefix}0/0/2.json"), 30, json!("retry")).await;
    let service = service(&pool);

    let body: PutResultBody =
        serde_json::from_value(json!({ "name": "emit", "data": "row" })).unwrap();
    let stored = service.put(eid, &body).await.unwrap();
    let stored = parse_noetl_ref(&stored.r#ref).unwrap();
    assert_eq!(service.resolve(&stored).await.unwrap(), Some(json!("row")));

    let uri = format!("noetl://default/default/results/{eid}/emit/0/0/1");
    let ResultRef::Canonical(locator) = parse_result_ref(&uri).unwrap() else {
        panic!("{uri} must parse as canonical");
    };
    let exact = service.resolve_canonical(&locator).await.unwrap();
    assert_eq!(exact, Some(json!("first")));

    // Same step, but no row for this ref: the newest tier object.
    let served = service.resolve(&rowless(eid, "emit")).await.unwrap();
    assert_eq!(served, Some(json!("retry")));
}
