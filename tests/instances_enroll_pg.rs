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
//! route, and enrollments racing revocations. Also: the cap is exact under concurrent mints,
//! a revocation beats every token minted before it (and a second revoke moves it forward),
//! a tombstone is not collected while an older token row is unspent, and GC racing a
//! revoke that refreshes a tombstone does not delete it; and redeeming the final use of a
//! pre-revocation token never resurrects the id, even racing GC. And a mint stuck behind the
//! advisory lock is cut off by the server-side `lock_timeout`, so it cannot drain the pool;
//! likewise a GC stuck on a row lock (it takes no advisory lock).
//! The tests share the tables and serialize on `PG_LOCK`.

use std::sync::Arc;

use noetl_server::instances::enroll::{self, EnrollStore, Enrolled, PgEnroll};
use noetl_server::instances::gate::{Gate, Trust};
use noetl_server::instances::registry::Registry;
use noetl_server::instances::tasks::Board;
use noetl_server::instances::{admin_routes_for, now_ms, InstanceState};

/// Every test here drops and recreates the same tables, so they hold this for their whole
/// run: they serialize even without `--test-threads=1`. (A tokio mutex: held across
/// awaits, and a failing test does not poison it for the others.)
static PG_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The issue time of a token minted long before any revocation in these tests.
const OLD: i64 = 0;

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

/// Rows of `noetl.{table}` matching `filter`. Every caller scopes `filter` to the token
/// hashes or instance ids its own test wrote, never the whole table, so leftover rows (or
/// another test writing the same tables) cannot shift the counts.
async fn count(pool: &sqlx::PgPool, table: &str, filter: &str) -> i64 {
    assert_ne!(filter.trim(), "true", "scope the count to this test's rows");
    let (n,): (i64,) = sqlx::query_as(&format!(
        "SELECT count(*) FROM noetl.{table} WHERE ({filter})"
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
    let _serial = PG_LOCK.lock().await;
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
    assert_eq!(
        count(&pool, "instance_enroll_tokens", "token_sha256 LIKE 'cap-%'").await,
        3
    );
    assert_eq!(
        capped.spend("cap-1", now).await.unwrap().map(|t| t.label),
        Some("c".to_string())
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
    sqlx::query("DELETE FROM noetl.instance_enroll_tokens WHERE token_sha256 LIKE 'cap-%'")
        .execute(&pool)
        .await
        .unwrap();

    // Counts below are scoped to the tokens and tombstones this test writes from here on.
    const MINE: &str = "token_sha256 IN ('one-use', 'two-use', 'short', 'live', 'live-2')";
    const TOMBSTONES: &str = "instance_id IN ('ni-a', 'ni-unknown') AND deleted_at IS NOT NULL";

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
    assert!(store.add(&rec("ni-a", now), OLD).await.unwrap());
    assert!(store.add(&rec("ni-b", now + 1), OLD).await.unwrap());
    assert!(
        store.add(&rec("ni-a", now + 2), OLD).await.unwrap(),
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
        !store.add(&rec("ni-a", now + 3), OLD).await.unwrap(),
        "tombstone"
    );
    assert!(tombstoned(&pool, "ni-a").await);
    // A bare tombstone for an id never enrolled: an enrollment in flight lands after it.
    assert!(!store.revoke("ni-unknown", now).await.unwrap());
    assert!(!store.add(&rec("ni-unknown", now), OLD).await.unwrap());
    assert!(tombstoned(&pool, "ni-unknown").await);
    assert_eq!(ids(&store.list().await.unwrap()), vec!["ni-old", "ni-b"]);

    // Each mint clears dead tokens in its own transaction: the spent `one-use` and
    // `two-use` went when `short` was minted.
    assert_eq!(
        count(
            &pool,
            "instance_enroll_tokens",
            "token_sha256 IN ('one-use', 'two-use')"
        )
        .await,
        0,
        "spent tokens cleared by a later mint"
    );
    // GC: young tombstones stay; every dead token goes (here `short`, expired by then), the
    // live one stays.
    let dead_at = |t: i64| format!("({MINE}) AND (uses_left <= 0 OR expires_ms <= {t})");
    let dead = count(&pool, "instance_enroll_tokens", &dead_at(now + 5_000)).await;
    assert_eq!(dead, 1, "`short`, expired at now + 5 s");
    assert_eq!(
        store
            .gc(enroll::REVOKE_GC_MS, now + 5_000, 500)
            .await
            .unwrap(),
        dead as u64,
        "exactly the dead tokens, no tombstone"
    );
    assert_eq!(
        count(&pool, "instance_enroll_tokens", &dead_at(now + 5_000)).await,
        0,
        "no dead token is left"
    );
    assert_eq!(count(&pool, "instance_enrolled", TOMBSTONES).await, 2);
    assert_eq!(
        count(&pool, "instance_enroll_tokens", "token_sha256 = 'live'").await,
        1
    );
    assert_eq!(count(&pool, "instance_enroll_tokens", MINE).await, 1);
    assert!(store.spend("live", now).await.unwrap().is_some());
    store
        .save_token("live-2", "l", now + 600_000, 1, now)
        .await
        .unwrap();

    // Old tombstones go, bounded by the limit; live rows and tokens never do.
    sqlx::query(
        "UPDATE noetl.instance_enrolled SET deleted_at = now() - interval '8 days' WHERE deleted_at IS NOT NULL",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        store.gc(enroll::REVOKE_GC_MS, now, 1).await.unwrap(),
        1,
        "one tombstone (bounded); the spent `live` token was already cleared by the `live-2` mint"
    );
    assert_eq!(count(&pool, "instance_enrolled", TOMBSTONES).await, 1);
    assert_eq!(store.gc(enroll::REVOKE_GC_MS, now, 500).await.unwrap(), 1);
    assert_eq!(count(&pool, "instance_enrolled", TOMBSTONES).await, 0);
    assert_eq!(store.gc(enroll::REVOKE_GC_MS, now, 500).await.unwrap(), 0);
    assert_eq!(ids(&store.list().await.unwrap()), vec!["ni-old", "ni-b"]);
    assert!(store.spend("live-2", now).await.unwrap().is_some());

    // Collected: both ids may enroll again.
    assert!(store.add(&rec("ni-a", now + 10), OLD).await.unwrap());
    assert!(store.add(&rec("ni-unknown", now + 11), OLD).await.unwrap());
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
    s.admin_token = Some(ADMIN_TOKEN.into());
    s
}

/// The operator bearer the admin routes require (whatever the auth gate's mode).
const ADMIN_TOKEN: &str = "test-operator-token";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg_two_servers_revoke() {
    let _serial = PG_LOCK.lock().await;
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
    assert!(book_a.add(&rec(id, now_ms()), OLD).await.unwrap());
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
        .bearer_auth(ADMIN_TOKEN)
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
        // A token minted long before (OLD): it must lose to a revoke that lands first.
        let add = tokio::spawn(async move { ba.add(&rec(&r1, now_ms()), OLD).await.unwrap() });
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

/// The token cap is a physical bound under concurrency (advisory lock), and dead rows are
/// cleared before the count, so a table full of expired tokens does not block minting.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg_token_cap_is_exact_under_concurrency() {
    let _serial = PG_LOCK.lock().await;
    let Some(pool) = pool().await else {
        eprintln!("NOETL_TEST_PG_URL unset: skipped");
        return;
    };
    let now = now_ms();
    let mut capped = PgEnroll::new(pool.clone()).await.unwrap();
    capped.max_tokens = 3;
    let capped = Arc::new(capped);

    let hs: Vec<_> = (0..10)
        .map(|i| {
            let s = capped.clone();
            tokio::spawn(async move {
                s.save_token(&format!("race-{i}"), "r", now + 60_000, 1, now)
                    .await
            })
        })
        .collect();
    let mut ok = 0;
    for h in hs {
        match h.await.unwrap() {
            Ok(()) => ok += 1,
            Err(e) => assert_eq!(e, enroll::TOO_MANY_TOKENS),
        }
    }
    assert_eq!(ok, 3, "exactly the cap");
    assert_eq!(
        count(
            &pool,
            "instance_enroll_tokens",
            "token_sha256 LIKE 'race-%'"
        )
        .await,
        3
    );

    // Full of expired tokens: the mint clears them first and succeeds.
    sqlx::query("DELETE FROM noetl.instance_enroll_tokens WHERE token_sha256 LIKE 'race-%'")
        .execute(&pool)
        .await
        .unwrap();
    for i in 0..5 {
        sqlx::query(
            "INSERT INTO noetl.instance_enroll_tokens (token_sha256, label, expires_ms, uses_left) VALUES ($1, 'x', $2, 1)",
        )
        .bind(format!("dead-{i}"))
        .bind(now - 1)
        .execute(&pool)
        .await
        .unwrap();
    }
    capped
        .save_token("fresh", "f", now + 60_000, 1, now)
        .await
        .expect("dead rows are cleared before the count");
    assert_eq!(
        count(
            &pool,
            "instance_enroll_tokens",
            "token_sha256 LIKE 'race-%' OR token_sha256 LIKE 'dead-%' OR token_sha256 = 'fresh'"
        )
        .await,
        1,
        "only `fresh`: the dead rows were cleared"
    );

    drop_tables(&pool).await;
}

/// Tombstone GC does not depend on clocks: a tombstone older than `REVOKE_GC_MS` stays while
/// a token row issued at or before it is unspent, and goes once that token is spent (or
/// expired, in the same pass). A token issued after it does not hold it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg_tombstone_waits_for_older_unspent_tokens() {
    let _serial = PG_LOCK.lock().await;
    let Some(pool) = pool().await else {
        eprintln!("NOETL_TEST_PG_URL unset: skipped");
        return;
    };
    let now = now_ms();
    let store = PgEnroll::new(pool.clone()).await.unwrap();
    let far = now + 30 * 24 * 60 * 60 * 1000;
    let (k, j) = (
        "ni-00000000000000000000000000000d01",
        "ni-00000000000000000000000000000d02",
    );
    assert!(!store.revoke(k, now).await.unwrap());
    assert!(!store.revoke(j, now).await.unwrap());
    // Both tombstones 8 days old (past the window); `older` issued 9 days ago and unspent,
    // valid by the app clock (`far`), so it could still be redeemed. `newer` was issued
    // after the revocations; `stale` was issued before them and has expired (app clock).
    sqlx::query("UPDATE noetl.instance_enrolled SET deleted_at = now() - interval '8 days'")
        .execute(&pool)
        .await
        .unwrap();
    store.save_token("older", "o", far, 2, now).await.unwrap();
    store.save_token("newer", "n", far, 1, now).await.unwrap();
    sqlx::query("UPDATE noetl.instance_enroll_tokens SET created_at = now() - interval '9 days' WHERE token_sha256 = 'older'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        store.gc(enroll::REVOKE_GC_MS, now, 500).await.unwrap(),
        0,
        "an older token that could still be spent holds both tombstones"
    );
    assert!(tombstoned(&pool, k).await && tombstoned(&pool, j).await);

    // One use spent, one left: still held.
    assert!(store.spend("older", now).await.unwrap().is_some());
    assert_eq!(store.gc(enroll::REVOKE_GC_MS, now, 500).await.unwrap(), 0);
    assert!(tombstoned(&pool, k).await);
    // The last use: the token row is dead, and GC takes it and both tombstones (bounded).
    assert!(store.spend("older", now).await.unwrap().is_some());
    assert_eq!(
        store.gc(enroll::REVOKE_GC_MS, now, 1).await.unwrap(),
        2,
        "the spent token and one tombstone"
    );
    assert_eq!(store.gc(enroll::REVOKE_GC_MS, now, 500).await.unwrap(), 1);
    assert!(!tombstoned(&pool, k).await && !tombstoned(&pool, j).await);
    assert_eq!(
        count(&pool, "instance_enroll_tokens", "token_sha256 = 'newer'").await,
        1,
        "the live, newer token stays"
    );

    // Expiry (app clock) releases a tombstone too, in the same pass as the token goes.
    assert!(!store.revoke(k, now).await.unwrap());
    sqlx::query("UPDATE noetl.instance_enrolled SET deleted_at = now() - interval '8 days'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO noetl.instance_enroll_tokens (token_sha256, label, expires_ms, uses_left, created_at) VALUES ('stale', 's', $1, 1, now() - interval '9 days')",
    )
    .bind(now + 1_000)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(store.gc(enroll::REVOKE_GC_MS, now, 500).await.unwrap(), 0);
    assert!(tombstoned(&pool, k).await);
    assert_eq!(
        store
            .gc(enroll::REVOKE_GC_MS, now + 1_000, 500)
            .await
            .unwrap(),
        2,
        "the expired token, then the tombstone it held"
    );
    assert!(!tombstoned(&pool, k).await);

    drop_tables(&pool).await;
}

/// GC racing a revoke that moves an old tombstone forward: the GC's subquery picked the row
/// from its snapshot, but the DELETE re-checks the age on the newest row version, so the
/// refreshed tombstone survives.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg_gc_does_not_delete_a_tombstone_a_revoke_just_refreshed() {
    let _serial = PG_LOCK.lock().await;
    let Some(pool) = pool().await else {
        eprintln!("NOETL_TEST_PG_URL unset: skipped");
        return;
    };
    let now = now_ms();
    let store = Arc::new(PgEnroll::new(pool.clone()).await.unwrap());
    let id = "ni-00000000000000000000000000000e01";
    assert!(!store.revoke(id, now).await.unwrap());
    sqlx::query("UPDATE noetl.instance_enrolled SET deleted_at = now() - interval '8 days'")
        .execute(&pool)
        .await
        .unwrap();

    // A second revoke, holding the row (uncommitted) with the tombstone dated now.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query(
        "UPDATE noetl.instance_enrolled SET deleted_at = clock_timestamp() WHERE instance_id = $1",
    )
    .bind(id)
    .execute(&mut *tx)
    .await
    .unwrap();
    // GC starts: its snapshot still sees the 8-day-old tombstone, and its DELETE blocks.
    let s = store.clone();
    let gc = tokio::spawn(async move { s.gc(enroll::REVOKE_GC_MS, now, 500).await.unwrap() });
    let mut waited = 0;
    loop {
        let (n,): (i64,) = sqlx::query_as(
            "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        if n > 0 {
            break;
        }
        waited += 1;
        assert!(waited < 200, "GC never blocked on the row");
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    tx.commit().await.unwrap();
    assert_eq!(
        gc.await.unwrap(),
        0,
        "the refreshed tombstone is not deleted"
    );
    assert!(tombstoned(&pool, id).await);

    drop_tables(&pool).await;
}

/// Backdate a tombstone 8 days (past `REVOKE_GC_MS`) and a token 9 days (before it).
async fn backdate(pool: &sqlx::PgPool, id: &str, token: &str) {
    sqlx::query(
        "UPDATE noetl.instance_enrolled SET deleted_at = now() - interval '8 days' WHERE instance_id = $1",
    )
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE noetl.instance_enroll_tokens SET created_at = now() - interval '9 days' WHERE token_sha256 = $1",
    )
    .bind(token)
    .execute(pool)
    .await
    .unwrap();
}

/// `redeem` spends the final use of a token minted before a revocation and refuses in one
/// transaction, so GC (which may then collect the old tombstone) never leaves a gap in which
/// the enrollment lands on a fresh row. Sequential, then redeem and GC racing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg_redeem_of_a_final_pre_revocation_use_never_resurrects() {
    let _serial = PG_LOCK.lock().await;
    let Some(pool) = pool().await else {
        eprintln!("NOETL_TEST_PG_URL unset: skipped");
        return;
    };
    let now = now_ms();
    let far = now + 30 * 24 * 60 * 60 * 1000;
    let store = Arc::new(PgEnroll::new(pool.clone()).await.unwrap());
    let live = |id: String| {
        let s = store.clone();
        async move { ids(&s.list().await.unwrap()).contains(&id.as_str()) }
    };

    let id = "ni-00000000000000000000000000000f01";
    store.save_token("pre", "p", far, 1, now).await.unwrap();
    assert!(!store.revoke(id, now).await.unwrap());
    backdate(&pool, id, "pre").await;
    assert_eq!(
        store.redeem("pre", &rec(id, now), now).await.unwrap(),
        enroll::Redeemed::Revoked
    );
    assert!(tombstoned(&pool, id).await);
    store.gc(enroll::REVOKE_GC_MS, now, 500).await.unwrap();
    assert!(
        !tombstoned(&pool, id).await,
        "collected: no older unspent token holds it"
    );
    assert!(!live(id.to_string()).await, "and not resurrected");
    assert_eq!(
        store.redeem("pre", &rec(id, now), now).await.unwrap(),
        enroll::Redeemed::InvalidToken,
        "the use is spent"
    );
    assert_eq!(
        store.redeem("nope", &rec(id, now), now).await.unwrap(),
        enroll::Redeemed::InvalidToken
    );
    // A token minted after the revocation enrolls, under its own label.
    assert!(!store.revoke(id, now).await.unwrap());
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    store.save_token("post", "post", far, 1, now).await.unwrap();
    assert_eq!(
        store.redeem("post", &rec(id, now), now).await.unwrap(),
        enroll::Redeemed::Enrolled {
            label: "post".into()
        }
    );
    assert_eq!(store.list().await.unwrap()[0].label, "post");

    // Racing: the final pre-revocation use against GC past the window, many times.
    for i in 0..30 {
        let rid = format!("ni-00000000000000000000000000001{i:03}");
        let tok = format!("race-{i}");
        store.save_token(&tok, "r", far, 1, now).await.unwrap();
        assert!(!store.revoke(&rid, now).await.unwrap());
        backdate(&pool, &rid, &tok).await;
        let (s1, s2, r1, t1) = (store.clone(), store.clone(), rid.clone(), tok.clone());
        let redeem = tokio::spawn(async move { s1.redeem(&t1, &rec(&r1, now), now).await });
        let gc = tokio::spawn(async move { s2.gc(enroll::REVOKE_GC_MS, now, 500).await });
        assert_eq!(
            redeem.await.unwrap().unwrap(),
            enroll::Redeemed::Revoked,
            "{rid}"
        );
        gc.await.unwrap().unwrap();
        store.gc(enroll::REVOKE_GC_MS, now, 500).await.unwrap();
        assert!(!live(rid.clone()).await, "{rid} is never live");
    }

    drop_tables(&pool).await;
}

/// A revocation beats every token minted before it, even one still valid days later with a
/// GC run in between; a token minted after it enrolls the id again; and a second revoke
/// moves the tombstone forward.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg_revocation_beats_older_tokens() {
    let _serial = PG_LOCK.lock().await;
    let Some(pool) = pool().await else {
        eprintln!("NOETL_TEST_PG_URL unset: skipped");
        return;
    };
    let now = now_ms();
    let store = PgEnroll::new(pool.clone()).await.unwrap();
    // `created_at` and `deleted_at` come from the database clock in whole microseconds,
    // and issue times are floored to the millisecond: keep the steps apart.
    let tick = || tokio::time::sleep(std::time::Duration::from_millis(5));
    let id = "ni-00000000000000000000000000000c01";
    let far = now + 30 * 24 * 60 * 60 * 1000;

    store.save_token("pre", "p", far, 5, now).await.unwrap();
    let t = store.spend("pre", now).await.unwrap().unwrap();
    assert!(store.add(&rec(id, now), t.issued_ms).await.unwrap());
    tick().await;
    assert!(
        store.revoke(id, now).await.unwrap(),
        "a live row was revoked"
    );
    let t = store.spend("pre", now).await.unwrap().unwrap();
    assert!(!store.add(&rec(id, now), t.issued_ms).await.unwrap());

    // Days later (the token still valid), with a GC whose window is not reached.
    sqlx::query("UPDATE noetl.instance_enrolled SET deleted_at = deleted_at - interval '6 days' WHERE instance_id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE noetl.instance_enroll_tokens SET created_at = created_at - interval '6 days' WHERE token_sha256 = 'pre'")
        .execute(&pool)
        .await
        .unwrap();
    store.gc(enroll::REVOKE_GC_MS, now, 500).await.unwrap();
    assert!(tombstoned(&pool, id).await, "a young tombstone stays");
    let t = store.spend("pre", now).await.unwrap().unwrap();
    assert!(!store.add(&rec(id, now), t.issued_ms).await.unwrap());
    assert!(!ids(&store.list().await.unwrap()).contains(&id));

    // A token minted after the revocation enrolls it again.
    store.save_token("post", "p", far, 1, now).await.unwrap();
    let t = store.spend("post", now).await.unwrap().unwrap();
    assert!(store.add(&rec(id, now), t.issued_ms).await.unwrap());
    assert!(!tombstoned(&pool, id).await);
    assert_eq!(ids(&store.list().await.unwrap()), vec![id]);

    // Two revokes: the second moves the tombstone forward, past a token minted between.
    tick().await;
    assert!(store.revoke(id, now).await.unwrap());
    tick().await;
    store.save_token("mid", "m", far, 1, now).await.unwrap();
    tick().await;
    assert!(
        !store.revoke(id, now).await.unwrap(),
        "already revoked: false, but dated now"
    );
    let t = store.spend("mid", now).await.unwrap().unwrap();
    assert!(!store.add(&rec(id, now), t.issued_ms).await.unwrap());
    tick().await;
    store.save_token("last", "l", far, 1, now).await.unwrap();
    let t = store.spend("last", now).await.unwrap().unwrap();
    assert!(store.add(&rec(id, now), t.issued_ms).await.unwrap());

    drop_tables(&pool).await;
}

/// A mint stuck behind the advisory lock gives up on the SERVER (`lock_timeout`), so its
/// pool connection comes back even when the caller's Tokio timeout dropped the future
/// first: a pool of 2 survives repeated stuck mints, and minting works once the lock goes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg_mint_lock_timeout_does_not_drain_the_pool() {
    use std::time::{Duration, Instant};
    let _serial = PG_LOCK.lock().await;
    let Some(pool) = pool().await else {
        eprintln!("NOETL_TEST_PG_URL unset: skipped");
        return;
    };
    let small = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .acquire_timeout(Duration::from_secs(5))
        .connect(&pg_url().unwrap())
        .await
        .expect("connect the small pool");
    let mut store = PgEnroll::new(small.clone()).await.unwrap();
    store.lock_timeout = Duration::from_millis(200);
    let store = Arc::new(store);
    let now = now_ms();
    let far = now + 60 * 60 * 1000;

    // Another session holds the mint lock (on the big pool, outside `small`).
    let mut holder = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('noetl.instance_enroll_tokens'))")
        .execute(&mut *holder)
        .await
        .unwrap();

    // 4 concurrent mints on 2 connections: each is refused with "timed out", none hangs.
    let started = Instant::now();
    let hs: Vec<_> = (0..4)
        .map(|i| {
            let s = store.clone();
            tokio::spawn(async move {
                tokio::time::timeout(
                    Duration::from_secs(2),
                    s.save_token(&format!("stuck-{i}"), "s", far, 1, now),
                )
                .await
            })
        })
        .collect();
    for h in hs {
        let e = h
            .await
            .unwrap()
            .expect("the DB lock_timeout answers well within 2 s")
            .unwrap_err();
        assert!(e.contains("timed out"), "{e}");
    }
    assert!(started.elapsed() < Duration::from_secs(2));

    // The Codex case: the caller drops the futures (as the route's Tokio timeout does)
    // before the DB gives up. The connections still come back: a later mint, with the lock
    // still held, gets a connection and its own "timed out" rather than an acquire timeout.
    for i in 0..4 {
        let r = tokio::time::timeout(
            Duration::from_millis(30),
            store.save_token(&format!("dropped-{i}"), "d", far, 1, now),
        )
        .await;
        assert!(r.is_err(), "still behind the lock: cut off by the caller");
    }
    let e = tokio::time::timeout(
        Duration::from_secs(3),
        store.save_token("after-drop", "a", far, 1, now),
    )
    .await
    .expect("connections were freed by the server-side timeout")
    .unwrap_err();
    assert!(e.contains("timed out"), "{e}");

    // Lock released: minting on the same pool works again.
    holder.rollback().await.unwrap();
    store
        .save_token("after-release", "r", far, 1, now)
        .await
        .expect("the pool recovered");
    assert_eq!(
        count(
            &pool,
            "instance_enroll_tokens",
            "token_sha256 LIKE 'stuck-%' OR token_sha256 LIKE 'dropped-%' \
             OR token_sha256 IN ('after-drop', 'after-release')"
        )
        .await,
        1,
        "only `after-release` was stored"
    );

    small.close().await;
    drop_tables(&pool).await;
}

/// GC takes no advisory lock, but its DELETEs wait on row locks (a token row a redeem holds,
/// an enrolled row a revoke holds). Those waits are bounded on the server too: with another
/// session holding a dead token row `FOR UPDATE`, concurrent GCs on a pool of 2 each answer
/// "timed out", dropped GC futures do not leak connections, and after the release a GC and a
/// mint on the same pool succeed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg_gc_lock_timeout_does_not_drain_the_pool() {
    use std::time::{Duration, Instant};
    let _serial = PG_LOCK.lock().await;
    let Some(pool) = pool().await else {
        eprintln!("NOETL_TEST_PG_URL unset: skipped");
        return;
    };
    let small = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .acquire_timeout(Duration::from_secs(5))
        .connect(&pg_url().unwrap())
        .await
        .expect("connect the small pool");
    let mut store = PgEnroll::new(small.clone()).await.unwrap();
    store.lock_timeout = Duration::from_millis(200);
    let store = Arc::new(store);
    let now = now_ms();
    let exp = now + 60 * 60 * 1000;
    // GC runs with an app clock past `exp`, so this token row is dead (expired) to it.
    let later = exp + 1;
    store.save_token("dead", "d", exp, 1, now).await.unwrap();

    // Another session holds that row (on the big pool, outside `small`).
    let mut holder = pool.begin().await.unwrap();
    sqlx::query(
        "SELECT 1 FROM noetl.instance_enroll_tokens WHERE token_sha256 = 'dead' FOR UPDATE",
    )
    .execute(&mut *holder)
    .await
    .unwrap();

    // 4 concurrent GCs on 2 connections: each is refused with "timed out", none hangs.
    let started = Instant::now();
    let hs: Vec<_> = (0..4)
        .map(|_| {
            let s = store.clone();
            tokio::spawn(async move {
                tokio::time::timeout(
                    Duration::from_secs(2),
                    s.gc(enroll::REVOKE_GC_MS, later, 500),
                )
                .await
            })
        })
        .collect();
    for h in hs {
        let e = h
            .await
            .unwrap()
            .expect("the DB lock_timeout answers well within 2 s")
            .unwrap_err();
        assert!(e.contains("timed out"), "{e}");
    }
    assert!(started.elapsed() < Duration::from_secs(2));

    // The caller drops GC futures before the DB gives up (as the sweep's Tokio timeout
    // does): the connections still come back, so a later GC gets one and its own
    // "timed out" rather than an acquire timeout.
    for _ in 0..4 {
        let r = tokio::time::timeout(
            Duration::from_millis(30),
            store.gc(enroll::REVOKE_GC_MS, later, 500),
        )
        .await;
        assert!(
            r.is_err(),
            "still behind the row lock: cut off by the caller"
        );
    }
    let e = tokio::time::timeout(
        Duration::from_secs(3),
        store.gc(enroll::REVOKE_GC_MS, later, 500),
    )
    .await
    .expect("connections were freed by the server-side timeout")
    .unwrap_err();
    assert!(e.contains("timed out"), "{e}");
    assert_eq!(
        count(&pool, "instance_enroll_tokens", "token_sha256 = 'dead'").await,
        1,
        "nothing was deleted while the row was held"
    );

    // Row released: GC and minting on the same pool work again.
    holder.rollback().await.unwrap();
    assert_eq!(
        store
            .gc(enroll::REVOKE_GC_MS, later, 500)
            .await
            .expect("the pool recovered"),
        1,
        "the dead token is collected"
    );
    store
        .save_token("after-release", "r", exp, 1, now)
        .await
        .expect("minting works on the same pool");
    assert_eq!(
        count(
            &pool,
            "instance_enroll_tokens",
            "token_sha256 IN ('dead', 'after-release')"
        )
        .await,
        1,
        "the dead token is gone, the new one stored"
    );

    small.close().await;
    drop_tables(&pool).await;
}
