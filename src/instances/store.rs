//! **Durable inbox**: the task board written through to Postgres (`noetl.instance_tasks`).
//!
//! On with `NOETL_INSTANCE_STORE=postgres` (strict); unset, the board stays in memory and
//! nothing here runs. The board stays the working set (claims, long-poll wake-ups, limits all
//! work on it). This module only makes it survive a restart:
//!
//! - every change is upserted as one row per task: the whole task as JSONB plus a `rev`
//!   counter. An upsert never replaces a row with a higher `rev`, so two writes that race
//!   out of order cannot roll a task back;
//! - a pruned task's row is deleted;
//! - at start the rows are read back and the board rebuilt ([`super::tasks::Board::restore`]):
//!   queued tasks stay queued, a claimed task keeps its claim (the target's result still
//!   lands, and a lapsed lease redelivers as before), finished tasks stay readable until
//!   pruned.
//!
//! A submit is acknowledged only after its row is written, and its task is held back from
//! claims until then; if the write fails the task is dropped (never having been claimable),
//! its row is deleted in case the write landed anyway, and the submitter gets 503
//! (retryable). Writes are serialised, so "written" means stored, not merely taken by a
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

#[async_trait]
pub trait TaskStore: Send + Sync {
    async fn write(&self, changes: &Changes) -> Result<(), String>;
    async fn load(&self) -> Result<Vec<Stored>, String>;
    /// Rows updated at or after `since_ms` (minus [`RECONCILE_OVERLAP_MS`]); all rows when
    /// `None`. Also returns the store's clock (ms) taken before the read, for the next call;
    /// 0 when the store has no clock (then every call reads everything).
    async fn load_since(&self, since_ms: Option<i64>) -> Result<(Vec<Stored>, i64), String> {
        let _ = since_ms;
        Ok((self.load().await?, 0))
    }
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
    (out, bad)
}

pub struct PgTaskStore {
    pool: DbPool,
}

impl PgTaskStore {
    pub async fn new(pool: DbPool) -> Result<Self, String> {
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS noetl.instance_tasks (
                task_id    TEXT PRIMARY KEY,
                target     TEXT NOT NULL,
                state      TEXT NOT NULL,
                rev        BIGINT NOT NULL,
                record     JSONB NOT NULL,
                updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
            )
            "#,
        )
        .execute(&pool)
        .await
        .map_err(|e| format!("create noetl.instance_tasks: {e}"))?;
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS instance_tasks_target_state ON noetl.instance_tasks (target, state)",
        )
        .execute(&pool)
        .await
        .map_err(|e| format!("index noetl.instance_tasks: {e}"))?;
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
            sqlx::query(
                r#"
                INSERT INTO noetl.instance_tasks (task_id, target, state, rev, record, updated_at)
                VALUES ($1, $2, $3, $4, $5, now())
                ON CONFLICT (task_id) DO UPDATE
                   SET target = EXCLUDED.target, state = EXCLUDED.state, rev = EXCLUDED.rev,
                       record = EXCLUDED.record, updated_at = now()
                 WHERE noetl.instance_tasks.rev < EXCLUDED.rev
                "#,
            )
            // A delete can lose to an older upsert: a slow flush carrying a task's last
            // upsert may commit after another flush deleted the pruned row, and this INSERT
            // puts it back. Harmless: the task has ended, restore keeps it readable, and the
            // next prune deletes it again. Flushes are serialised in-process, so this needs
            // two control planes writing the same table.
            .bind(&s.task_id)
            .bind(&s.to)
            .bind(state_name(s))
            .bind(s.rev as i64)
            .bind(record)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        }
        if !changes.removed.is_empty() {
            sqlx::query("DELETE FROM noetl.instance_tasks WHERE task_id = ANY($1)")
                .bind(&changes.removed)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
        }
        tx.commit().await.map_err(|e| e.to_string())
    }

    async fn load(&self) -> Result<Vec<Stored>, String> {
        Ok(self.load_since(None).await?.0)
    }

    async fn load_since(&self, since_ms: Option<i64>) -> Result<(Vec<Stored>, i64), String> {
        let (now_ms,): (i64,) =
            sqlx::query_as("SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint")
                .fetch_one(&self.pool)
                .await
                .map_err(|e| e.to_string())?;
        let rows: Vec<(String, serde_json::Value)> = sqlx::query_as(
            r#"
            SELECT task_id, record FROM noetl.instance_tasks
             WHERE $1::bigint IS NULL
                OR updated_at >= to_timestamp(($1::bigint - $2::bigint) / 1000.0)
            "#,
        )
        .bind(since_ms)
        .bind(RECONCILE_OVERLAP_MS)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        let (out, bad) = decode_rows(rows);
        if !bad.is_empty() {
            tracing::error!(
                unreadable = bad.len(),
                "noetl.instance_tasks: rows skipped as unreadable"
            );
        }
        Ok((out, now_ms))
    }
}

/// An in-process store for tests: the same contract (rev guard, deletes) as Postgres.
#[derive(Default)]
pub struct MemStore {
    pub rows: std::sync::Mutex<std::collections::HashMap<String, Stored>>,
    pub fail: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl TaskStore for MemStore {
    async fn write(&self, changes: &Changes) -> Result<(), String> {
        if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("injected store failure".into());
        }
        let mut rows = self.rows.lock().unwrap_or_else(|p| p.into_inner());
        for s in &changes.upserts {
            match rows.get(&s.task_id) {
                Some(old) if old.rev >= s.rev => {}
                _ => {
                    rows.insert(s.task_id.clone(), s.clone());
                }
            }
        }
        for id in &changes.removed {
            rows.remove(id);
        }
        Ok(())
    }

    async fn load(&self) -> Result<Vec<Stored>, String> {
        Ok(self
            .rows
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .cloned()
            .collect())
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
