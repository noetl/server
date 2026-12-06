//! **The enrollment store's SQL (`PgEnroll`) against a LIVE PostgreSQL.**
//!
//! CI has no database, so this is skipped unless `NOETL_TEST_PG_URL` is set. It creates
//! `noetl.instance_enroll_tokens` and `noetl.instance_enrolled` in the database it is pointed
//! at and drops them as it goes, so it refuses to run unless that database's name starts with
//! `noetl_instance_store_test`: never point it at an application database.
//!
//! ```text
//! podman run -d --rm --name pg-instance-store -e POSTGRES_PASSWORD=throwaway \
//!   -e POSTGRES_DB=noetl_instance_store_test -p 127.0.0.1:55439:5432 postgres:16
//! NOETL_TEST_PG_URL=postgres://postgres:throwaway@127.0.0.1:55439/noetl_instance_store_test \
//!   cargo test --test instances_enroll_pg -- --test-threads=1
//! ```
//!
//! Covers: table creation (idempotent, with the upgrade from the first cut's table), the
//! outstanding-token cap, single-use spending under concurrency, expiry, enrollments and
//! revocation tombstones (including a bare one, and that no enrollment writes over one),
//! GC (bounded), and two `InstanceState`s sharing the tables: reconcile, revoke through the
//! route, and enrollments racing revocations.

use std::sync::Arc;

use noetl_server::instances::enroll::{self, EnrollStore, Enrolled, PgEnroll};
use noetl_server::instances::gate::{Gate, Trust};
use noetl_server::instances::registry::Registry;
use noetl_server::instances::tasks::Board;
use noetl_server::instances::{admin_routes_for, now_ms, InstanceState};

fn pg_url() -> Option<String> {
    std::env::var("NOETL_TEST_PG_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
}

async fn pool() -> Option<sqlx::PgPool> {
    let url = pg_url()?;
    let pool = sqlx::PgPool::connect(&url).await.expect("connect");
    let (db,): (String,) = sqlx::query_as("SELECT current_database()")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(
        db.starts_with("noetl_instance_store_test"),
        "refusing to run against database `{db}`: use a throwaway noetl_instance_store_test*"
    );
    sqlx::query("CREATE SCHEMA IF NOT EXISTS noetl")
        .execute(&pool)
        .await
        .unwrap();
    drop_tables(&pool).await;
    Some(pool)
}

async fn drop_tables(pool: &sqlx::PgPool) {
    sqlx::query("DROP TABLE IF EXISTS noetl.instance_enrolled, noetl.instance_enroll_tokens")
        .execute(pool)
        .await
        .unwrap();
}

async fn count(pool: &sqlx::PgPool, table: &str, filter: &str) -> i64 {
    let (n,): (i64,) = sqlx::query_as(&format!(
        "SELECT count(*) FROM noetl.{table} WHERE {filter}"
    ))
    .fetch_one(pool)
    .await
    .unwrap();
    n
}

async fn tombstoned(pool: &sqlx::PgPool, id: &str) -> bool {
    let (n,): (i64,) = sqlx::query_as(
        "SELECT count(*) FROM noetl.instance_enrolled WHERE instance_id = $1 AND deleted_at IS NOT NULL",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap();
    n == 1
}

fn rec(id: &str, at: i64) -> Enrolled {
    Enrolled {
        instance_id: id.to_string(),
        label: format!("label-{id}"),
        enrolled_ms: at,
    }
}

fn ids(v: &[Enrolled]) -> Vec<&str> {
    v.iter().map(|e| e.instance_id.as_str()).collect()
}

/// `n` concurrent spends of one token: how many succeeded.
async fn race_spend(store: &Arc<PgEnroll>, hash: &str, now: i64, n: usize) -> usize {
    let hs: Vec<_> = (0..n)
        .map(|_| {
            let (s, h) = (store.clone(), hash.to_string());
            tokio::spawn(async move { s.spend(&h, now).await.unwrap() })
        })
        .collect();
    let mut won = 0;
    for h in hs {
        if h.await.unwrap().is_some() {
            won += 1;
        }
    }
    won
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg_enroll_sql_paths() {
    let Some(pool) = pool().await else {
        eprintln!("NOETL_TEST_PG_URL unset: skipped");
        return;
    };
    let now = now_ms();

    // The first cut's table (no deleted_at / updated_at), with a row: upgraded in place.
    sqlx::query(
        "CREATE TABLE noetl.instance_enrolled (instance_id TEXT PRIMARY KEY, label TEXT NOT NULL, enrolled_ms BIGINT NOT NULL)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO noetl.instance_enrolled VALUES ('ni-old', 'old', 1)")
        .execute(&pool)
        .await
        .unwrap();
    PgEnroll::new(pool.clone()).await.expect("create / upgrade");
    let store = Arc::new(PgEnroll::new(pool.clone()).await.expect("idempotent"));
    let (cols,): (i64,) = sqlx::query_as(
        "SELECT count(*) FROM information_schema.columns WHERE table_schema = 'noetl' AND table_name = 'instance_enrolled' AND column_name IN ('deleted_at', 'updated_at')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(cols, 2, "upgrade added both columns");
    assert_eq!(ids(&store.list().await.unwrap()), vec!["ni-old"]);

    // The cap: spent and expired tokens do not count against it.
    let mut capped = PgEnroll::new(pool.clone()).await.unwrap();
    capped.max_tokens = 3;
    for h in ["cap-1", "cap-2", "cap-3"] {
        capped
            .save_token(h, "c", now + 60_000, 1, now)
            .await
            .unwrap();
    }
    assert_eq!(
        capped
            .save_token("cap-4", "c", now + 60_000, 1, now)
            .await
            .unwrap_err(),
        enroll::TOO_MANY_TOKENS
    );
    assert_eq!(count(&pool, "instance_enroll_tokens", "true").await, 3);
    assert_eq!(
        capped.spend("cap-1", now).await.unwrap().as_deref(),
        Some("c")
    );
    capped
        .save_token("cap-4", "c", now + 60_000, 1, now)
        .await
        .expect("a spent token frees its slot");
    assert!(capped
        .save_token("cap-5", "c", now + 60_000, 1, now)
        .await
        .is_err());
    capped
        .save_token("cap-5", "c", now + 60_000, 1, now + 60_000)
        .await
        .expect("expired tokens free theirs");
    sqlx::query("DELETE FROM noetl.instance_enroll_tokens")
        .execute(&pool)
        .await
        .unwrap();

    // Single use under concurrency: one winner for a one-use token, two for a two-use one.
    store
        .save_token("one-use", "e", now + 60_000, 1, now)
        .await
        .unwrap();
    store
        .save_token("two-use", "e", now + 60_000, 2, now)
        .await
        .unwrap();
    assert_eq!(race_spend(&store, "one-use", now, 8).await, 1);
    assert_eq!(race_spend(&store, "two-use", now, 8).await, 2);
    assert_eq!(store.spend("one-use", now).await.unwrap(), None);
    assert_eq!(store.spend("nope", now).await.unwrap(), None);

    // Expiry: not spendable at or after expires_ms.
    store
        .save_token("short", "s", now + 1_000, 2, now)
        .await
        .unwrap();
    assert_eq!(store.spend("short", now + 1_000).await.unwrap(), None);
    assert_eq!(store.spend("short", now + 5_000).await.unwrap(), None);
    assert!(store.spend("short", now + 999).await.unwrap().is_some());
    // A live token that GC must leave alone.
    store
        .save_token("live", "l", now + 600_000, 1, now)
        .await
        .unwrap();

    // Enrollments.
    assert!(store.add(&rec("ni-a", now)).await.unwrap());
    assert!(store.add(&rec("ni-b", now + 1)).await.unwrap());
    assert!(
        store.add(&rec("ni-a", now + 2)).await.unwrap(),
        "a live row may be refreshed"
    );
    assert_eq!(
        ids(&store.list().await.unwrap()),
        vec!["ni-old", "ni-b", "ni-a"],
        "ordered by enrolled_ms"
    );

    // Revocation is a tombstone; no enrollment writes over it.
    assert!(
        store.revoke("ni-a", now).await.unwrap(),
        "a live row was revoked"
    );
    assert!(!store.revoke("ni-a", now).await.unwrap(), "already revoked");
    assert!(
        !store.add(&rec("ni-a", now + 3)).await.unwrap(),
        "tombstone"
    );
    assert!(tombstoned(&pool, "ni-a").await);
    // A bare tombstone for an id never enrolled: an enrollment in flight lands after it.
    assert!(!store.revoke("ni-unknown", now).await.unwrap());
    assert!(!store.add(&rec("ni-unknown", now)).await.unwrap());
    assert!(tombstoned(&pool, "ni-unknown").await);
    assert_eq!(ids(&store.list().await.unwrap()), vec!["ni-old", "ni-b"]);

    // GC: young tombstones stay; spent and expired tokens go, the live one stays.
    assert_eq!(
        store
            .gc(enroll::REVOKE_GC_MS, now + 5_000, 500)
            .await
            .unwrap(),
        3,
        "one-use, two-use (spent) and short (expired)"
    );
    assert_eq!(
        count(&pool, "instance_enrolled", "deleted_at IS NOT NULL").await,
        2
    );
    assert_eq!(count(&pool, "instance_enroll_tokens", "true").await, 1);
    assert!(store.spend("live", now).await.unwrap().is_some());
    store
        .save_token("live-2", "l", now + 600_000, 1, now)
        .await
        .unwrap();

    // Old tombstones go, bounded by the limit; live rows and tokens never do.
    sqlx::query(
        "UPDATE noetl.instance_enrolled SET deleted_at = now() - interval '2 hours' WHERE deleted_at IS NOT NULL",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        store.gc(enroll::REVOKE_GC_MS, now, 1).await.unwrap(),
        2,
        "one tombstone (bounded) and the spent `live` token"
    );
    assert_eq!(
        count(&pool, "instance_enrolled", "deleted_at IS NOT NULL").await,
        1
    );
    assert_eq!(store.gc(enroll::REVOKE_GC_MS, now, 500).await.unwrap(), 1);
    assert_eq!(
        count(&pool, "instance_enrolled", "deleted_at IS NOT NULL").await,
        0
    );
    assert_eq!(store.gc(enroll::REVOKE_GC_MS, now, 500).await.unwrap(), 0);
    assert_eq!(ids(&store.list().await.unwrap()), vec!["ni-old", "ni-b"]);
    assert!(store.spend("live-2", now).await.unwrap().is_some());

    // Collected: both ids may enroll again.
    assert!(store.add(&rec("ni-a", now + 10)).await.unwrap());
    assert!(store.add(&rec("ni-unknown", now + 11)).await.unwrap());
    assert_eq!(
        ids(&store.list().await.unwrap()),
        vec!["ni-old", "ni-b", "ni-a", "ni-unknown"]
    );

    drop_tables(&pool).await;
}

fn state(book: Arc<PgEnroll>) -> InstanceState {
    let mut gate = Gate::new(Trust::Allowlist(Default::default()), "noetl", 120_000);
    gate.enroll = true;
    let mut s = InstanceState::new(gate, Registry::new(60_000, 100), Board::new(30_000));
    s.enrollments = Some(book);
    s.enroll_stale_ms = Some(enroll::ENROLL_STALE_MS);
    s
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg_two_servers_revoke() {
    let Some(pool) = pool().await else {
        eprintln!("NOETL_TEST_PG_URL unset: skipped");
        return;
    };
    let book_a = Arc::new(PgEnroll::new(pool.clone()).await.unwrap());
    let book_b = Arc::new(PgEnroll::new(pool.clone()).await.unwrap());
    let a = state(book_a.clone());
    let b = state(book_b.clone());
    assert_eq!(a.reconcile_enrolled().await.unwrap(), 0);
    assert_eq!(b.reconcile_enrolled().await.unwrap(), 0);

    // Enrolled (through A's store): both servers trust it after their reconcile.
    let id = "ni-00000000000000000000000000000a01";
    assert!(book_a.add(&rec(id, now_ms())).await.unwrap());
    assert!(!b.gate.is_enrolled(id), "not before B reads the set");
    assert_eq!(a.reconcile_enrolled().await.unwrap(), 1);
    assert_eq!(b.reconcile_enrolled().await.unwrap(), 1);
    for s in [&a, &b] {
        assert!(s.gate.is_enrolled(id));
        assert!(s.gate.is_trusted(id, now_ms()));
    }

    // Revoked through A's route: A at once, B on its next reconcile.
    let app = admin_routes_for(a.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    let r = reqwest::Client::new()
        .delete(format!("{base}/api/runtime/instances/enrolled/{id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 200);
    assert!(!a.gate.is_trusted(id, now_ms()));
    assert!(tombstoned(&pool, id).await);
    assert!(b.gate.is_trusted(id, now_ms()), "B has not reconciled yet");
    assert_eq!(b.reconcile_enrolled().await.unwrap(), 0);
    assert!(!b.gate.is_enrolled(id));
    assert!(!b.gate.is_trusted(id, now_ms()));
    // A's reconcile does not bring it back either.
    assert_eq!(a.reconcile_enrolled().await.unwrap(), 0);
    assert!(!a.gate.is_enrolled(id));

    // Enrollments racing revocations, through two stores: whichever lands first, the id
    // ends tombstoned and unlisted, and an enrollment counts only if a revoke then removed it.
    let raced: Vec<String> = (0..20)
        .map(|i| format!("ni-00000000000000000000000000000b{i:02}"))
        .collect();
    let mut runs = Vec::new();
    for rid in &raced {
        let (ba, bb, r1, r2) = (book_a.clone(), book_b.clone(), rid.clone(), rid.clone());
        let add = tokio::spawn(async move { ba.add(&rec(&r1, now_ms())).await.unwrap() });
        let revoke = tokio::spawn(async move { bb.revoke(&r2, now_ms()).await.unwrap() });
        runs.push((rid.clone(), add, revoke));
    }
    for (rid, add, revoke) in runs {
        let (added, revoked) = (add.await.unwrap(), revoke.await.unwrap());
        assert_eq!(
            added, revoked,
            "{rid}: an enrollment lands only before the revoke, which then reports it"
        );
        assert!(tombstoned(&pool, &rid).await, "{rid}");
    }
    let live = book_a.list().await.unwrap();
    for rid in &raced {
        assert!(!ids(&live).contains(&rid.as_str()), "{rid} is not listed");
    }
    a.reconcile_enrolled().await.unwrap();
    b.reconcile_enrolled().await.unwrap();
    for rid in &raced {
        assert!(
            !a.gate.is_enrolled(rid) && !b.gate.is_enrolled(rid),
            "{rid}"
        );
    }

    drop_tables(&pool).await;
}
