//! **Durable inbox**: the task board written through to Postgres (`noetl.instance_tasks`).
//!
//! On with `NOETL_INSTANCE_STORE=postgres` (strict); unset, the board stays in memory and
//! nothing here runs. The board stays the working set (claims, long-poll wake-ups, limits all
//! work on it). This module only makes it survive a restart:
//!
//! - every change is upserted as one row per task: the whole task as JSONB plus a `rev`
//!   counter. An upsert never replaces a row with a higher `rev`, so two writes that race
//!   out of order cannot roll a task back;
//! - a submit is written first as a **pending** row (`pending = true`) and rewritten as
//!   accepted (`pending = false`) once its first write is durable; only then is it
//!   acknowledged and claimable. No process restores or adopts a pending row, so a submit
//!   that was refused (or whose process died) can never run anywhere; pending rows never
//!   accepted are collected after [`PENDING_GC_MS`];
//! - a refused submit and a pruned task are retired with a **tombstone** (`deleted_at`),
//!   not a bare delete: other processes drop the task when they reconcile, and no upsert
//!   ever writes over a tombstone. Tombstones are collected after [`TOMBSTONE_GC_MS`], at
//!   most [`GC_BATCH`] rows per sweep;
//! - at start the rows are read back and the board rebuilt ([`super::tasks::Board::restore`]):
//!   queued tasks stay queued, a claimed task keeps its claim (the target's result still
//!   lands, and a lapsed lease redelivers as before), finished tasks stay readable until
//!   pruned.
//!
//! A submit is acknowledged only after its accepted row is written, and its task is held
//! back from claims until then; if a write fails the task is dropped (never having been
//! claimable), tombstoned in case the write landed anyway, and the submitter gets 503
//! (retryable). If the accepting write's outcome is unknown it is retried (idempotent, by
//! `rev`) before giving up. Writes are serialised, so "written" means stored, not merely taken by a
//! write still in flight. Any other change whose write fails is
//! retried with the next write, and counted (`noetl_instance_total{outcome="store_failed"}`).
//!
//! **One active writer.** The table is meant for one control-plane process at a time. Every
//! sweep ([`super::SWEEP_EVERY`]) each process reconciles: it adopts rows it has not seen
//! and refreshes rows another process advanced (`InstanceState::reconcile`), so during a
//! rolling replacement tasks the old pod accepts after the new pod restored still reach the
//! new pod. While two processes overlap, both may hand out the same queued task (each has
//! it in memory), so a task can run twice in that window: the same at-least-once contract
//! as a lapsed lease. Several replicas serving one table permanently would do that all the
//! time, so run one replica (or drain the old pod before the new one serves) with this on.
//! A refused submit never runs on another process: its row was pending until accepted,
//! and its tombstone outranks any copy.
//!
//! Callback tokens are never written: a callback still due across a restart is not sent, and
//! the submitter falls back to polling the task, which is the documented contract anyway.
//! The table is created idempotently at start-up, like the server's other `noetl.*` tables.

use async_trait::async_trait;

use super::tasks::{Changes, Stored};
use crate::db::DbPool;

/// `memory` (default) or `postgres`. Strict.
pub const STORE_ENV: &str = "NOETL_INSTANCE_STORE";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreMode {
    Memory,
    Postgres,
}

/// Read [`STORE_ENV`]. Unset, empty or `memory` keeps the in-memory board (the default);
/// `postgres` asks for the durable inbox. Anything else is an error rather than a silent
/// fall-back to memory: a typo must not quietly turn durability off. If `postgres` is asked
/// for and the store then cannot be opened or read, the server refuses to start
/// (`instances::routes`), for the same reason.
pub fn store_mode(v: Option<&str>) -> Result<StoreMode, String> {
    match v.map(str::trim) {
        None | Some("") | Some("memory") => Ok(StoreMode::Memory),
        Some("postgres") => Ok(StoreMode::Postgres),
        Some(other) => Err(format!(
            "{STORE_ENV}=`{other}` is not `memory` or `postgres`"
        )),
    }
}

/// How far back past the last read a reconcile looks again. `updated_at` is the writing
/// transaction's start time, so a write that commits after our read can carry an earlier
/// stamp; re-reading this window (idempotent: rows are merged by `rev`) catches it.
pub const RECONCILE_OVERLAP_MS: i64 = 60_000;
/// A pending row (a submit never accepted: its process crashed or refused it) older than
/// this is collected. Far above the longest a submit can take (a few store timeouts).
pub const PENDING_GC_MS: i64 = 10 * 60 * 1000;
/// A tombstone older than this is collected. It must outlive every other process's next
/// reconcile (every sweep, re-reading [`RECONCILE_OVERLAP_MS`]), with a wide margin.
pub const TOMBSTONE_GC_MS: i64 = 60 * 60 * 1000;
/// At most this many rows are collected per sweep, so a backlog never makes one sweep long.
pub const GC_BATCH: i64 = 500;

/// What a [`TaskStore::load_since`] read returns.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Loaded {
    /// Accepted, live rows (no pending row, no tombstone).
    pub rows: Vec<Stored>,
    /// Tombstoned ids: refused or retired tasks every process must drop.
    pub deleted: Vec<String>,
    /// The store's clock (ms) taken before the read, for the next call; 0 when the store
    /// has no clock (then every call reads everything).
    pub now_ms: i64,
}

#[async_trait]
pub trait TaskStore: Send + Sync {
    /// Upsert changed tasks (never over a higher `rev`, never over a tombstone) and write
    /// tombstones for removed ids.
    async fn write(&self, changes: &Changes) -> Result<(), String>;
    /// Accepted, live rows: what a restart rebuilds the board from.
    async fn load(&self) -> Result<Vec<Stored>, String>;
    /// Accepted rows and tombstones updated at or after `since_ms` (minus
    /// [`RECONCILE_OVERLAP_MS`]); everything when `None`. Pending rows are never returned.
    async fn load_since(&self, since_ms: Option<i64>) -> Result<Loaded, String>;
    /// Delete tombstones older than `tombstone_ms` and pending rows older than `pending_ms`,
    /// at most `limit` rows. Returns how many went.
    async fn gc(&self, pending_ms: i64, tombstone_ms: i64, limit: i64) -> Result<u64, String>;
}

/// Decode stored records. A record that does not decode is not dropped silently: each one
/// is logged with its task id and counted (`noetl_instance_total{outcome="store_unreadable"}`),
/// and its id is returned. The row is left in the table untouched, for an operator.
pub fn decode_rows(rows: Vec<(String, serde_json::Value)>) -> (Vec<Stored>, Vec<String>) {
    let mut out = Vec::with_capacity(rows.len());
    let mut bad = Vec::new();
    for (id, v) in rows {
        match serde_json::from_value::<Stored>(v) {
            Ok(s) => out.push(s),
            Err(e) => {
                crate::metrics::record_instance("store_unreadable");
                tracing::error!(task_id = %id, error = %e, "noetl.instance_tasks row does not decode; it is not on the board (left in the table)");
                bad.push(id);
            }
        }
    }
    if !bad.is_empty() {
        tracing::error!(
            unreadable = bad.len(),
            "noetl.instance_tasks: rows skipped as unreadable"
        );
    }
    (out, bad)
}

pub struct PgTaskStore {
    pool: DbPool,
}

impl PgTaskStore {
    pub async fn new(pool: DbPool) -> Result<Self, String> {
        for (what, sql) in [
            (
                "create noetl.instance_tasks",
                r#"
                CREATE TABLE IF NOT EXISTS noetl.instance_tasks (
                    task_id    TEXT PRIMARY KEY,
                    target     TEXT NOT NULL,
                    state      TEXT NOT NULL,
                    rev        BIGINT NOT NULL,
                    pending    BOOLEAN NOT NULL DEFAULT false,
                    deleted_at TIMESTAMPTZ,
                    record     JSONB NOT NULL,
                    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
                )
                "#,
            ),
            // A database that ran an earlier revision of this branch: bring it up to date.
            (
                "add noetl.instance_tasks.pending",
                "ALTER TABLE noetl.instance_tasks ADD COLUMN IF NOT EXISTS pending BOOLEAN NOT NULL DEFAULT false",
            ),
            (
                "add noetl.instance_tasks.deleted_at",
                "ALTER TABLE noetl.instance_tasks ADD COLUMN IF NOT EXISTS deleted_at TIMESTAMPTZ",
            ),
            // Reconcile and GC read by `updated_at`; nothing reads by (target, state).
            (
                "index noetl.instance_tasks",
                "CREATE INDEX IF NOT EXISTS instance_tasks_updated_at ON noetl.instance_tasks (updated_at)",
            ),
            (
                "drop the unused (target, state) index",
                "DROP INDEX IF EXISTS noetl.instance_tasks_target_state",
            ),
        ] {
            sqlx::query(sql)
                .execute(&pool)
                .await
                .map_err(|e| format!("{what}: {e}"))?;
        }
        Ok(PgTaskStore { pool })
    }
}

fn state_name(s: &Stored) -> String {
    serde_json::to_value(s.state)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

#[async_trait]
impl TaskStore for PgTaskStore {
    async fn write(&self, changes: &Changes) -> Result<(), String> {
        if changes.is_empty() {
            return Ok(());
        }
        let mut tx = self.pool.begin().await.map_err(|e| e.to_string())?;
        for s in &changes.upserts {
            let record = serde_json::to_value(s).map_err(|e| e.to_string())?;
            // Never over a higher `rev` (two writes racing out of order cannot roll a task
            // back) and never over a tombstone (a refused or retired task stays retired,
            // whichever process still has it in memory).
            sqlx::query(
                r#"
                INSERT INTO noetl.instance_tasks
                       (task_id, target, state, rev, pending, record, updated_at)
                VALUES ($1, $2, $3, $4, $5, $6, now())
                ON CONFLICT (task_id) DO UPDATE
                   SET target = EXCLUDED.target, state = EXCLUDED.state, rev = EXCLUDED.rev,
                       pending = EXCLUDED.pending, record = EXCLUDED.record, updated_at = now()
                 WHERE noetl.instance_tasks.rev < EXCLUDED.rev
                   AND noetl.instance_tasks.deleted_at IS NULL
                "#,
            )
            .bind(&s.task_id)
            .bind(&s.to)
            .bind(state_name(s))
            .bind(s.rev as i64)
            .bind(s.pending)
            .bind(record)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        }
        if !changes.removed.is_empty() {
            // A tombstone, inserted even when there is no row yet: a submit write that
            // lands late (after its refusal) then hits the tombstone instead of creating a
            // row. Collected after `TOMBSTONE_GC_MS`.
            sqlx::query(
                r#"
                INSERT INTO noetl.instance_tasks
                       (task_id, target, state, rev, pending, deleted_at, record, updated_at)
                SELECT id, '', 'deleted', 0, false, now(), '{}'::jsonb, now()
                  FROM unnest($1::text[]) AS id
                ON CONFLICT (task_id) DO UPDATE
                   SET deleted_at = now(), state = 'deleted', updated_at = now()
                 WHERE noetl.instance_tasks.deleted_at IS NULL
                "#,
            )
            .bind(&changes.removed)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        }
        tx.commit().await.map_err(|e| e.to_string())
    }

    async fn load(&self) -> Result<Vec<Stored>, String> {
        let rows: Vec<(String, serde_json::Value)> = sqlx::query_as(
            "SELECT task_id, record FROM noetl.instance_tasks WHERE NOT pending AND deleted_at IS NULL",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(decode_rows(rows).0)
    }

    async fn load_since(&self, since_ms: Option<i64>) -> Result<Loaded, String> {
        let (now_ms,): (i64,) =
            sqlx::query_as("SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint")
                .fetch_one(&self.pool)
                .await
                .map_err(|e| e.to_string())?;
        let rows: Vec<(String, serde_json::Value, bool, bool)> = sqlx::query_as(
            r#"
            SELECT task_id, record, pending, deleted_at IS NOT NULL
              FROM noetl.instance_tasks
             WHERE $1::bigint IS NULL
                OR updated_at >= to_timestamp(($1::bigint - $2::bigint) / 1000.0)
            "#,
        )
        .bind(since_ms)
        .bind(RECONCILE_OVERLAP_MS)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        let mut live = Vec::new();
        let mut deleted = Vec::new();
        for (id, record, pending, gone) in rows {
            if gone {
                deleted.push(id);
            } else if !pending {
                live.push((id, record));
            }
        }
        Ok(Loaded {
            rows: decode_rows(live).0,
            deleted,
            now_ms,
        })
    }

    async fn gc(&self, pending_ms: i64, tombstone_ms: i64, limit: i64) -> Result<u64, String> {
        let r = sqlx::query(
            r#"
            DELETE FROM noetl.instance_tasks
             WHERE task_id IN (
                   SELECT task_id FROM noetl.instance_tasks
                    WHERE (deleted_at IS NOT NULL
                           AND updated_at < now() - $2::bigint * interval '1 millisecond')
                       OR (pending AND deleted_at IS NULL
                           AND updated_at < now() - $1::bigint * interval '1 millisecond')
                    LIMIT $3)
            "#,
        )
        .bind(pending_ms)
        .bind(tombstone_ms)
        .bind(limit)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(r.rows_affected())
    }
}

/// One [`MemStore`] row: the task, its tombstone time and its last write time (ms).
#[derive(Debug, Clone)]
pub struct MemRow {
    pub stored: Stored,
    pub deleted_ms: Option<i64>,
    pub updated_ms: i64,
}

/// An in-process store for tests: the same contract (rev guard, pending rows, tombstones,
/// GC) as Postgres.
#[derive(Default)]
pub struct MemStore {
    pub rows: std::sync::Mutex<std::collections::HashMap<String, MemRow>>,
    pub fail: std::sync::atomic::AtomicBool,
    /// The store's clock for `updated_ms` and GC; 0 = the real clock.
    pub clock_ms: std::sync::atomic::AtomicI64,
}

impl MemStore {
    fn now(&self) -> i64 {
        match self.clock_ms.load(std::sync::atomic::Ordering::SeqCst) {
            0 => super::now_ms(),
            t => t,
        }
    }

    /// The raw row, tombstones and pending rows included. For tests.
    pub fn row(&self, task_id: &str) -> Option<MemRow> {
        self.rows
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(task_id)
            .cloned()
    }
}

#[async_trait]
impl TaskStore for MemStore {
    async fn write(&self, changes: &Changes) -> Result<(), String> {
        if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("injected store failure".into());
        }
        let now = self.now();
        let mut rows = self.rows.lock().unwrap_or_else(|p| p.into_inner());
        for s in &changes.upserts {
            match rows.get(&s.task_id) {
                Some(old) if old.deleted_ms.is_some() || old.stored.rev >= s.rev => {}
                _ => {
                    rows.insert(
                        s.task_id.clone(),
                        MemRow {
                            stored: s.clone(),
                            deleted_ms: None,
                            updated_ms: now,
                        },
                    );
                }
            }
        }
        for id in &changes.removed {
            match rows.get_mut(id) {
                Some(r) if r.deleted_ms.is_some() => {}
                Some(r) => {
                    r.deleted_ms = Some(now);
                    r.updated_ms = now;
                }
                None => {
                    // A bare tombstone, like the Postgres one.
                    let mut stub = serde_json::from_value::<Stored>(serde_json::json!({
                        "task_id": id, "from": "", "to": "",
                        "playbook": {"path": ""}, "payload": null, "state": "expired",
                        "created_ms": 0, "deadline_ms": 0, "attempts": 0, "claim_id": null,
                        "lease_until_ms": 0, "result": null, "error": null, "ended_ms": null,
                        "rev": 0
                    }))
                    .map_err(|e| e.to_string())?;
                    stub.pending = false;
                    rows.insert(
                        id.clone(),
                        MemRow {
                            stored: stub,
                            deleted_ms: Some(now),
                            updated_ms: now,
                        },
                    );
                }
            }
        }
        Ok(())
    }

    async fn load(&self) -> Result<Vec<Stored>, String> {
        Ok(self.load_since(None).await?.rows)
    }

    async fn load_since(&self, _since_ms: Option<i64>) -> Result<Loaded, String> {
        let rows = self.rows.lock().unwrap_or_else(|p| p.into_inner());
        let mut out = Loaded::default();
        for r in rows.values() {
            if r.deleted_ms.is_some() {
                out.deleted.push(r.stored.task_id.clone());
            } else if !r.stored.pending {
                out.rows.push(r.stored.clone());
            }
        }
        Ok(out)
    }

    async fn gc(&self, pending_ms: i64, tombstone_ms: i64, limit: i64) -> Result<u64, String> {
        let now = self.now();
        let mut rows = self.rows.lock().unwrap_or_else(|p| p.into_inner());
        let doomed: Vec<String> = rows
            .values()
            .filter(|r| match r.deleted_ms {
                Some(_) => now - r.updated_ms > tombstone_ms,
                None => r.stored.pending && now - r.updated_ms > pending_ms,
            })
            .map(|r| r.stored.task_id.clone())
            .take(limit.max(0) as usize)
            .collect();
        for id in &doomed {
            rows.remove(id);
        }
        Ok(doomed.len() as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unreadable_rows_are_reported_by_id_not_dropped_silently() {
        let good = Stored {
            task_id: "rt-good".into(),
            from: "a".into(),
            to: "b".into(),
            playbook: super::super::tasks::PlaybookRef {
                path: "edge/x".into(),
                sha256: None,
            },
            payload: serde_json::json!({}),
            state: super::super::tasks::State::Queued,
            created_ms: 0,
            deadline_ms: 1,
            attempts: 0,
            claim_id: None,
            lease_until_ms: 0,
            result: None,
            error: None,
            ended_ms: None,
            rev: 1,
            pending: false,
        };
        let before = crate::metrics::instance_total()
            .with_label_values(&["store_unreadable"])
            .get();
        let (ok, bad) = decode_rows(vec![
            ("rt-good".into(), serde_json::to_value(&good).unwrap()),
            (
                "rt-bad".into(),
                serde_json::json!({"task_id": "rt-bad", "state": "??"}),
            ),
        ]);
        assert_eq!(ok, vec![good]);
        assert_eq!(bad, vec!["rt-bad".to_string()]);
        let after = crate::metrics::instance_total()
            .with_label_values(&["store_unreadable"])
            .get();
        assert!(after > before, "counted");
    }

    #[test]
    fn store_mode_is_strict_and_defaults_to_memory_only_when_unset() {
        assert_eq!(store_mode(None), Ok(StoreMode::Memory));
        assert_eq!(store_mode(Some("")), Ok(StoreMode::Memory));
        assert_eq!(store_mode(Some("memory")), Ok(StoreMode::Memory));
        assert_eq!(store_mode(Some("postgres")), Ok(StoreMode::Postgres));
        assert!(store_mode(Some("Postgres")).is_err());
        assert!(store_mode(Some("postgress")).is_err());
        assert!(store_mode(Some("pg")).is_err());
    }
}
