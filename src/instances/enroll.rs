//! **Enrollment tokens**: how an instance becomes trusted without an operator editing
//! `NOETL_INSTANCE_TRUSTED_IDS` and restarting the server.
//!
//! On with `NOETL_INSTANCE_TRUST=enroll`. The static allowlist still applies; enrolled ids are
//! trusted in addition to it.
//!
//! 1. An operator mints a token at `POST /api/runtime/instances/enrollments` (behind the
//!    internal-token gate): `{label, ttl_secs?, uses?}` → `{token, label, expires_ms, uses}`.
//!    The token is shown once. The server keeps only its SHA-256. At most
//!    [`MAX_OUTSTANDING_TOKENS`] unspent, unexpired tokens exist at a time.
//! 2. The new instance calls `POST /api/instances/enroll` with a signed envelope (purpose
//!    `enroll`) whose body is `{token}`. Every gate check applies except trust: the signature,
//!    audience, clock skew and nonce. So a token cannot be replayed by someone who saw the
//!    request, and it binds to the key that signed it.
//! 3. The token is spent (one use, unless minted with more), and the signer's id joins the
//!    trusted set. The instance then registers as usual.
//!
//! An operator revokes an id with `DELETE /api/runtime/instances/enrolled/{id}`. The
//! handling server stops trusting it at once, drops its registration and fails the tasks
//! waiting in its inbox. A revocation is a **tombstone** (`deleted_at`), not a delete: no
//! enrollment can write over it, so an enroll racing a revoke never restores trust. Every
//! server re-reads the enrolled set each sweep, so the others stop trusting the id within
//! one sweep; a server that cannot read the set for [`ENROLL_STALE_MS`] stops trusting
//! enrolled ids altogether (fail closed) until it can. Tombstones older than
//! [`REVOKE_GC_MS`] are collected (bounded), after which the same key may enroll again with
//! a new token.
//!
//! With `NOETL_INSTANCE_STORE=postgres`, tokens (hashes) and enrolled ids live in
//! `noetl.instance_enroll_tokens` / `noetl.instance_enrolled` and survive restarts. Spending a
//! token there is a single conditional `UPDATE … RETURNING`, so two racing redemptions of a
//! one-use token cannot both succeed. Without the store they are in memory, and a restart
//! forgets them (the instances must enroll again).
//!
//! An invalid, expired or spent token gets the same answer, so the route does not reveal
//! which tokens exist. Tokens are 256-bit random values; guessing one is not a strategy.

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::db::DbPool;

pub const DEFAULT_TTL_SECS: i64 = 60 * 60;
pub const MAX_TTL_SECS: i64 = 7 * 24 * 60 * 60;
pub const MAX_USES: i64 = 100;
pub const MAX_LABEL: usize = 128;
/// Unspent, unexpired tokens allowed at once (memory and Postgres alike).
pub const MAX_OUTSTANDING_TOKENS: i64 = 10_000;
/// How long a revocation's tombstone is kept. While it lives, the id cannot enroll again.
pub const REVOKE_GC_MS: i64 = 60 * 60 * 1000;
/// A server that has not read the enrolled set for this long stops trusting enrolled ids
/// (fail closed) until a read succeeds. Four sweeps.
pub const ENROLL_STALE_MS: i64 = 60_000;
/// Most rows one collection removes, per table.
pub const ENROLL_GC_BATCH: i64 = 500;

pub const TOO_MANY_TOKENS: &str = "too many outstanding enrollment tokens";

pub fn token_hash(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

pub fn new_token() -> String {
    use rand::RngCore;
    let mut b = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut b);
    format!("nie-{}", hex::encode(b))
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Minted {
    pub token: String,
    pub label: String,
    pub expires_ms: i64,
    pub uses: i64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Enrolled {
    pub instance_id: String,
    pub label: String,
    pub enrolled_ms: i64,
}

#[async_trait]
pub trait EnrollStore: Send + Sync {
    /// Store a token's hash. `Err(TOO_MANY_TOKENS)` at [`MAX_OUTSTANDING_TOKENS`].
    async fn save_token(
        &self,
        hash: &str,
        label: &str,
        expires_ms: i64,
        uses: i64,
        now_ms: i64,
    ) -> Result<(), String>;
    /// Spend one use. `Ok(Some(label))` when the token was valid, unexpired and unspent.
    async fn spend(&self, hash: &str, now_ms: i64) -> Result<Option<String>, String>;
    /// Record an enrollment. `Ok(false)` when a revocation's tombstone is in the way: a
    /// revoke always wins, whichever of the two reached the store first.
    async fn add(&self, e: &Enrolled) -> Result<bool, String>;
    /// Revoke: write a tombstone (even for an id with no row, so an enrollment still in
    /// flight cannot land after it). `Ok(true)` when a live enrollment was revoked.
    async fn revoke(&self, instance_id: &str, now_ms: i64) -> Result<bool, String>;
    /// Live (not revoked) enrollments.
    async fn list(&self) -> Result<Vec<Enrolled>, String>;
    /// Remove tombstones older than `tombstone_ms` and spent or expired tokens, at most
    /// `limit` rows of each. Returns how many rows went.
    async fn gc(&self, tombstone_ms: i64, now_ms: i64, limit: i64) -> Result<u64, String>;
}

/// Mint a token, store its hash, return it (the only time it is visible).
pub async fn mint(
    store: &dyn EnrollStore,
    label: &str,
    ttl_secs: Option<i64>,
    uses: Option<i64>,
    now_ms: i64,
) -> Result<Minted, String> {
    let label = label.trim();
    if label.is_empty() || label.len() > MAX_LABEL {
        return Err(format!("label must be 1..={MAX_LABEL} characters"));
    }
    let ttl = ttl_secs.unwrap_or(DEFAULT_TTL_SECS);
    if !(60..=MAX_TTL_SECS).contains(&ttl) {
        return Err(format!("ttl_secs must be 60..={MAX_TTL_SECS}"));
    }
    let uses = uses.unwrap_or(1);
    if !(1..=MAX_USES).contains(&uses) {
        return Err(format!("uses must be 1..={MAX_USES}"));
    }
    let token = new_token();
    let expires_ms = now_ms + ttl * 1000;
    store
        .save_token(&token_hash(&token), label, expires_ms, uses, now_ms)
        .await?;
    Ok(Minted {
        token,
        label: label.to_string(),
        expires_ms,
        uses,
    })
}

struct Token {
    label: String,
    expires_ms: i64,
    uses_left: i64,
}

struct MemRow {
    e: Enrolled,
    /// Set when revoked (the tombstone).
    deleted_ms: Option<i64>,
}

/// In-memory enrollment state (no store).
pub struct MemEnroll {
    tokens: Mutex<HashMap<String, Token>>,
    enrolled: Mutex<HashMap<String, MemRow>>,
    pub max_tokens: i64,
}

impl Default for MemEnroll {
    fn default() -> Self {
        MemEnroll {
            tokens: Mutex::default(),
            enrolled: Mutex::default(),
            max_tokens: MAX_OUTSTANDING_TOKENS,
        }
    }
}

impl MemEnroll {
    /// Is there a tombstone for this id? For tests.
    pub fn is_tombstoned(&self, id: &str) -> bool {
        self.enrolled
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(id)
            .is_some_and(|r| r.deleted_ms.is_some())
    }
    /// Unspent tokens held. For tests.
    pub fn token_count(&self) -> usize {
        self.tokens.lock().unwrap_or_else(|p| p.into_inner()).len()
    }
}

#[async_trait]
impl EnrollStore for MemEnroll {
    async fn save_token(
        &self,
        hash: &str,
        label: &str,
        expires_ms: i64,
        uses: i64,
        now_ms: i64,
    ) -> Result<(), String> {
        let mut t = self.tokens.lock().unwrap_or_else(|p| p.into_inner());
        t.retain(|_, v| v.expires_ms > now_ms && v.uses_left > 0);
        if t.len() as i64 >= self.max_tokens {
            return Err(TOO_MANY_TOKENS.into());
        }
        t.insert(
            hash.to_string(),
            Token {
                label: label.to_string(),
                expires_ms,
                uses_left: uses,
            },
        );
        Ok(())
    }

    async fn spend(&self, hash: &str, now_ms: i64) -> Result<Option<String>, String> {
        let mut t = self.tokens.lock().unwrap_or_else(|p| p.into_inner());
        t.retain(|_, v| v.expires_ms > now_ms && v.uses_left > 0);
        let Some(tok) = t.get_mut(hash) else {
            return Ok(None);
        };
        tok.uses_left -= 1;
        let label = tok.label.clone();
        if tok.uses_left == 0 {
            t.remove(hash);
        }
        Ok(Some(label))
    }

    async fn add(&self, e: &Enrolled) -> Result<bool, String> {
        let mut m = self.enrolled.lock().unwrap_or_else(|p| p.into_inner());
        if m.get(&e.instance_id)
            .is_some_and(|r| r.deleted_ms.is_some())
        {
            return Ok(false);
        }
        m.insert(
            e.instance_id.clone(),
            MemRow {
                e: e.clone(),
                deleted_ms: None,
            },
        );
        Ok(true)
    }

    async fn revoke(&self, instance_id: &str, now_ms: i64) -> Result<bool, String> {
        let mut m = self.enrolled.lock().unwrap_or_else(|p| p.into_inner());
        match m.get_mut(instance_id) {
            Some(r) if r.deleted_ms.is_some() => Ok(false),
            Some(r) => {
                r.deleted_ms = Some(now_ms);
                Ok(true)
            }
            None => {
                m.insert(
                    instance_id.to_string(),
                    MemRow {
                        e: Enrolled {
                            instance_id: instance_id.to_string(),
                            label: String::new(),
                            enrolled_ms: 0,
                        },
                        deleted_ms: Some(now_ms),
                    },
                );
                Ok(false)
            }
        }
    }

    async fn list(&self) -> Result<Vec<Enrolled>, String> {
        let mut v: Vec<Enrolled> = self
            .enrolled
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .filter(|r| r.deleted_ms.is_none())
            .map(|r| r.e.clone())
            .collect();
        v.sort_by_key(|e| e.enrolled_ms);
        Ok(v)
    }

    async fn gc(&self, tombstone_ms: i64, now_ms: i64, limit: i64) -> Result<u64, String> {
        let mut n = 0u64;
        {
            let mut m = self.enrolled.lock().unwrap_or_else(|p| p.into_inner());
            let old: Vec<String> = m
                .iter()
                .filter(|(_, r)| r.deleted_ms.is_some_and(|d| now_ms - d >= tombstone_ms))
                .map(|(k, _)| k.clone())
                .take(limit.max(0) as usize)
                .collect();
            for k in old {
                m.remove(&k);
                n += 1;
            }
        }
        let mut t = self.tokens.lock().unwrap_or_else(|p| p.into_inner());
        let dead: Vec<String> = t
            .iter()
            .filter(|(_, v)| v.expires_ms <= now_ms || v.uses_left <= 0)
            .map(|(k, _)| k.clone())
            .take(limit.max(0) as usize)
            .collect();
        for k in dead {
            t.remove(&k);
            n += 1;
        }
        Ok(n)
    }
}

/// Postgres enrollment state (`NOETL_INSTANCE_STORE=postgres`).
pub struct PgEnroll {
    pool: DbPool,
    pub max_tokens: i64,
}

impl PgEnroll {
    pub async fn new(pool: DbPool) -> Result<Self, String> {
        for ddl in [
            r#"CREATE TABLE IF NOT EXISTS noetl.instance_enroll_tokens (
                   token_sha256 TEXT PRIMARY KEY,
                   label        TEXT NOT NULL,
                   expires_ms   BIGINT NOT NULL,
                   uses_left    BIGINT NOT NULL,
                   created_at   TIMESTAMPTZ NOT NULL DEFAULT now())"#,
            r#"CREATE TABLE IF NOT EXISTS noetl.instance_enrolled (
                   instance_id  TEXT PRIMARY KEY,
                   label        TEXT NOT NULL,
                   enrolled_ms  BIGINT NOT NULL,
                   deleted_at   TIMESTAMPTZ,
                   updated_at   TIMESTAMPTZ NOT NULL DEFAULT now())"#,
            // Tables created by the first cut of this PR have neither column.
            "ALTER TABLE noetl.instance_enrolled ADD COLUMN IF NOT EXISTS deleted_at TIMESTAMPTZ",
            "ALTER TABLE noetl.instance_enrolled ADD COLUMN IF NOT EXISTS updated_at TIMESTAMPTZ NOT NULL DEFAULT now()",
            "CREATE INDEX IF NOT EXISTS instance_enrolled_deleted_at ON noetl.instance_enrolled (deleted_at) WHERE deleted_at IS NOT NULL",
            "CREATE INDEX IF NOT EXISTS instance_enroll_tokens_expires ON noetl.instance_enroll_tokens (expires_ms)",
        ] {
            sqlx::query(ddl)
                .execute(&pool)
                .await
                .map_err(|e| format!("prepare enrollment tables: {e}"))?;
        }
        Ok(PgEnroll {
            pool,
            max_tokens: MAX_OUTSTANDING_TOKENS,
        })
    }
}

#[async_trait]
impl EnrollStore for PgEnroll {
    async fn save_token(
        &self,
        hash: &str,
        label: &str,
        expires_ms: i64,
        uses: i64,
        now_ms: i64,
    ) -> Result<(), String> {
        // The count and the insert are one statement. Two concurrent mints can both pass
        // the count, so the cap can be overshot by the number of racing mints; it bounds
        // the table, it is not an exact quota.
        let r = sqlx::query(
            r#"INSERT INTO noetl.instance_enroll_tokens (token_sha256, label, expires_ms, uses_left)
               SELECT $1, $2, $3, $4
                WHERE (SELECT count(*) FROM noetl.instance_enroll_tokens
                        WHERE uses_left > 0 AND expires_ms > $5) < $6"#,
        )
        .bind(hash)
        .bind(label)
        .bind(expires_ms)
        .bind(uses)
        .bind(now_ms)
        .bind(self.max_tokens)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        if r.rows_affected() == 0 {
            return Err(TOO_MANY_TOKENS.into());
        }
        Ok(())
    }

    async fn spend(&self, hash: &str, now_ms: i64) -> Result<Option<String>, String> {
        let row: Option<(String,)> = sqlx::query_as(
            r#"UPDATE noetl.instance_enroll_tokens
                  SET uses_left = uses_left - 1
                WHERE token_sha256 = $1 AND uses_left > 0 AND expires_ms > $2
            RETURNING label"#,
        )
        .bind(hash)
        .bind(now_ms)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        // Spent and expired tokens are removed by `gc` on the sweep (bounded).
        Ok(row.map(|(l,)| l))
    }

    async fn add(&self, e: &Enrolled) -> Result<bool, String> {
        // The conflict update re-checks the newest row version under its lock, so a
        // tombstone committed by a concurrent revoke is seen and the enrollment is refused.
        let r = sqlx::query(
            r#"INSERT INTO noetl.instance_enrolled (instance_id, label, enrolled_ms, updated_at)
               VALUES ($1, $2, $3, now())
               ON CONFLICT (instance_id) DO UPDATE
                  SET label = EXCLUDED.label, enrolled_ms = EXCLUDED.enrolled_ms, updated_at = now()
                WHERE noetl.instance_enrolled.deleted_at IS NULL"#,
        )
        .bind(&e.instance_id)
        .bind(&e.label)
        .bind(e.enrolled_ms)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(r.rows_affected() > 0)
    }

    async fn revoke(&self, instance_id: &str, _now_ms: i64) -> Result<bool, String> {
        // `xmax = 0` on the returned row: it was inserted (a bare tombstone, nothing was
        // enrolled). No row: it was already revoked.
        let row: Option<(bool,)> = sqlx::query_as(
            r#"INSERT INTO noetl.instance_enrolled (instance_id, label, enrolled_ms, deleted_at, updated_at)
               VALUES ($1, '', 0, now(), now())
               ON CONFLICT (instance_id) DO UPDATE SET deleted_at = now(), updated_at = now()
                WHERE noetl.instance_enrolled.deleted_at IS NULL
            RETURNING (xmax = 0)"#,
        )
        .bind(instance_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(matches!(row, Some((false,))))
    }

    async fn list(&self) -> Result<Vec<Enrolled>, String> {
        let rows: Vec<(String, String, i64)> = sqlx::query_as(
            "SELECT instance_id, label, enrolled_ms FROM noetl.instance_enrolled WHERE deleted_at IS NULL ORDER BY enrolled_ms",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(rows
            .into_iter()
            .map(|(instance_id, label, enrolled_ms)| Enrolled {
                instance_id,
                label,
                enrolled_ms,
            })
            .collect())
    }

    async fn gc(&self, tombstone_ms: i64, now_ms: i64, limit: i64) -> Result<u64, String> {
        let a = sqlx::query(
            r#"DELETE FROM noetl.instance_enrolled WHERE instance_id IN (
                 SELECT instance_id FROM noetl.instance_enrolled
                  WHERE deleted_at IS NOT NULL AND deleted_at < now() - $1 * interval '1 millisecond'
                  LIMIT $2)"#,
        )
        .bind(tombstone_ms as f64)
        .bind(limit)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        let b = sqlx::query(
            r#"DELETE FROM noetl.instance_enroll_tokens WHERE token_sha256 IN (
                 SELECT token_sha256 FROM noetl.instance_enroll_tokens
                  WHERE uses_left <= 0 OR expires_ms <= $1
                  LIMIT $2)"#,
        )
        .bind(now_ms)
        .bind(limit)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(a.rows_affected() + b.rows_affected())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_token_is_single_use_expires_and_is_stored_hashed() {
        let s = MemEnroll::default();
        let m = mint(&s, "edge-1", Some(60), None, 0).await.unwrap();
        assert!(m.token.starts_with("nie-") && m.token.len() == 68);
        assert!(
            s.tokens.lock().unwrap().keys().all(|k| k != &m.token),
            "only the hash is kept"
        );
        assert_eq!(
            s.spend(&token_hash(&m.token), 1).await.unwrap().as_deref(),
            Some("edge-1")
        );
        assert_eq!(
            s.spend(&token_hash(&m.token), 2).await.unwrap(),
            None,
            "spent"
        );
        let m2 = mint(&s, "edge-2", Some(60), Some(2), 0).await.unwrap();
        assert!(s.spend(&token_hash(&m2.token), 1).await.unwrap().is_some());
        assert_eq!(
            s.spend(&token_hash(&m2.token), 60_000).await.unwrap(),
            None,
            "expired"
        );
        assert_eq!(s.spend(&token_hash("nie-nope"), 1).await.unwrap(), None);
    }

    #[tokio::test]
    async fn mint_bounds() {
        let s = MemEnroll::default();
        assert!(mint(&s, "", None, None, 0).await.is_err());
        assert!(mint(&s, "x", Some(10), None, 0).await.is_err());
        assert!(mint(&s, "x", Some(MAX_TTL_SECS + 1), None, 0)
            .await
            .is_err());
        assert!(mint(&s, "x", None, Some(0), 0).await.is_err());
        assert!(mint(&s, "x", None, Some(MAX_USES + 1), 0).await.is_err());
    }

    #[tokio::test]
    async fn a_revocation_is_a_tombstone_no_enrollment_writes_over() {
        let s = MemEnroll::default();
        let e = |id: &str| Enrolled {
            instance_id: id.into(),
            label: "l".into(),
            enrolled_ms: 1,
        };
        assert!(s.add(&e("a")).await.unwrap());
        assert!(s.revoke("a", 10).await.unwrap(), "a live row was revoked");
        assert!(!s.revoke("a", 11).await.unwrap(), "already revoked");
        assert!(!s.add(&e("a")).await.unwrap(), "the tombstone wins");
        assert!(s.list().await.unwrap().is_empty());
        // A bare tombstone: an enrollment still in flight lands after the revoke.
        assert!(!s.revoke("b", 10).await.unwrap());
        assert!(!s.add(&e("b")).await.unwrap());
        // Collected after the window; then the key may enroll again.
        assert_eq!(s.gc(100, 50, 10).await.unwrap(), 0);
        assert_eq!(s.gc(100, 111, 1).await.unwrap(), 1, "bounded");
        assert_eq!(s.gc(100, 111, 10).await.unwrap(), 1);
        assert!(s.add(&e("a")).await.unwrap());
    }

    #[tokio::test]
    async fn outstanding_tokens_are_capped_and_spent_ones_collected() {
        let s = MemEnroll {
            max_tokens: 2,
            ..Default::default()
        };
        let a = mint(&s, "a", Some(60), None, 0).await.unwrap();
        mint(&s, "b", Some(60), None, 0).await.unwrap();
        assert_eq!(
            mint(&s, "c", Some(60), None, 0).await.unwrap_err(),
            TOO_MANY_TOKENS
        );
        s.spend(&token_hash(&a.token), 1).await.unwrap();
        mint(&s, "c", Some(60), None, 1).await.unwrap();
        // All expire; minting works again, and gc drops the dead ones.
        mint(&s, "d", Some(60), None, 61_000).await.unwrap();
        assert_eq!(s.token_count(), 1);
        mint(&s, "e", Some(60), None, 61_000).await.unwrap();
        assert_eq!(s.gc(0, 200_000, 500).await.unwrap(), 2);
    }
}
