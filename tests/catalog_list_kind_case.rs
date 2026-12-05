//! `POST /api/catalog/list` must return every stored spelling of a kind.
//!
//! noetl/server#449. Measured on prod, the catalog holds both `Playbook`
//! (written before register started lowercasing) and `playbook` (every register
//! since). The GUI posts `{"resource_type":"Playbook"}`. A case-sensitive
//! `WHERE kind = $1` then returns one half and omits the other, and neither
//! half is empty, so the omission looks like a catalog that simply does not
//! contain those playbooks.
//!
//! Lowercasing only the requested kind does not fix that: the GUI's `Playbook`
//! becomes `playbook` and the legacy rows still miss. The predicate has to fold
//! the column too (`LOWER(kind) = $1` with the parameter lowercased). There is
//! no index on `noetl.catalog.kind` — only the primary key and `UNIQUE (path,
//! version)` — so the function call does not change a plan.
//!
//! ⚠ Gated on `NOETL_TEST_DATABASE_URL` and skipped when absent, so CI without a
//! database stays green. The CI-runnable guard is
//! `db::queries::catalog::catalog_listing_shape::the_kind_filter_is_case_insensitive_on_both_the_column_and_the_parameter`.
//! That guard reads the SQL text. This file executes it: a string match cannot
//! tell that Postgres `LOWER('Playbook')` equals the bound `'playbook'`, which
//! is the same reason `tests/catalog_list_decodes_against_postgres.rs` exists
//! beside its source guard.
//!
//! The rows are inserted as SQL on purpose. `register` lowercases `kind` before
//! insert, so it cannot recreate the legacy spelling this bug is about.
//!
//! Run locally:
//!   NOETL_TEST_DATABASE_URL=postgres://postgres:x@127.0.0.1:15443/postgres \
//!     cargo test --test catalog_list_kind_case -- --nocapture

use noetl_server::db::models::CatalogEntriesRequest;
use noetl_server::services::CatalogService;

async fn pool() -> Option<sqlx::PgPool> {
    let url = std::env::var("NOETL_TEST_DATABASE_URL").ok()?;
    Some(sqlx::PgPool::connect(&url).await.expect("connect"))
}

async fn fixture(pool: &sqlx::PgPool) {
    sqlx::query("CREATE SCHEMA IF NOT EXISTS noetl")
        .execute(pool)
        .await
        .unwrap();
    // Same column types as `catalog_list_decodes_against_postgres`: `created_at`
    // is `timestamp`, not `timestamptz`, because the listing does
    // `created_at AT TIME ZONE 'UTC'`.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS noetl.catalog (
            catalog_id bigint, path text, kind text, version smallint,
            content text, layout jsonb, payload jsonb, meta jsonb,
            created_at timestamp DEFAULT now())",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("DELETE FROM noetl.catalog")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO noetl.catalog
            (catalog_id, path, kind, version, content, payload, meta, created_at)
         VALUES
            (1, 'muno/playbooks/itinerary-planner', 'playbook', 1,
             'kind: playbook', '{\"metadata\":{\"name\":\"itinerary\"}}'::jsonb, '{}'::jsonb,
             '2026-09-01'),
            (2, 'legacy/capitalised', 'Playbook', 1,
             'kind: Playbook', '{\"metadata\":{\"name\":\"legacy\"}}'::jsonb, '{}'::jsonb,
             '2026-01-01'),
            (3, 'tools/one', 'mcp', 1,
             'kind: mcp', '{}'::jsonb, '{}'::jsonb,
             '2026-08-01')",
    )
    .execute(pool)
    .await
    .unwrap();
}

fn paths_of(entries: &[noetl_server::db::models::CatalogEntryResponse]) -> Vec<String> {
    let mut paths: Vec<String> = entries.iter().map(|e| e.path.clone()).collect();
    paths.sort();
    paths
}

#[tokio::test]
async fn playbook_filter_returns_both_stored_spellings() {
    let Some(pool) = pool().await else {
        eprintln!("skipped: NOETL_TEST_DATABASE_URL not set");
        return;
    };
    fixture(&pool).await;
    let service = CatalogService::new(pool);

    // The three bodies the issue measured, plus a third capitalisation no caller
    // is required to get right by accident.
    for asked in ["Playbook", "playbook", "PLAYBOOK"] {
        let req: CatalogEntriesRequest =
            serde_json::from_str(&format!(r#"{{"resource_type":"{asked}"}}"#)).unwrap();
        let listed = service
            .list(&req)
            .await
            .unwrap_or_else(|e| panic!("list resource_type={asked}: {e}"));
        assert_eq!(
            listed.total, 2,
            "resource_type={asked} must match both stored spellings, not one half"
        );
        assert_eq!(listed.entries.len() as i64, listed.total);
        assert!(!listed.truncated, "an unpaged list of 2 is not a window");
        assert_eq!(
            paths_of(&listed.entries),
            vec![
                "legacy/capitalised".to_string(),
                "muno/playbooks/itinerary-planner".to_string(),
            ],
            "resource_type={asked}"
        );
    }

    // The match folds the comparison; it does not rewrite the stored kind.
    let legacy: CatalogEntriesRequest =
        serde_json::from_str(r#"{"resource_type":"Playbook"}"#).unwrap();
    let listed = service.list(&legacy).await.unwrap();
    let mut kinds: Vec<&str> = listed.entries.iter().map(|e| e.kind.as_str()).collect();
    kinds.sort();
    assert_eq!(
        kinds,
        vec!["Playbook", "playbook"],
        "listing must not rewrite the stored spelling"
    );

    // A different kind still filters, and its own capitalisation folds too.
    let mcp: CatalogEntriesRequest = serde_json::from_str(r#"{"resource_type":"Mcp"}"#).unwrap();
    let listed = service.list(&mcp).await.unwrap();
    assert_eq!(listed.total, 1);
    assert_eq!(listed.entries[0].path, "tools/one");
    assert_eq!(listed.entries[0].kind, "mcp");

    // No filter is the whole catalog, so a playbook filter that returned 3
    // would be "matched everything" rather than "matched both spellings".
    let all: CatalogEntriesRequest = serde_json::from_str("{}").unwrap();
    let listed = service.list(&all).await.unwrap();
    assert_eq!(listed.total, 3);
    assert_eq!(listed.entries.len(), 3);
}
