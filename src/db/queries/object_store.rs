//! `noetl.object_store` queries — the durable object tier for large result
//! payloads (Arrow Feather, etc.), keyed by the §7 physical object key
//! (noetl/ai-meta#105 Round 5).
//!
//! This is the server-mediated backend for a plug-in's `noetl.object_put`
//! capability: the system worker pool writes the Feather bytes through the
//! server API at the cell/shard physical key, so placement, audit, and the
//! [data-access boundary](https://github.com/noetl/noetl/blob/main/agents/rules/data-access-boundary.md)
//! stay enforced — workers never touch the object store directly.
//!
//! This first tier stores bytes as `BYTEA` in Postgres, mirroring
//! `db::queries::plugin_module` and `result_store`. A gcs / s3 / Ceph backend
//! behind the same endpoint is a config-swappable follow-up; the HTTP contract
//! is the stable surface.

use sqlx::Row;

use crate::db::DbPool;
use crate::error::AppResult;

/// A stored object.
#[derive(Debug, Clone)]
pub struct ObjectRow {
    /// SHA-256 hex digest of the bytes.
    pub digest: String,
    /// Media type (`application/vnd.apache.arrow.feather`, …).
    pub media_type: String,
    /// The object bytes.
    pub bytes: Vec<u8>,
}

/// Idempotent table creation at startup; server-owned end to end.
pub async fn ensure_table(pool: &DbPool) -> AppResult<()> {
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS noetl.object_store (
            object_key  TEXT PRIMARY KEY,
            digest      TEXT NOT NULL,
            media_type  TEXT NOT NULL DEFAULT 'application/octet-stream',
            bytes       BYTEA NOT NULL,
            created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
        )
        "#,
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Write (or overwrite) the object at `object_key`. Object writes are
/// content-addressed by the §7 key, so a re-write at the same key (a retry)
/// replaces the bytes idempotently — `digest` always reflects the current
/// bytes.
pub async fn put(
    pool: &DbPool,
    object_key: &str,
    digest: &str,
    media_type: &str,
    bytes: &[u8],
) -> AppResult<()> {
    sqlx::query(
        r#"
        INSERT INTO noetl.object_store (object_key, digest, media_type, bytes)
        VALUES ($1, $2, $3, $4)
        ON CONFLICT (object_key) DO UPDATE
          SET digest = EXCLUDED.digest,
              media_type = EXCLUDED.media_type,
              bytes = EXCLUDED.bytes,
              created_at = now()
        "#,
    )
    .bind(object_key)
    .bind(digest)
    .bind(media_type)
    .bind(bytes)
    .execute(pool)
    .await?;
    Ok(())
}

/// Fetch the object at `object_key`, or `None` (caller → HTTP 404).
pub async fn get(pool: &DbPool, object_key: &str) -> AppResult<Option<ObjectRow>> {
    let rows = sqlx::query(
        r#"
        SELECT digest, media_type, bytes
        FROM noetl.object_store
        WHERE object_key = $1
        LIMIT 1
        "#,
    )
    .bind(object_key)
    .fetch_all(pool)
    .await?;

    Ok(rows.into_iter().next().map(|r| ObjectRow {
        digest: r.get::<String, _>("digest"),
        media_type: r.get::<String, _>("media_type"),
        bytes: r.get::<Vec<u8>, _>("bytes"),
    }))
}

/// Resolve an over-budget result's JSON-tier object by its canonical logical
/// coordinates (noetl/ai-meta#104 Phase C read path for the explicit
/// `artifact get` / `result_fetch` lazy-load surface).
///
/// The producer-staged / materialised result-tier object lives at the §7
/// physical key
/// `noetl/env=…/region=…/cell=…/shard=…/tenant=…/project=…/date=…/execution=<eid>/results/<step>/<frame>/<row>/<attempt>.json`.
/// The caller (`resolve_ref`) has the canonical logical coordinates
/// (`<eid>/<step>/<frame>/<row>/<attempt>`) from the worker-stamped
/// `reference.uri` but NOT the env/region/cell/shard/date placement prefix
/// (that needs the cell registry + the snowflake date partition). Rather than
/// reconstruct the full key — which would drag the cell-placement + arrow-decode
/// graph onto the lean control plane — anchor on the placement-independent
/// **suffix**: the logical tail is unique per `(execution, step, frame, row,
/// attempt)`, so a single suffix match resolves the object without knowing the
/// physical placement.
///
/// Scoped to the JSON tier (`.json`): a non-tabular over-budget result stores
/// its scrubbed `result.context` as JSON, byte-identical to what the legacy
/// `result_store` row held, so the returned body matches the legacy resolve
/// contract exactly. Tabular results tier as Arrow Feather and are resolved via
/// the worker's bulk-binding `resolve_by_urn` path (which owns the arrow decode
/// the control plane deliberately does not carry).
///
/// `logical_tail` is `<step>/<frame>/<row>/<attempt>`; LIKE metacharacters in it
/// are escaped so a step name with `%`/`_` cannot widen the match.
pub async fn get_result_tier_json(
    pool: &DbPool,
    execution_id: i64,
    logical_tail: &str,
) -> AppResult<Option<ObjectRow>> {
    // Escape LIKE metacharacters (\ % _) in the caller-supplied tail so the
    // match stays anchored to exactly this result's coordinates.
    let escaped_tail = escape_like(logical_tail);
    let pattern = format!("%/execution={execution_id}/results/{escaped_tail}.json");
    let rows = sqlx::query(
        r#"
        SELECT digest, media_type, bytes
        FROM noetl.object_store
        WHERE object_key LIKE $1 ESCAPE '\'
        ORDER BY created_at DESC
        LIMIT 1
        "#,
    )
    .bind(pattern)
    .fetch_all(pool)
    .await?;

    Ok(rows.into_iter().next().map(|r| ObjectRow {
        digest: r.get::<String, _>("digest"),
        media_type: r.get::<String, _>("media_type"),
        bytes: r.get::<Vec<u8>, _>("bytes"),
    }))
}

/// Build the `LIKE` pattern [`get_result_tier_json_by_step`] matches on.
///
/// Split out so the anchoring can be tested without a database — the two ways
/// this can be wrong are both silent. Too loose and a legacy ref resolves to
/// *another step's* result (worse than the 404 it replaces); too tight and the
/// fallback never fires and the bug it exists for is still live.
///
/// * `/results/<step>/` keeps `<step>` a whole path segment, so `map` cannot
///   match `map_offers`.
/// * LIKE metacharacters in the step name are escaped, so a step containing
///   `%` or `_` cannot widen the match.
/// * Frame/row/attempt stay wildcard: a legacy ref does not carry them.
fn tier_step_pattern(execution_id: i64, step: &str) -> String {
    let escaped_step = escape_like(step);
    format!("%/execution={execution_id}/results/{escaped_step}/%.json")
}

/// Escape the LIKE metacharacters (`\` `%` `_`) in `s` so it matches only
/// itself. For patterns used with `ESCAPE '\'`.
fn escape_like(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// Build the `LIKE` pattern [`newest_json_key`] matches on: the literal
/// `prefix`, then anything, then `.json`.
fn json_prefix_pattern(prefix: &str) -> String {
    format!("{}%.json", escape_like(prefix))
}

/// The most recently written `.json` key under the literal `prefix`, plus the
/// number of candidates (capped at 2: it answers "was this unambiguous?").
///
/// `put` resets `created_at` on overwrite, so this ranks by last write. Equal
/// timestamps go to the greatest key in byte order; `COLLATE "C"` keeps that
/// independent of the database locale and identical to the GCS backend.
///
/// Unlike [`list_keys`], the `.json` filter applies before the limit, so
/// Feather siblings cannot crowd out the JSON object.
pub async fn newest_json_key(pool: &DbPool, prefix: &str) -> AppResult<Option<(String, usize)>> {
    let rows = sqlx::query(
        r#"
        SELECT object_key
        FROM noetl.object_store
        WHERE object_key LIKE $1 ESCAPE '\'
        ORDER BY created_at DESC, object_key COLLATE "C" DESC
        LIMIT 2
        "#,
    )
    .bind(json_prefix_pattern(prefix))
    .fetch_all(pool)
    .await?;

    let count = rows.len();
    Ok(rows
        .into_iter()
        .next()
        .map(|r| (r.get::<String, _>("object_key"), count)))
}

/// Resolve an over-budget result's JSON-tier object from **only** the
/// `(execution_id, step)` pair — the coordinates a *legacy* reference carries
/// (noetl/ai-meta#343 FIX 3, the server-side belt-and-suspenders fallback).
///
/// [`get_result_tier_json`] needs the full logical tail
/// `<step>/<frame>/<row>/<attempt>`, which only a canonical `reference.uri`
/// supplies. A legacy `noetl://execution/<eid>/result/<name>/<id>` ref carries
/// `<eid>` and `<name>` and nothing else, so when the `noetl.result_store` row
/// was never written — which is exactly what
/// `NOETL_RESULT_STORE_DUAL_WRITE=false` guarantees — that reference is
/// unresolvable even though the bytes are sitting in the tier. Measured on prod
/// 2026-09-15: `GET /api/result/resolve` answered 404 in 0.19 s while 214 KB of
/// hotel results sat in `noetl.object_store`.
///
/// Anchoring on `/results/<step>/` keeps `<step>` a whole path segment, so a
/// step named `map` cannot match `map_offers`. Frame/row/attempt are left
/// wildcard because the legacy ref simply does not carry them; the newest
/// object wins, and the caller is told how many candidates matched so an
/// ambiguous (multi-frame / retried) step is observable rather than silent.
///
/// Returns `(row, candidate_count)`; `candidate_count` is capped at 2 — it
/// answers "was this unambiguous?", not "how many are there".
pub async fn get_result_tier_json_by_step(
    pool: &DbPool,
    execution_id: i64,
    step: &str,
) -> AppResult<Option<(ObjectRow, usize)>> {
    let pattern = tier_step_pattern(execution_id, step);
    let rows = sqlx::query(
        r#"
        SELECT digest, media_type, bytes
        FROM noetl.object_store
        WHERE object_key LIKE $1 ESCAPE '\'
        ORDER BY created_at DESC, object_key COLLATE "C" DESC
        LIMIT 2
        "#,
    )
    .bind(pattern)
    .fetch_all(pool)
    .await?;

    let count = rows.len();
    Ok(rows.into_iter().next().map(|r| {
        (
            ObjectRow {
                digest: r.get::<String, _>("digest"),
                media_type: r.get::<String, _>("media_type"),
                bytes: r.get::<Vec<u8>, _>("bytes"),
            },
            count,
        )
    }))
}

/// List object keys under `prefix` (most-recently-written first), capped at
/// `limit`. Backs the result-tier GC sweep ([noetl/ai-meta#104](https://github.com/noetl/ai-meta/issues/104)
/// Phase F) for the Postgres backend.
pub async fn list_keys(pool: &DbPool, prefix: &str, limit: i64) -> AppResult<Vec<String>> {
    let rows = sqlx::query(
        r#"
        SELECT object_key
        FROM noetl.object_store
        WHERE object_key LIKE $1 || '%'
        ORDER BY created_at DESC
        LIMIT $2
        "#,
    )
    .bind(prefix)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| r.get::<String, _>("object_key"))
        .collect())
}

/// Delete the object at `object_key`. Returns `true` if a row was removed
/// (idempotent — a missing key is `false`, not an error). Backs the result-tier
/// GC sweep ([noetl/ai-meta#104](https://github.com/noetl/ai-meta/issues/104) Phase F).
pub async fn delete(pool: &DbPool, object_key: &str) -> AppResult<bool> {
    let result = sqlx::query(
        r#"
        DELETE FROM noetl.object_store
        WHERE object_key = $1
        "#,
    )
    .bind(object_key)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// noetl/ai-meta#343 FIX 3. The legacy-ref tier fallback resolves on
    /// `(execution_id, step)` alone, so its anchoring is the only thing keeping
    /// it from serving the WRONG result — a failure mode strictly worse than the
    /// 404 it replaces, because a wrong payload is silent.
    #[test]
    fn the_step_pattern_matches_a_whole_segment_and_nothing_wider() {
        let p = tier_step_pattern(42, "map");
        assert_eq!(p, "%/execution=42/results/map/%.json");

        // The trailing `/` is what makes `map` a whole segment. A sibling step
        // whose name merely starts with it must not be reachable by this
        // pattern — `map_offers` is a real step name in
        // `travel/playbooks/flights-details`, sitting next to `map` in the same
        // execution.
        let key_wrong = "noetl/env=p/execution=42/results/map_offers/0/0/1.json";
        let key_right = "noetl/env=p/execution=42/results/map/0/0/1.json";
        assert!(
            !like_matches(&p, key_wrong),
            "must not match a sibling step"
        );
        assert!(like_matches(&p, key_right));

        // Scoped to the execution: the same step name in another execution is a
        // different result.
        assert!(!like_matches(
            &p,
            "noetl/env=p/execution=43/results/map/0/0/1.json"
        ));

        // Scoped to the JSON tier. Feather is decoded by the worker's
        // resolve-by-URN path, which owns the arrow decode the control plane
        // deliberately does not carry.
        assert!(!like_matches(
            &p,
            "noetl/env=p/execution=42/results/map/0/0/1.feather"
        ));
    }

    #[test]
    fn like_metacharacters_in_a_step_name_cannot_widen_the_match() {
        // `_` is LIKE's single-character wildcard. Unescaped, a step named
        // `map_offers` would match `mapXoffers` — and, worse, a step named
        // `%` would match every result in the execution.
        let p = tier_step_pattern(42, "map_offers");
        assert!(p.contains("map\\_offers"), "`_` must be escaped, got {p}");
        assert!(!like_matches(
            &p,
            "noetl/env=p/execution=42/results/mapXoffers/0/0/1.json"
        ));
        assert!(like_matches(
            &p,
            "noetl/env=p/execution=42/results/map_offers/0/0/1.json"
        ));

        let wild = tier_step_pattern(42, "%");
        assert!(wild.contains("\\%"), "`%` must be escaped, got {wild}");
        assert!(!like_matches(
            &wild,
            "noetl/env=p/execution=42/results/anything/0/0/1.json"
        ));
    }

    #[test]
    fn the_json_prefix_pattern_is_literal_and_json_only() {
        let p = json_prefix_pattern(r"noetl/results/a_b%c\d/");
        assert_eq!(p, r"noetl/results/a\_b\%c\\d/%.json");
        assert!(like_matches(&p, r"noetl/results/a_b%c\d/0/0/1.json"));
        for other in [
            r"noetl/results/aXb%c\d/0/0/1.json",
            r"noetl/results/a_bXXc\d/0/0/1.json",
            r"noetl/results/a_b%c\d_offers/0/0/1.json",
            r"noetl/results/a_b%c\d/0/0/1.feather",
            r"x/noetl/results/a_b%c\d/0/0/1.json",
        ] {
            assert!(!like_matches(&p, other), "must not match {other}");
        }
    }

    /// A minimal SQL-`LIKE` evaluator for `%`, `_` and `\` escapes — enough to
    /// check anchoring without a database. Postgres is the authority at runtime;
    /// this only has to agree about the three metacharacters the pattern uses.
    fn like_matches(pattern: &str, value: &str) -> bool {
        let p: Vec<char> = pattern.chars().collect();
        let v: Vec<char> = value.chars().collect();
        fn go(p: &[char], v: &[char]) -> bool {
            match p.first() {
                None => v.is_empty(),
                Some('%') => (0..=v.len()).any(|i| go(&p[1..], &v[i..])),
                Some('_') => !v.is_empty() && go(&p[1..], &v[1..]),
                Some('\\') => match (p.get(1), v.first()) {
                    (Some(lit), Some(c)) if lit == c => go(&p[2..], &v[1..]),
                    _ => false,
                },
                Some(lit) => match v.first() {
                    Some(c) if c == lit => go(&p[1..], &v[1..]),
                    _ => false,
                },
            }
        }
        go(&p, &v)
    }
}
