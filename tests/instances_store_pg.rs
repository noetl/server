//! **The durable inbox's SQL (`PgTaskStore`) against a LIVE PostgreSQL.**
//!
//! CI has no database, so this is skipped unless `NOETL_TEST_PG_URL` is set. It creates
//! `noetl.instance_tasks` in the database it is pointed at and empties it as it goes, so
//! it refuses to run unless that database's name starts with
//! `noetl_instance_store_test`: never point it at an application database.
//!
//! ```text
//! podman run -d --rm --name pg-instance-store -e POSTGRES_PASSWORD=throwaway \
//!   -e POSTGRES_DB=noetl_instance_store_test -p 127.0.0.1:55439:5432 postgres:16
//! NOETL_TEST_PG_URL=postgres://postgres:throwaway@127.0.0.1:55439/noetl_instance_store_test \
//!   cargo test --test instances_store_pg -- --test-threads=1
//! ```
//!
//! Covers: table creation (idempotent, with the upgrade path), pending rows, the `rev`
//! guard, tombstones (including a bare one, and that no upsert writes over one),
//! `load` / `load_since` (the `to_timestamp` window), GC (bounded), and two
//! `InstanceState`s sharing the table: restore, reconcile and tombstone propagation.

use std::time::Duration;

use noetl_server::instances::gate::{Gate, Trust};
use noetl_server::instances::registry::Registry;
use noetl_server::instances::store::{PgTaskStore, TaskStore};
use noetl_server::instances::tasks::{Board, Changes, NewTask, PlaybookRef};
use noetl_server::instances::InstanceState;
use serde_json::json;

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
    sqlx::query("DROP TABLE IF EXISTS noetl.instance_tasks")
        .execute(&pool)
        .await
        .unwrap();
    Some(pool)
}

fn task(b: &mut Board) -> String {
    b.submit_held(
        NewTask {
            from: "ni-0000000000000000000000000000000a".into(),
            to: "ni-0000000000000000000000000000000b".into(),
            playbook: PlaybookRef {
                path: "edge/hello".into(),
                sha256: None,
            },
            payload: json!({"n": 1}),
            deadline_ms: Some(60_000),
            reply: None,
        },
        noetl_server::instances::now_ms(),
    )
    .unwrap()
}

async fn count(pool: &sqlx::PgPool, filter: &str) -> i64 {
    let (n,): (i64,) = sqlx::query_as(&format!(
        "SELECT count(*) FROM noetl.instance_tasks WHERE {filter}"
    ))
    .fetch_one(pool)
    .await
    .unwrap();
    n
}

#[tokio::test]
async fn pg_store_sql_paths() {
    let Some(pool) = pool().await else {
        eprintln!("NOETL_TEST_PG_URL unset: skipped");
        return;
    };
    // An earlier revision's table (no pending / deleted_at, the old index): upgraded.
    sqlx::query("CREATE TABLE noetl.instance_tasks (task_id TEXT PRIMARY KEY, target TEXT NOT NULL, state TEXT NOT NULL, rev BIGINT NOT NULL, record JSONB NOT NULL, updated_at TIMESTAMPTZ NOT NULL DEFAULT now())")
        .execute(&pool).await.unwrap();
    sqlx::query("CREATE INDEX instance_tasks_target_state ON noetl.instance_tasks (target, state)")
        .execute(&pool)
        .await
        .unwrap();
    let store = PgTaskStore::new(pool.clone()).await.expect("create");
    let store = PgTaskStore::new(pool.clone())
        .await
        .map(|_| store)
        .expect("idempotent");
    let (idx,): (i64,) = sqlx::query_as("SELECT count(*) FROM pg_indexes WHERE schemaname='noetl' AND indexname='instance_tasks_target_state'")
        .fetch_one(&pool).await.unwrap();
    assert_eq!(idx, 0, "unused index dropped");
    let (idx,): (i64,) = sqlx::query_as("SELECT count(*) FROM pg_indexes WHERE schemaname='noetl' AND indexname='instance_tasks_updated_at'")
        .fetch_one(&pool).await.unwrap();
    assert_eq!(idx, 1, "updated_at index");

    // Pending rows: stored, never loaded.
    let mut b = Board::new(30_000);
    let t1 = task(&mut b);
    let t2 = task(&mut b);
    store.write(&b.take_changes()).await.unwrap();
    assert_eq!(count(&pool, "pending").await, 2);
    assert!(store.load().await.unwrap().is_empty());
    let l = store.load_since(None).await.unwrap();
    assert!(l.rows.is_empty() && l.deleted.is_empty());
    assert!(l.now_ms > 0, "the database clock");

    // Accept t1: visible to load and load_since.
    let now = noetl_server::instances::now_ms();
    assert!(b.accept(&t1, now));
    let accepted = b.take_changes();
    store.write(&accepted).await.unwrap();
    let rows = store.load().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].task_id, t1);
    assert!(!rows[0].pending);
    // The same write again (a retry after a lost ack) is a no-op; an older rev is ignored.
    store.write(&accepted).await.unwrap();
    let mut older = accepted.clone();
    older.upserts[0].rev = 1;
    older.upserts[0].pending = true;
    store.write(&older).await.unwrap();
    assert_eq!(store.load().await.unwrap().len(), 1, "rev guard");

    // load_since: a window around now has t1; a window far in the future (past the
    // overlap) has nothing.
    let since = store.load_since(Some(l.now_ms)).await.unwrap();
    assert_eq!(since.rows.len(), 1);
    let future = store
        .load_since(Some(since.now_ms + 3_600_000))
        .await
        .unwrap();
    assert!(future.rows.is_empty() && future.deleted.is_empty());

    // Tombstones: t2 (a pending row), t1 (accepted) and an id with no row at all.
    store
        .write(&Changes {
            upserts: vec![],
            removed: vec![t2.clone(), t1.clone(), "rt-never-written".into()],
        })
        .await
        .unwrap();
    assert_eq!(count(&pool, "deleted_at IS NOT NULL").await, 3);
    assert!(store.load().await.unwrap().is_empty());
    let mut del = store.load_since(Some(l.now_ms)).await.unwrap().deleted;
    del.sort();
    let mut want = vec![t1.clone(), t2.clone(), "rt-never-written".to_string()];
    want.sort();
    assert_eq!(del, want);
    // No upsert writes over a tombstone, whatever its rev; a late write for the bare id
    // hits the tombstone too.
    let mut over = accepted.clone();
    over.upserts[0].rev = 99;
    store.write(&over).await.unwrap();
    assert!(store.load().await.unwrap().is_empty(), "tombstone held");
    assert_eq!(count(&pool, "deleted_at IS NOT NULL").await, 3);

    // GC: nothing young goes; with zero ages everything goes, LIMIT-bounded.
    assert_eq!(store.gc(600_000, 3_600_000, 500).await.unwrap(), 0);
    let mut b2 = Board::new(30_000);
    let _p = task(&mut b2);
    store.write(&b2.take_changes()).await.unwrap(); // one more pending row
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(store.gc(0, 0, 2).await.unwrap(), 2, "bounded by the limit");
    assert_eq!(store.gc(0, 0, 500).await.unwrap(), 2);
    assert_eq!(count(&pool, "true").await, 0);
    // An accepted live row is never collected.
    let mut b3 = Board::new(30_000);
    let live = task(&mut b3);
    assert!(b3.accept(&live, noetl_server::instances::now_ms()));
    store.write(&b3.take_changes()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(store.gc(0, 0, 500).await.unwrap(), 0);
    assert_eq!(store.load().await.unwrap().len(), 1);
}

fn state(store: std::sync::Arc<PgTaskStore>) -> InstanceState {
    let mut s = InstanceState::new(
        Gate::new(Trust::Allowlist(Default::default()), "noetl", 120_000),
        Registry::new(60_000, 100),
        Board::new(30_000),
    );
    s.store = Some(store);
    s
}

#[tokio::test]
async fn pg_two_processes_restore_reconcile_and_tombstones() {
    let Some(pool) = pool().await else {
        eprintln!("NOETL_TEST_PG_URL unset: skipped");
        return;
    };
    let store = std::sync::Arc::new(PgTaskStore::new(pool.clone()).await.unwrap());
    let one = state(store.clone());
    let two = state(store.clone());
    assert_eq!(two.restore().await.unwrap(), 0);

    // One accepts a task (pending write, accept write) and leaves a pending one.
    let accepted = task(&mut one.board.lock().unwrap());
    let pending = task(&mut one.board.lock().unwrap());
    assert!(one.flush().await);
    let now = noetl_server::instances::now_ms();
    assert!(one.board.lock().unwrap().accept(&accepted, now));
    assert!(one.flush().await);

    // Two adopts only the accepted one; a third process restores only it too.
    assert_eq!(two.reconcile().await.unwrap(), 1);
    assert!(two
        .board
        .lock()
        .unwrap()
        .get("ni-0000000000000000000000000000000a", &accepted)
        .is_ok());
    assert!(two
        .board
        .lock()
        .unwrap()
        .get("ni-0000000000000000000000000000000a", &pending)
        .is_err());
    let three = state(store.clone());
    assert_eq!(three.restore().await.unwrap(), 1);

    // One retires both: two and three drop the accepted one on their next reconcile.
    {
        let mut b = one.board.lock().unwrap();
        b.discard(&accepted);
        b.discard(&pending);
    }
    assert!(one.flush().await);
    assert!(two.reconcile().await.unwrap() >= 1);
    assert!(three.reconcile().await.unwrap() >= 1);
    for s in [&two, &three] {
        assert!(s
            .board
            .lock()
            .unwrap()
            .get("ni-0000000000000000000000000000000a", &accepted)
            .is_err());
    }
    // And a restart restores nothing.
    let four = state(store.clone());
    assert_eq!(four.restore().await.unwrap(), 0);
    sqlx::query("DROP TABLE noetl.instance_tasks")
        .execute(&pool)
        .await
        .unwrap();
}
