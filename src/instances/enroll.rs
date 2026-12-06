//! **Enrollment tokens**: how an instance becomes trusted without an operator editing
//! `NOETL_INSTANCE_TRUSTED_IDS` and restarting the server.
//!
//! On with `NOETL_INSTANCE_TRUST=enroll`. The static allowlist still applies; enrolled ids are
//! trusted in addition to it.
//!
//! 1. An operator mints a token at `POST /api/runtime/instances/enrollments` (behind the
//!    internal-token gate): `{label, ttl_secs?, uses?}` → `{token, label, expires_ms, uses}`.
//!    The token is shown once. The server keeps only its SHA-256 and when it was issued.
//!    At most [`MAX_OUTSTANDING_TOKENS`] token rows exist at a time (dead ones are cleared
//!    before counting; in Postgres the check and the insert hold an advisory lock, so the
//!    bound is exact across servers).
//! 2. The new instance calls `POST /api/instances/enroll` with a signed envelope (purpose
//!    `enroll`) whose body is `{token}`. Every gate check applies except trust: the signature,
//!    audience, clock skew and nonce. So a token cannot be replayed by someone who saw the
//!    request, and it binds to the key that signed it.
//! 3. The token is spent (one use, unless minted with more), and the signer's id joins the
//!    trusted set. The instance then registers as usual.
//!
//! An operator revokes an id with `DELETE /api/runtime/instances/enrolled/{id}`. The
//! handling server stops trusting it at once, drops its registration and fails the tasks
//! waiting in its inbox. A revocation is a **tombstone** (`deleted_at`), not a delete.
//! Every server re-reads the enrolled set each sweep, so the others stop trusting the id
//! nominally within one sweep (15 s), and they too drop its registration and fail its tasks.
//! The hard ceiling is [`ENROLL_STALE_MS`] (60 s): a server that has not re-read the set
//! within that long stops trusting enrolled ids altogether (fail closed) until it can.
//!
//! # How fast a revocation takes effect
//!
//! Revocation is eventually consistent across servers, with these bounds:
//!
//! - **The server that handled the `DELETE`**: immediately. The id's trust goes before the
//!   store is even asked, its registration is dropped and its waiting tasks fail; an inbox
//!   long poll already in progress re-checks trust before every claim, so it returns 403
//!   rather than a task.
//! - **Every other server**: nominally within one sweep (`SWEEP_EVERY`, 15 s), when it
//!   re-reads the set and finds the tombstone. That is not a guarantee: the re-read runs
//!   late in a sequential sweep whose earlier steps (callbacks, timed store operations) can
//!   delay it. The **hard ceiling is [`ENROLL_STALE_MS`] (60 s)**, the fail-closed
//!   stale-trust expiry: a server that has not re-read the set within it stops trusting
//!   enrolled ids, so no server trusts a revoked id for longer than that.
//! - **A server that cannot read the set**: it stops trusting *all* enrolled ids once its
//!   last good read is older than [`ENROLL_STALE_MS`] (60 s), and stays closed until a read
//!   succeeds. The static allowlist is unaffected.
//! - **The tombstone write failed** (the `DELETE` answered 503): the handling server still
//!   distrusts the id, and retries the write every sweep. **Until it lands, other servers
//!   keep trusting the id.** Each failed retry counts
//!   `noetl_instance_total{outcome="revoke_retry_failed"}` (alert on its rate), and a revoke
//!   still failing after `REVOKE_RETRY_ALERT_AFTER` (4) sweeps in a row logs one ERROR.
//! - **Revoke, then re-enroll, between two sweeps**: an operator who revokes an id and
//!   mints it a new token which it redeems before another server's next sweep leaves that
//!   server seeing no gap, so a task it adopted for the id in that window is not failed.
//!   This needs a token minted after the revoke, i.e. the operator's own decision.
//!
//! If hard, immediate revocation everywhere is required, this design is not it: that needs
//! cross-server invalidation (or a versioned enrollment generation checked on every request).
//!
//! # Operator routes
//!
//! Mint, list and revoke require `NOETL_INTERNAL_API_TOKEN` as a bearer in the handlers
//! themselves, whatever the internal auth gate's mode, and the server refuses to start with
//! `enroll` unless `NOETL_INTERNAL_AUTH_MODE=enforce` and that token are both set.
//!
//! **A revocation beats every token minted before it.** Each token carries the time it was
//! issued, and an enrollment may write over a tombstone only with a token issued strictly
//! after the revocation (see [`EnrollStore::add`]). Spending the use and that check are one
//! atomic step ([`EnrollStore::redeem`]), so GC cannot collect the tombstone in between. So an enroll racing a revoke never
//! restores trust, and neither does a multi-use token handed out earlier: to let the key
//! back in, the operator mints a new token after revoking. A second revoke moves the
//! tombstone forward, so it also beats the tokens minted between the two. A tombstone is
//! collected (bounded) only when it is older than [`REVOKE_GC_MS`] (longer than any token
//! lives) **and** no token row issued at or before it is left unspent. The second rule needs
//! no clock (token expiry runs on the app servers' clock, tombstones on the database's), so
//! no clock difference can let an older token outlive its tombstone.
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
use std::time::Duration;

use async_trait::async_trait;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::db::DbPool;

pub const DEFAULT_TTL_SECS: i64 = 60 * 60;
pub const MAX_TTL_SECS: i64 = 7 * 24 * 60 * 60;
pub const MAX_USES: i64 = 100;
pub const MAX_LABEL: usize = 128;
/// Token rows allowed at once, counted after dead (spent or expired) ones are cleared
/// (memory and Postgres alike).
pub const MAX_OUTSTANDING_TOKENS: i64 = 10_000;
/// How long a revocation's tombstone is kept at least: the longest a token lives, plus an
/// hour of slack. GC also keeps it while any token row issued at or before it is unspent
/// (see [`EnrollStore::gc`]), so collecting it never depends on the clocks agreeing.
pub const REVOKE_GC_MS: i64 = MAX_TTL_SECS * 1000 + 60 * 60 * 1000;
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

/// What [`EnrollStore::redeem`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Redeemed {
    /// The use was spent and the id is enrolled, under the token's label.
    Enrolled { label: String },
    /// The token is unknown, expired or used up. Nothing changed.
    InvalidToken,
    /// The use was spent, but the id has a tombstone at least as new as the token: not
    /// enrolled.
    Revoked,
}

/// A token use that was spent: its label, and when the token was issued (ms).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spent {
    pub label: String,
    /// Memory: the `now_ms` the token was saved with. Postgres: the row's `created_at` (the
    /// database clock, the same one tombstones are dated by), rounded **down** to the
    /// millisecond, so a token can only look older than it is, never newer than a
    /// revocation it predates.
    pub issued_ms: i64,
}

#[async_trait]
pub trait EnrollStore: Send + Sync {
    /// Store a token's hash, issued at `now_ms`. `Err(TOO_MANY_TOKENS)` at the cap
    /// ([`MAX_OUTSTANDING_TOKENS`] by default).
    async fn save_token(
        &self,
        hash: &str,
        label: &str,
        expires_ms: i64,
        uses: i64,
        now_ms: i64,
    ) -> Result<(), String>;
    /// Spend one use of the token and record the enrollment, **atomically** (see
    /// [`Redeemed`]). `e.label` is ignored: the token's label is stored. The rule over a
    /// tombstone is [`EnrollStore::add`]'s, judged against the token's issue time.
    ///
    /// This is the only way the enroll route spends a token. `spend` followed by `add` is
    /// not safe against [`EnrollStore::gc`]: once the final use is spent, the token no
    /// longer holds an older tombstone, so GC (on any server) could collect it before `add`
    /// runs, and `add` would then insert a fresh row with a token minted before the
    /// revocation.
    async fn redeem(&self, hash: &str, e: &Enrolled, now_ms: i64) -> Result<Redeemed, String>;
    /// Read-only: does an unexpired token with a use left exist? A cheap screen the enroll
    /// route runs before taking its lock, so floods of bad tokens do not queue behind it.
    /// Never authoritative (it spends nothing and can be stale by the time `redeem` runs).
    /// The default says "maybe" (`true`), which only skips the screen.
    async fn token_live(&self, _hash: &str, _now_ms: i64) -> Result<bool, String> {
        Ok(true)
    }
    /// Spend one use. `Ok(Some(_))` when the token was valid, unexpired and unspent. A
    /// primitive (tests); enrollment goes through [`EnrollStore::redeem`].
    async fn spend(&self, hash: &str, now_ms: i64) -> Result<Option<Spent>, String>;
    /// Record an enrollment made with a token issued at `token_issued_ms`. A new row always
    /// lands. Over a tombstone it lands only if the token was issued strictly **after** the
    /// revocation; otherwise `Ok(false)`. So a revoke beats every token minted before it,
    /// whichever of revoke and enroll reached the store first. A primitive (tests, seeding);
    /// enrollment goes through [`EnrollStore::redeem`].
    async fn add(&self, e: &Enrolled, token_issued_ms: i64) -> Result<bool, String>;
    /// Revoke: write a tombstone dated now (even for an id with no row, so an enrollment
    /// still in flight cannot land after it). An existing tombstone is moved forward to now,
    /// so a second revoke also beats the tokens minted since the first. `Ok(true)` only
    /// when a live enrollment was revoked.
    async fn revoke(&self, instance_id: &str, now_ms: i64) -> Result<bool, String>;
    /// Live (not revoked) enrollments.
    async fn list(&self) -> Result<Vec<Enrolled>, String>;
    /// Remove spent or expired tokens, then tombstones older than `tombstone_ms` for which no
    /// token row issued at or before the revocation is left unspent (`uses_left > 0`); at
    /// most `limit` rows of each. Returns how many rows went.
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
    plan_mint(label, ttl_secs, uses, now_ms)?.save(store).await
}

/// A validated, not yet stored token ([`plan_mint`]).
pub struct MintPlan {
    minted: Minted,
    now_ms: i64,
}

/// Validate a mint request and draw the token, without touching the store. `Err` is bad
/// input only (label, ttl, uses), so callers can answer it as a client error and keep
/// store failures ([`MintPlan::save`]) apart.
pub fn plan_mint(
    label: &str,
    ttl_secs: Option<i64>,
    uses: Option<i64>,
    now_ms: i64,
) -> Result<MintPlan, String> {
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
    Ok(MintPlan {
        minted: Minted {
            token: new_token(),
            label: label.to_string(),
            expires_ms: now_ms + ttl * 1000,
            uses,
        },
        now_ms,
    })
}

impl MintPlan {
    /// Store the token's hash. `Err(TOO_MANY_TOKENS)` at the cap; any other `Err` is a
    /// store failure.
    pub async fn save(self, store: &dyn EnrollStore) -> Result<Minted, String> {
        let m = &self.minted;
        store
            .save_token(
                &token_hash(&m.token),
                &m.label,
                m.expires_ms,
                m.uses,
                self.now_ms,
            )
            .await?;
        Ok(self.minted)
    }
}

struct Token {
    label: String,
    expires_ms: i64,
    uses_left: i64,
    /// The `now_ms` it was saved with.
    issued_ms: i64,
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

fn spend_locked(t: &mut HashMap<String, Token>, hash: &str, now_ms: i64) -> Option<Spent> {
    t.retain(|_, v| v.expires_ms > now_ms && v.uses_left > 0);
    let tok = t.get_mut(hash)?;
    tok.uses_left -= 1;
    let spent = Spent {
        label: tok.label.clone(),
        issued_ms: tok.issued_ms,
    };
    if tok.uses_left == 0 {
        t.remove(hash);
    }
    Some(spent)
}

fn add_locked(m: &mut HashMap<String, MemRow>, e: &Enrolled, token_issued_ms: i64) -> bool {
    // Same rule as Postgres: over a tombstone only with a token issued after it.
    if m.get(&e.instance_id)
        .and_then(|r| r.deleted_ms)
        .is_some_and(|d| d >= token_issued_ms)
    {
        return false;
    }
    m.insert(
        e.instance_id.clone(),
        MemRow {
            e: e.clone(),
            deleted_ms: None,
        },
    );
    true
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
                issued_ms: now_ms,
            },
        );
        Ok(())
    }

    async fn redeem(&self, hash: &str, e: &Enrolled, now_ms: i64) -> Result<Redeemed, String> {
        // Both locks held together, in gc's order (tokens, then enrolled), so gc cannot run
        // between spending the final use and checking the tombstone.
        let mut t = self.tokens.lock().unwrap_or_else(|p| p.into_inner());
        let mut m = self.enrolled.lock().unwrap_or_else(|p| p.into_inner());
        let Some(spent) = spend_locked(&mut t, hash, now_ms) else {
            return Ok(Redeemed::InvalidToken);
        };
        let row = Enrolled {
            label: spent.label.clone(),
            ..e.clone()
        };
        Ok(if add_locked(&mut m, &row, spent.issued_ms) {
            Redeemed::Enrolled { label: spent.label }
        } else {
            Redeemed::Revoked
        })
    }

    async fn token_live(&self, hash: &str, now_ms: i64) -> Result<bool, String> {
        let t = self.tokens.lock().unwrap_or_else(|p| p.into_inner());
        Ok(t.get(hash)
            .is_some_and(|v| v.expires_ms > now_ms && v.uses_left > 0))
    }

    async fn spend(&self, hash: &str, now_ms: i64) -> Result<Option<Spent>, String> {
        let mut t = self.tokens.lock().unwrap_or_else(|p| p.into_inner());
        Ok(spend_locked(&mut t, hash, now_ms))
    }

    async fn add(&self, e: &Enrolled, token_issued_ms: i64) -> Result<bool, String> {
        let mut m = self.enrolled.lock().unwrap_or_else(|p| p.into_inner());
        Ok(add_locked(&mut m, e, token_issued_ms))
    }

    async fn revoke(&self, instance_id: &str, now_ms: i64) -> Result<bool, String> {
        let mut m = self.enrolled.lock().unwrap_or_else(|p| p.into_inner());
        match m.get_mut(instance_id) {
            // Always (re)date the tombstone now, so it beats every token minted until now.
            // True only if the row was live.
            Some(r) => Ok(r.deleted_ms.replace(now_ms).is_none()),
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
        // Dead tokens first, so a tombstone whose last older token has just expired can go
        // in the same pass. Lock order: tokens, then enrolled (as in `redeem`, the only other
        // holder of both). Holding both through the tombstone pass keeps a redemption
        // (spend + tombstone check) from interleaving with it.
        let mut t = self.tokens.lock().unwrap_or_else(|p| p.into_inner());
        let mut n = 0u64;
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
        // Same rule as Postgres: old enough, and no token issued at or before the
        // revocation is left that could still be spent.
        let mut m = self.enrolled.lock().unwrap_or_else(|p| p.into_inner());
        let old: Vec<String> = m
            .iter()
            .filter(|(_, r)| {
                r.deleted_ms.is_some_and(|d| {
                    now_ms - d >= tombstone_ms
                        && !t.values().any(|v| v.issued_ms <= d && v.uses_left > 0)
                })
            })
            .map(|(k, _)| k.clone())
            .take(limit.max(0) as usize)
            .collect();
        for k in old {
            m.remove(&k);
            n += 1;
        }
        Ok(n)
    }
}

/// Postgres enrollment state (`NOETL_INSTANCE_STORE=postgres`).
pub struct PgEnroll {
    pool: DbPool,
    pub max_tokens: i64,
    /// How long a mint, redeem or revoke waits, server side, for the advisory lock or a row
    /// lock before PostgreSQL gives up (`SET LOCAL lock_timeout`, that transaction only).
    /// This, not the route's Tokio timeout, is what frees the pool connection: dropping the
    /// SQLx future does not cancel the query, so without it a connection stays parked on the
    /// lock until it is released. Defaults to [`lock_timeout_for`]`(`[`super::STORE_TIMEOUT`]`)`;
    /// startup passes [`lock_timeout_for`]`(InstanceState::store_timeout)`.
    pub lock_timeout: Duration,
}

/// Floor of [`lock_timeout_for`].
pub const MIN_LOCK_TIMEOUT: Duration = Duration::from_millis(50);

/// The server-side lock wait bound ([`PgEnroll::lock_timeout`]) for a route whose Tokio
/// timeout is `store_timeout`: a little shorter, so PostgreSQL's own error (55P03, which
/// also frees the connection) arrives before the Tokio timeout drops the future. The margin
/// is 10% of `store_timeout`, at most 500 ms (10 s -> 9.5 s, 1 s -> 900 ms, 200 ms -> 180
/// ms), and the result is never below [`MIN_LOCK_TIMEOUT`] (which can exceed a tiny
/// `store_timeout`; the Tokio timeout still bounds the request then).
pub fn lock_timeout_for(store_timeout: Duration) -> Duration {
    let margin = (store_timeout / 10).min(Duration::from_millis(500));
    store_timeout.saturating_sub(margin).max(MIN_LOCK_TIMEOUT)
}

/// A PostgreSQL error, with the two "gave up waiting" codes made recognisable: 55P03
/// (`lock_not_available`, our `lock_timeout` ran out) and 57014 (`query_canceled`: a
/// `statement_timeout` or a cancellation, e.g. `pg_cancel_backend`). Both say "timed out",
/// and the route answers 503 like any store failure.
fn pg_err(what: &str, e: sqlx::Error, lock_timeout: Duration) -> String {
    if let sqlx::Error::Database(d) = &e {
        match d.code().as_deref() {
            Some("55P03") => {
                return format!(
                    "{what} timed out after {} ms waiting for a lock ({e})",
                    lock_timeout.as_millis()
                )
            }
            Some("57014") => {
                return format!(
                    "{what} timed out: the statement was cancelled (statement_timeout or a cancel request) ({e})"
                )
            }
            _ => {}
        }
    }
    e.to_string()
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
            lock_timeout: lock_timeout_for(super::STORE_TIMEOUT),
        })
    }

    /// Begin a transaction whose lock waits are bounded on the server by
    /// [`PgEnroll::lock_timeout`] (`SET LOCAL`: this transaction only, gone at commit or
    /// rollback, so the pooled connection is handed back unchanged).
    async fn begin_bounded(
        &self,
        what: &str,
    ) -> Result<sqlx::Transaction<'static, sqlx::Postgres>, String> {
        let db = |e: sqlx::Error| pg_err(what, e, self.lock_timeout);
        let mut tx = self.pool.begin().await.map_err(db)?;
        // An integer (ms) formatted in: SET takes no bind parameters.
        sqlx::query(&format!(
            "SET LOCAL lock_timeout = '{}ms'",
            self.lock_timeout.as_millis().max(1)
        ))
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        Ok(tx)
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
        // A physical bound on the table, exact under concurrency: every mint (on every
        // server) takes the same transaction-scoped advisory lock, so the count and the
        // insert below cannot interleave with another mint's. Dead tokens (spent or expired)
        // are cleared first (bounded), so a table full of them does not block minting; the
        // count is of ALL rows left, so the table never holds more than `max_tokens`.
        //
        // The lock wait is bounded on the server (`lock_timeout`, this transaction only):
        // the route's Tokio timeout drops the future but cannot cancel the query, so it is
        // this bound that hands the connection back to the pool when the lock is stuck.
        let what = "storing an enrollment token";
        let db = |e: sqlx::Error| pg_err(what, e, self.lock_timeout);
        let mut tx = self.begin_bounded(what).await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext('noetl.instance_enroll_tokens'))")
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        sqlx::query(
            r#"DELETE FROM noetl.instance_enroll_tokens WHERE token_sha256 IN (
                 SELECT token_sha256 FROM noetl.instance_enroll_tokens
                  WHERE uses_left <= 0 OR expires_ms <= $1
                  LIMIT $2)"#,
        )
        .bind(now_ms)
        .bind(ENROLL_GC_BATCH)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        let (rows,): (i64,) = sqlx::query_as("SELECT count(*) FROM noetl.instance_enroll_tokens")
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
        if rows >= self.max_tokens {
            // Commit anyway: the dead rows cleared above stay cleared, so repeated mints
            // make progress rather than deleting (and rolling back) the same batch.
            tx.commit().await.map_err(db)?;
            return Err(TOO_MANY_TOKENS.into());
        }
        sqlx::query(
            r#"INSERT INTO noetl.instance_enroll_tokens (token_sha256, label, expires_ms, uses_left)
               VALUES ($1, $2, $3, $4)"#,
        )
        .bind(hash)
        .bind(label)
        .bind(expires_ms)
        .bind(uses)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)
    }

    async fn redeem(&self, hash: &str, e: &Enrolled, now_ms: i64) -> Result<Redeemed, String> {
        // One transaction (READ COMMITTED): spend the use, then the tombstone-checked upsert,
        // comparing `deleted_at` with the token's own `created_at` (bound back as a
        // timestamptz: no ms rounding).
        //
        // Why GC cannot interleave (the race `spend` then `add` had): GC keeps a tombstone
        // while a token row issued at or before it has `uses_left > 0`. Until this
        // transaction commits, every other transaction (GC's included, on any server) still
        // sees this token unspent, so GC's NOT EXISTS keeps the tombstone; a GC that sees the
        // use spent starts after the upsert below was already judged against the tombstone.
        // Where both touch the same `instance_enrolled` row they serialise on its row lock:
        // the upsert's conflict path waits for a GC DELETE in flight (and re-reads), and
        // GC's DELETE waits for the upsert and re-checks its outer predicate on the newest
        // row version.
        //
        // Both statements can wait on a row lock (the token row, the enrolled row), so the
        // wait is bounded on the server like the mint's (`begin_bounded`).
        let what = "redeeming an enrollment token";
        let db = |e: sqlx::Error| pg_err(what, e, self.lock_timeout);
        let mut tx = self.begin_bounded(what).await?;
        let spent: Option<(String, chrono::DateTime<chrono::Utc>)> = sqlx::query_as(
            r#"UPDATE noetl.instance_enroll_tokens
                  SET uses_left = uses_left - 1
                WHERE token_sha256 = $1 AND uses_left > 0 AND expires_ms > $2
            RETURNING label, created_at"#,
        )
        .bind(hash)
        .bind(now_ms)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let Some((label, issued_at)) = spent else {
            tx.rollback().await.map_err(db)?;
            return Ok(Redeemed::InvalidToken);
        };
        let r = sqlx::query(
            r#"INSERT INTO noetl.instance_enrolled (instance_id, label, enrolled_ms, updated_at)
               VALUES ($1, $2, $3, now())
               ON CONFLICT (instance_id) DO UPDATE
                  SET label = EXCLUDED.label, enrolled_ms = EXCLUDED.enrolled_ms,
                      deleted_at = NULL, updated_at = now()
                WHERE noetl.instance_enrolled.deleted_at IS NULL
                   OR noetl.instance_enrolled.deleted_at < $4"#,
        )
        .bind(&e.instance_id)
        .bind(&label)
        .bind(e.enrolled_ms)
        .bind(issued_at)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        // Commit either way: a use refused by a tombstone stays spent (as before).
        tx.commit().await.map_err(db)?;
        Ok(if r.rows_affected() > 0 {
            Redeemed::Enrolled { label }
        } else {
            Redeemed::Revoked
        })
    }

    async fn token_live(&self, hash: &str, now_ms: i64) -> Result<bool, String> {
        // A primary-key lookup, no lock and no write: the cheap screen before `redeem`.
        let (live,): (bool,) = sqlx::query_as(
            r#"SELECT EXISTS (SELECT 1 FROM noetl.instance_enroll_tokens
                               WHERE token_sha256 = $1 AND uses_left > 0 AND expires_ms > $2)"#,
        )
        .bind(hash)
        .bind(now_ms)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(live)
    }

    async fn spend(&self, hash: &str, now_ms: i64) -> Result<Option<Spent>, String> {
        // `created_at` is the database clock (the one tombstones use), floored to the ms so
        // the token never looks newer than it is (see `Spent::issued_ms`).
        let row: Option<(String, i64)> = sqlx::query_as(
            r#"UPDATE noetl.instance_enroll_tokens
                  SET uses_left = uses_left - 1
                WHERE token_sha256 = $1 AND uses_left > 0 AND expires_ms > $2
            RETURNING label, floor(extract(epoch from created_at) * 1000)::bigint"#,
        )
        .bind(hash)
        .bind(now_ms)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        // Spent and expired tokens are removed by `gc` on the sweep (bounded).
        Ok(row.map(|(label, issued_ms)| Spent { label, issued_ms }))
    }

    async fn add(&self, e: &Enrolled, token_issued_ms: i64) -> Result<bool, String> {
        // The conflict update re-checks the newest row version under its lock, so a
        // tombstone committed by a concurrent revoke is seen. It is written over only by a
        // token issued strictly after it (`deleted_at < issue time`); a fresh insert (no
        // row) always lands.
        let r = sqlx::query(
            r#"INSERT INTO noetl.instance_enrolled (instance_id, label, enrolled_ms, updated_at)
               VALUES ($1, $2, $3, now())
               ON CONFLICT (instance_id) DO UPDATE
                  SET label = EXCLUDED.label, enrolled_ms = EXCLUDED.enrolled_ms,
                      deleted_at = NULL, updated_at = now()
                WHERE noetl.instance_enrolled.deleted_at IS NULL
                   OR noetl.instance_enrolled.deleted_at < to_timestamp($4::double precision / 1000.0)"#,
        )
        .bind(&e.instance_id)
        .bind(&e.label)
        .bind(e.enrolled_ms)
        .bind(token_issued_ms)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(r.rows_affected() > 0)
    }

    async fn revoke(&self, instance_id: &str, _now_ms: i64) -> Result<bool, String> {
        // One transaction, READ COMMITTED (the default), up to three statements:
        //
        // 1. Insert a bare tombstone if there is no row. ON CONFLICT checks against the
        //    newest committed (or waits for an in-flight) row, so if this inserts, nothing
        //    was enrolled: done, `false`.
        // 2. Otherwise lock the row. `SELECT … FOR UPDATE` returns the newest committed
        //    version (it waits for and re-reads a concurrent update), so `live` is exact and
        //    nobody can change the row until we commit.
        // 3. Date the tombstone now, live or not (a second revoke moves it forward).
        //
        // Why not one statement: a single statement's snapshot cannot see a row a
        // concurrent enrollment inserted after it began, and `ON CONFLICT DO UPDATE …
        // RETURNING` cannot return the old `deleted_at` (before PG 18), so it would write
        // the tombstone correctly but could misreport a just-enrolled id as "not enrolled".
        //
        // `clock_timestamp()`, not `now()`: `now()` is the transaction's start, and the
        // tombstone must be no earlier than the moment the revocation actually holds the
        // row, or a token minted in between would count as newer than it.
        //
        // If (2) finds no row, GC removed an old tombstone between (1) and (2): go again.
        //
        // (1) and (2) can wait on the row lock of a concurrent enrollment or GC, so the wait
        // is bounded on the server like the mint's (`begin_bounded`).
        let what = "writing a revocation";
        let db = |e: sqlx::Error| pg_err(what, e, self.lock_timeout);
        let mut tx = self.begin_bounded(what).await?;
        for _ in 0..3 {
            let ins = sqlx::query(
                r#"INSERT INTO noetl.instance_enrolled (instance_id, label, enrolled_ms, deleted_at, updated_at)
                   VALUES ($1, '', 0, clock_timestamp(), now())
                   ON CONFLICT (instance_id) DO NOTHING"#,
            )
            .bind(instance_id)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
            if ins.rows_affected() == 1 {
                tx.commit().await.map_err(db)?;
                return Ok(false);
            }
            let prev: Option<(bool,)> = sqlx::query_as(
                "SELECT deleted_at IS NULL FROM noetl.instance_enrolled WHERE instance_id = $1 FOR UPDATE",
            )
            .bind(instance_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?;
            let Some((live,)) = prev else {
                continue;
            };
            sqlx::query(
                "UPDATE noetl.instance_enrolled SET deleted_at = clock_timestamp(), updated_at = now() WHERE instance_id = $1",
            )
            .bind(instance_id)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
            tx.commit().await.map_err(db)?;
            return Ok(live);
        }
        Err(format!(
            "revoking {instance_id}: the row kept disappearing; retry"
        ))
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
        // One transaction for both DELETEs, so both lock waits (a token row a redeem holds,
        // an enrolled row a revoke or redeem holds) are bounded on the server like the
        // mint's (`begin_bounded`): the sweep's Tokio timeout drops the future but cannot
        // cancel the query. Each statement still takes its own snapshot (READ COMMITTED) and
        // sees the first DELETE's own changes, as when they ran separately; `now()` is now
        // the transaction's start for the tombstone age, a few ms earlier (more conservative).
        //
        // All or nothing: if the tombstone DELETE times out on its row lock (or any statement
        // or the commit fails), the transaction rolls back and the dead-token DELETE before
        // it is undone too. Nothing is lost: the next sweep's GC, or the next mint (which
        // clears dead tokens in its own transaction), redoes both.
        let what = "collecting enrollment rows";
        let db = |e: sqlx::Error| pg_err(what, e, self.lock_timeout);
        let mut tx = self.begin_bounded(what).await?;
        // Dead tokens first (spent, or expired by the app clock), so a tombstone whose last
        // older token has just gone can be collected in the same pass.
        let b = sqlx::query(
            r#"DELETE FROM noetl.instance_enroll_tokens WHERE token_sha256 IN (
                 SELECT token_sha256 FROM noetl.instance_enroll_tokens
                  WHERE uses_left <= 0 OR expires_ms <= $1
                  LIMIT $2)"#,
        )
        .bind(now_ms)
        .bind(limit)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        // A tombstone goes only when (1) it is older than the window by the database clock
        // (the one `deleted_at` is dated by) AND (2) no token row issued at or before it is
        // left that could still be spent. (2) needs no clock: token rows disappear only when
        // spent or expired, so while an older token could still enroll the id its tombstone
        // stays, whatever the app servers' clocks say about expiry.
        //
        // The predicate is repeated on the outer DELETE. The subquery picks rows from its
        // snapshot, and a concurrent revoke may move one of those tombstones forward before
        // the DELETE reaches it. Under READ COMMITTED the DELETE waits for that update and
        // re-evaluates its own WHERE on the newest row version (EvalPlanQual), so a refreshed
        // (young again) tombstone, or a row re-enrolled meanwhile (`deleted_at IS NULL`), is
        // skipped; `IN (subquery)` alone would recheck only `instance_id` and delete it.
        let a = sqlx::query(
            r#"DELETE FROM noetl.instance_enrolled e
                WHERE e.instance_id IN (
                        SELECT o.instance_id FROM noetl.instance_enrolled o
                         WHERE o.deleted_at IS NOT NULL
                           AND o.deleted_at < now() - $1 * interval '1 millisecond'
                           AND NOT EXISTS (
                               SELECT 1 FROM noetl.instance_enroll_tokens t
                                WHERE t.created_at <= o.deleted_at AND t.uses_left > 0)
                         LIMIT $2)
                  AND e.deleted_at IS NOT NULL
                  AND e.deleted_at < now() - $1 * interval '1 millisecond'
                  AND NOT EXISTS (
                      SELECT 1 FROM noetl.instance_enroll_tokens t
                       WHERE t.created_at <= e.deleted_at AND t.uses_left > 0)"#,
        )
        .bind(tombstone_ms as f64)
        .bind(limit)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(a.rows_affected() + b.rows_affected())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The server-side lock wait ends before the route's Tokio timeout, so PostgreSQL's
    /// error (and the freed connection) comes first; never below the floor.
    #[test]
    fn the_lock_timeout_is_a_little_shorter_than_the_store_timeout() {
        let ms = Duration::from_millis;
        assert_eq!(lock_timeout_for(super::super::STORE_TIMEOUT), ms(9_500));
        assert_eq!(lock_timeout_for(ms(60_000)), ms(59_500));
        assert_eq!(lock_timeout_for(ms(1_000)), ms(900));
        assert_eq!(lock_timeout_for(ms(200)), ms(180));
        assert_eq!(lock_timeout_for(ms(50)), MIN_LOCK_TIMEOUT);
        assert_eq!(lock_timeout_for(Duration::ZERO), MIN_LOCK_TIMEOUT);
        for t in [100, 500, 1_000, 5_000, 10_000, 30_000] {
            assert!(lock_timeout_for(ms(t)) < ms(t), "{t} ms");
        }
    }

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
            s.spend(&token_hash(&m.token), 1).await.unwrap(),
            Some(Spent {
                label: "edge-1".into(),
                issued_ms: 0
            }),
            "the label and the issue time"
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
        assert_eq!(s.token_count(), 0, "bad input never reaches the store");
    }

    /// `plan_mint` is validation only: bad input fails before any store exists, and a good
    /// plan is stored by `save` exactly as `mint` would.
    #[tokio::test]
    async fn plan_mint_validates_without_a_store() {
        assert!(plan_mint(" ", None, None, 0).is_err());
        assert!(plan_mint("x", Some(59), None, 0).is_err());
        assert!(plan_mint("x", None, Some(MAX_USES + 1), 0).is_err());
        let s = MemEnroll::default();
        let m = plan_mint(" edge ", Some(60), Some(2), 1_000)
            .unwrap()
            .save(&s)
            .await
            .unwrap();
        assert_eq!(
            (m.label.as_str(), m.expires_ms, m.uses),
            ("edge", 61_000, 2)
        );
        assert_eq!(s.token_count(), 1);
    }

    #[tokio::test]
    async fn a_revocation_is_a_tombstone_no_enrollment_writes_over() {
        let s = MemEnroll::default();
        let e = |id: &str| Enrolled {
            instance_id: id.into(),
            label: "l".into(),
            enrolled_ms: 1,
        };
        assert!(s.add(&e("a"), 0).await.unwrap(), "a new row always lands");
        assert!(s.revoke("a", 10).await.unwrap(), "a live row was revoked");
        assert!(!s.revoke("a", 10).await.unwrap(), "already revoked");
        assert!(!s.add(&e("a"), 5).await.unwrap(), "an older token loses");
        assert!(
            !s.add(&e("a"), 10).await.unwrap(),
            "so does one issued with it"
        );
        assert!(s.list().await.unwrap().is_empty());
        // A bare tombstone: an enrollment still in flight lands after the revoke.
        assert!(!s.revoke("b", 10).await.unwrap());
        assert!(!s.add(&e("b"), 9).await.unwrap());
        // Collected after the window (then any token may enroll the key again).
        assert_eq!(s.gc(100, 50, 10).await.unwrap(), 0);
        assert_eq!(s.gc(100, 111, 1).await.unwrap(), 1, "bounded");
        assert_eq!(s.gc(100, 111, 10).await.unwrap(), 1);
        assert!(s.add(&e("a"), 0).await.unwrap());
    }

    #[tokio::test]
    async fn a_revocation_beats_every_token_minted_before_it() {
        let s = MemEnroll::default();
        let e = Enrolled {
            instance_id: "k".into(),
            label: "l".into(),
            enrolled_ms: 1,
        };
        let early = mint(&s, "early", Some(MAX_TTL_SECS), Some(5), 100)
            .await
            .unwrap();
        let spend = |m: &Minted, now| {
            let h = token_hash(&m.token);
            let s = &s;
            async move { s.spend(&h, now).await.unwrap().unwrap() }
        };
        let t = spend(&early, 150).await;
        assert!(s.add(&e, t.issued_ms).await.unwrap());
        assert!(s.revoke("k", 200).await.unwrap());

        // The multi-use token minted before the revoke never brings the key back, however
        // late it is used, including after a GC whose window has not been reached.
        let t = spend(&early, 201).await;
        assert!(!s.add(&e, t.issued_ms).await.unwrap());
        let late = 200 + MAX_TTL_SECS * 1000 - 1_000;
        s.gc(REVOKE_GC_MS, late, ENROLL_GC_BATCH).await.unwrap();
        assert!(s.is_tombstoned("k"), "still inside the window");
        let t = spend(&early, late).await;
        assert!(!s.add(&e, t.issued_ms).await.unwrap(), "the tombstone wins");

        // A token minted after the revoke enrolls the key again.
        let after = mint(&s, "after", Some(60), None, 201).await.unwrap();
        let t = spend(&after, 202).await;
        assert!(s.add(&e, t.issued_ms).await.unwrap());
        assert!(!s.is_tombstoned("k"));
        assert_eq!(s.list().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_second_revoke_moves_the_tombstone_forward() {
        let s = MemEnroll::default();
        let e = Enrolled {
            instance_id: "k".into(),
            label: "l".into(),
            enrolled_ms: 1,
        };
        assert!(!s.revoke("k", 100).await.unwrap(), "a bare tombstone");
        // A token minted between the two revokes...
        let between = mint(&s, "between", Some(60), Some(2), 150).await.unwrap();
        assert!(!s.revoke("k", 200).await.unwrap(), "not live: still false");
        // ...loses to the second one.
        let t = s
            .spend(&token_hash(&between.token), 201)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(t.issued_ms, 150);
        assert!(!s.add(&e, t.issued_ms).await.unwrap());
        // GC measures the window from the newest revoke...
        assert_eq!(s.gc(1_000, 1_150, 10).await.unwrap(), 0);
        // ...and, past it, still waits for `between` (issued before the tombstone, one use
        // left) to go: here it expires (150 + 60 s), and both go in the same pass.
        assert_eq!(s.gc(1_000, 1_200, 10).await.unwrap(), 0);
        assert!(s.is_tombstoned("k"));
        assert_eq!(s.gc(1_000, 60_150, 10).await.unwrap(), 2);
        assert!(!s.is_tombstoned("k"));
    }

    /// Tombstone GC does not trust clocks: past the window, a tombstone stays while any token
    /// issued at or before it could still be spent, and goes once the last one is spent or
    /// expired. Tokens issued after it do not hold it.
    #[tokio::test]
    async fn a_tombstone_outlives_every_older_unspent_token() {
        let s = MemEnroll::default();
        let old = mint(&s, "old", Some(MAX_TTL_SECS), None, 100)
            .await
            .unwrap();
        assert!(!s.revoke("k", 200).await.unwrap());
        let same = mint(&s, "same", Some(MAX_TTL_SECS), None, 200)
            .await
            .unwrap();
        mint(&s, "later", Some(MAX_TTL_SECS), None, 300)
            .await
            .unwrap();
        // Far past the window (as a database clock running ahead of the app clock would
        // see it), but `old` and `same` are unspent and unexpired by the app clock.
        assert_eq!(s.gc(1_000, 5_000, 10).await.unwrap(), 0);
        assert!(s.is_tombstoned("k"));
        assert!(s
            .spend(&token_hash(&old.token), 5_001)
            .await
            .unwrap()
            .is_some());
        assert_eq!(
            s.gc(1_000, 5_002, 10).await.unwrap(),
            0,
            "`same` was issued with the revoke: it holds the tombstone too"
        );
        assert!(s.is_tombstoned("k"));
        assert!(s
            .spend(&token_hash(&same.token), 5_003)
            .await
            .unwrap()
            .is_some());
        assert_eq!(
            s.gc(1_000, 5_004, 10).await.unwrap(),
            1,
            "`later` does not hold it"
        );
        assert!(!s.is_tombstoned("k"));
        assert_eq!(s.token_count(), 1, "`later` is still live");
    }

    /// The final use of a token minted before a revocation: `redeem` spends it and refuses
    /// in one step, so a GC right after (tombstone past `REVOKE_GC_MS`, no older token left)
    /// may collect the tombstone but finds nothing to resurrect. Also with redeem and gc
    /// racing on threads.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn redeeming_a_final_pre_revocation_use_never_resurrects() {
        let s = std::sync::Arc::new(MemEnroll::default());
        let e = |id: &str| Enrolled {
            instance_id: id.into(),
            label: String::new(),
            enrolled_ms: 1,
        };
        let pre = mint(&*s, "pre", Some(MAX_TTL_SECS), None, 100)
            .await
            .unwrap();
        assert!(!s.revoke("k", 200).await.unwrap());
        let late = 200 + REVOKE_GC_MS;
        assert_eq!(
            s.redeem(&token_hash(&pre.token), &e("k"), 300)
                .await
                .unwrap(),
            Redeemed::Revoked
        );
        s.gc(REVOKE_GC_MS, late, ENROLL_GC_BATCH).await.unwrap();
        assert!(!s.is_tombstoned("k"), "collected: no older token holds it");
        assert!(s.list().await.unwrap().is_empty(), "and not resurrected");
        assert_eq!(
            s.redeem(&token_hash(&pre.token), &e("k"), 301)
                .await
                .unwrap(),
            Redeemed::InvalidToken,
            "the use is spent"
        );
        // A token minted after the revocation enrolls, under its own label.
        let post = mint(&*s, "post", Some(60), None, 400).await.unwrap();
        assert_eq!(
            s.redeem(&token_hash(&post.token), &e("j"), 401)
                .await
                .unwrap(),
            Redeemed::Enrolled {
                label: "post".into()
            }
        );
        assert_eq!(s.list().await.unwrap()[0].label, "post");

        // Racing: redeem of a final pre-revocation use vs gc past the window.
        for i in 0..50 {
            let id = format!("r{i}");
            let tok = mint(&*s, "pre", Some(MAX_TTL_SECS), None, 1_000)
                .await
                .unwrap();
            s.revoke(&id, 2_000).await.unwrap();
            // gc's clock is past the window (and, in memory, past the token's expiry too):
            // if gc goes first it drops the token and the tombstone, and redeem finds no
            // token; if redeem goes first it is refused. Never enrolled.
            let now = 2_000 + REVOKE_GC_MS;
            let (s1, s2, h, rid) = (s.clone(), s.clone(), token_hash(&tok.token), id.clone());
            let r = tokio::spawn(async move { s1.redeem(&h, &e(&rid), 2_001).await.unwrap() });
            let g = tokio::spawn(async move { s2.gc(REVOKE_GC_MS, now, ENROLL_GC_BATCH).await });
            let got = r.await.unwrap();
            assert!(
                matches!(got, Redeemed::Revoked | Redeemed::InvalidToken),
                "{id}: {got:?}"
            );
            g.await.unwrap().unwrap();
            assert!(
                !s.list().await.unwrap().iter().any(|x| x.instance_id == id),
                "{id} never live"
            );
        }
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
