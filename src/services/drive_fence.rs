//! Which drive may write its result?
//!
//! A drive computes the next events and commands of an execution from the
//! event log. Several can be under way at once: an in-flight guard expires
//! while its worker is still busy, a reply is delivered twice, two replicas
//! drive the same execution. Of those that saw the same log, one may write.
//!
//! The rule: **a drive that was dispatched after the last result was accepted
//! may answer, and the first answer wins.** Accepting it voids every drive
//! dispatched before. Dispatching voids nothing, so drives that are slower than
//! the guard still get somewhere.
//!
//! That is not enough by itself. A drive dispatched while the winner is still
//! writing, or while the event table lags behind the stream, has not seen what
//! the winner decided, and would decide it again. So a result also says what it
//! was computed from ([`Progress`]), and is refused if that lacks anything
//! accepted earlier.
//!
//! Replicas agree through one row per execution, the [`Ledger`]. It is an
//! ordinary `noetl.command` row that no worker is ever told about: its
//! `command_id` is the execution id, and its status is a finished one. It is
//! locked only while a claim is decided, not while the winner writes; a winner
//! that dies loses its claim after [`LEASE_MS`].

use std::future::Future;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::engine::state::Progress;
use crate::error::AppResult;

/// `step_name` of the ledger row.
pub const LEDGER_STEP: &str = "__drive_fence__";

/// A winner that has not renewed its claim for this long is gone.
const LEASE_MS: i64 = 30_000;
const RENEW_EVERY: std::time::Duration = std::time::Duration::from_secs(5);

/// Where a result comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// An `__orchestrate__` command. Its `noetl.command` row tells when it was
    /// dispatched.
    Command(i64),
    /// A drive begun at this time of the database's clock.
    Begun(DateTime<Utc>),
    /// Computed by the caller just now.
    Here,
}

/// A result that wants to be written.
#[derive(Debug, Clone, Copy)]
pub struct Claim {
    /// Unique to this attempt.
    pub id: i64,
    pub origin: Origin,
    /// What the result was computed from. `None` if it does not say: an error,
    /// or the plug-in of an older release.
    pub input: Option<Progress>,
    /// The first control-flow sequence number it would use.
    pub first_seq: Option<u64>,
}

/// What a winner has written.
#[derive(Debug, Clone, Copy, Default)]
pub struct Written {
    pub last_seq: Option<u64>,
    pub commands: i32,
    /// It ended the execution.
    pub ended: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Write it. Holds what is on record once the result's own input counts.
    Granted(Progress),
    /// Answered already, or another result was accepted since its dispatch.
    Void,
    /// Computed without something that is, or is being, written. Holds what is
    /// on record.
    Behind(Progress),
    /// The execution is over.
    Ended,
}

/// What became of a result.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome<T> {
    /// Written. Holds everything on record now.
    Done(T, Progress),
    Void,
    Behind(Progress),
    Ended,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct Holder {
    id: i64,
    renewed_at: DateTime<Utc>,
}

/// The accepted results of one execution. All times are the store's.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Ledger {
    applied: Progress,
    ended: bool,
    /// When the last result was accepted.
    accepted_at: Option<DateTime<Utc>>,
    /// When the last one was completely written.
    written_at: Option<DateTime<Utc>>,
    /// Who is writing now.
    holder: Option<Holder>,
}

impl Ledger {
    fn claim(
        &mut self,
        claim: &Claim,
        dispatched: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> Verdict {
        if self.ended {
            return Verdict::Ended;
        }
        let dispatched = match claim.origin {
            Origin::Here => None,
            Origin::Begun(at) => Some(at),
            Origin::Command(_) => match dispatched {
                Some(at) => Some(at),
                None => return Verdict::Void,
            },
        };
        if dispatched.is_some() && dispatched <= self.accepted_at {
            return Verdict::Void;
        }
        let alive = |h: &Holder| (now - h.renewed_at).num_milliseconds() < LEASE_MS;
        let is_behind = self.holder.as_ref().is_some_and(alive)
            || match claim.input {
                Some(input) => !input.covers(&self.applied),
                // All there is to go by is when it was dispatched.
                None => dispatched.is_some() && dispatched <= self.written_at,
            }
            || claim.first_seq.is_some_and(|seq| seq <= self.applied.facts);
        if is_behind {
            return Verdict::Behind(self.applied);
        }
        self.accepted_at = Some(now);
        self.holder = Some(Holder {
            id: claim.id,
            renewed_at: now,
        });
        Verdict::Granted(self.applied.merge(claim.input.unwrap_or_default()))
    }

    fn renew(&mut self, id: i64, now: DateTime<Utc>) {
        if let Some(holder) = self.holder.as_mut().filter(|h| h.id == id) {
            holder.renewed_at = now;
        }
    }

    /// `applied` is `None` if writing failed: nobody knows how far it got, and
    /// the next drive finds out from the log.
    fn finish(&mut self, id: i64, now: DateTime<Utc>, applied: Option<(Progress, bool)>) {
        if let Some((applied, ended)) = applied {
            self.applied = self.applied.merge(applied);
            self.ended |= ended;
        }
        self.written_at = Some(now);
        if self.holder.as_ref().is_some_and(|h| h.id == id) {
            self.holder = None;
        }
    }
}

/// One step of the protocol, decided under the lock of the ledger.
#[derive(Debug, Clone, Copy)]
pub enum Step {
    Claim(Claim),
    Renew(i64),
    Finish(i64, Option<(Progress, bool)>),
}

impl Step {
    /// The command whose dispatch time the step needs.
    fn command(&self) -> Option<i64> {
        match self {
            Step::Claim(Claim {
                origin: Origin::Command(id),
                ..
            }) => Some(*id),
            _ => None,
        }
    }

    fn take(
        &self,
        ledger: &mut Ledger,
        dispatched: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> Option<Verdict> {
        match *self {
            Step::Claim(claim) => return Some(ledger.claim(&claim, dispatched, now)),
            Step::Renew(id) => ledger.renew(id, now),
            Step::Finish(id, applied) => ledger.finish(id, now, applied),
        }
        None
    }
}

/// Where the ledgers are kept.
#[async_trait::async_trait]
pub trait LedgerStore: Send + Sync {
    /// Let `step` change the ledger of `execution_id`, one at a time across all
    /// replicas.
    async fn update(&self, execution_id: i64, step: Step) -> AppResult<Option<Verdict>>;
}

/// Write a result unless the fence refuses it. `write` is not polled before
/// the claim is granted.
pub async fn apply_once<T>(
    store: &dyn LedgerStore,
    execution_id: i64,
    claim: Claim,
    write: impl Future<Output = AppResult<(T, Written)>>,
) -> AppResult<Outcome<T>> {
    let base = match store.update(execution_id, Step::Claim(claim)).await? {
        Some(Verdict::Granted(base)) => base,
        Some(Verdict::Behind(applied)) => return Ok(Outcome::Behind(applied)),
        Some(Verdict::Ended) => return Ok(Outcome::Ended),
        Some(Verdict::Void) | None => return Ok(Outcome::Void),
    };
    let renewals = async {
        loop {
            tokio::time::sleep(RENEW_EVERY).await;
            if let Err(e) = store.update(execution_id, Step::Renew(claim.id)).await {
                tracing::warn!(execution_id, %e, "drive fence: claim not renewed");
            }
        }
    };
    let written = tokio::select! {
        written = write => written,
        () = renewals => unreachable!("renews forever"),
    };
    let applied = written.as_ref().ok().map(|(_, w)| {
        let facts = base.facts.max(w.last_seq.unwrap_or_default());
        let commands = base.commands + u64::try_from(w.commands).unwrap_or_default();
        (Progress { facts, commands }, w.ended)
    });
    let finish = Step::Finish(claim.id, applied);
    for attempt in 1..=3_u64 {
        match store.update(execution_id, finish).await {
            Ok(_) => break,
            // The result is written all the same.
            Err(e) => tracing::warn!(execution_id, attempt, %e, "drive fence: result not recorded"),
        }
        tokio::time::sleep(std::time::Duration::from_millis(100 * attempt)).await;
    }
    let (value, _) = written?;
    Ok(Outcome::Done(value, applied.unwrap_or_default().0))
}

/// The ledgers in Postgres.
pub struct PgLedgers<'a> {
    pub pool: &'a crate::db::DbPool,
    /// For a ledger that does not exist yet.
    pub catalog_id: i64,
}

/// Locks the row, then reads it. A waiting `UPDATE` evaluates its `SET` and
/// `RETURNING` anew on the row it finally gets, so the clock is read under the
/// lock too.
const LOCK_SQL: &str = r#"
    UPDATE noetl.command SET updated_at = clock_timestamp()
    WHERE execution_id = $1 AND command_id = $1 AND step_name = $2
    RETURNING meta, updated_at"#;

const CREATE_SQL: &str = r#"
    INSERT INTO noetl.command
        (command_id, event_id, execution_id, catalog_id, step_name, status, meta)
    VALUES ($1, $1, $1, $3, $2, 'COMPLETED', '{}')
    ON CONFLICT DO NOTHING"#;

/// `completed_at` lets the retention job collect the ledger of an execution
/// that is over.
const STORE_SQL: &str = r#"
    UPDATE noetl.command SET meta = $3,
        completed_at = CASE WHEN $4 THEN updated_at ELSE completed_at END
    WHERE execution_id = $1 AND command_id = $1 AND step_name = $2"#;

const DISPATCHED_SQL: &str =
    "SELECT created_at FROM noetl.command WHERE execution_id = $1 AND event_id = $2";

#[async_trait::async_trait]
impl LedgerStore for PgLedgers<'_> {
    async fn update(&self, execution_id: i64, step: Step) -> AppResult<Option<Verdict>> {
        let mut tx = self.pool.begin().await?;
        let dispatched = match step.command() {
            Some(id) => {
                sqlx::query_scalar(DISPATCHED_SQL)
                    .bind(execution_id)
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await?
            }
            None => None,
        };
        let lock = || {
            sqlx::query_as::<_, (serde_json::Value, DateTime<Utc>)>(LOCK_SQL)
                .bind(execution_id)
                .bind(LEDGER_STEP)
        };
        let row = match lock().fetch_optional(&mut *tx).await? {
            Some(row) => row,
            None => {
                sqlx::query(CREATE_SQL)
                    .bind(execution_id)
                    .bind(LEDGER_STEP)
                    .bind(self.catalog_id)
                    .execute(&mut *tx)
                    .await?;
                lock().fetch_one(&mut *tx).await?
            }
        };
        let (meta, now) = row;
        let mut ledger: Ledger = serde_json::from_value(meta)?;
        let verdict = step.take(&mut ledger, dispatched, now);
        sqlx::query(STORE_SQL)
            .bind(execution_id)
            .bind(LEDGER_STEP)
            .bind(serde_json::to_value(&ledger)?)
            .bind(ledger.ended)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(verdict)
    }
}

/// The time by the clock that [`Origin::Begun`] is compared with.
pub async fn database_time(pool: &crate::db::DbPool) -> AppResult<DateTime<Utc>> {
    Ok(sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(pool)
        .await?)
}

/// Ledgers that the slots of several "replicas" share in a test.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct MemoryLedgers(std::sync::Mutex<Memory>);

#[cfg(test)]
#[derive(Default)]
struct Memory {
    /// Milliseconds.
    clock: i64,
    ledgers: std::collections::HashMap<i64, Ledger>,
    dispatched: std::collections::HashMap<i64, DateTime<Utc>>,
}

#[cfg(test)]
impl Memory {
    fn now(&mut self) -> DateTime<Utc> {
        self.clock += 1;
        DateTime::from_timestamp_millis(self.clock).unwrap()
    }
}

#[cfg(test)]
impl MemoryLedgers {
    pub(crate) fn now(&self) -> DateTime<Utc> {
        self.0.lock().unwrap().now()
    }

    pub(crate) fn pass(&self, seconds: i64) {
        self.0.lock().unwrap().clock += seconds * 1000;
    }

    pub(crate) fn dispatch(&self, id: i64) {
        let mut memory = self.0.lock().unwrap();
        let now = memory.now();
        memory.dispatched.insert(id, now);
    }
}

#[cfg(test)]
#[async_trait::async_trait]
impl LedgerStore for MemoryLedgers {
    async fn update(&self, execution_id: i64, step: Step) -> AppResult<Option<Verdict>> {
        // Let the other replica in first.
        tokio::task::yield_now().await;
        let mut memory = self.0.lock().unwrap();
        let now = memory.now();
        let dispatched = step
            .command()
            .and_then(|id| memory.dispatched.get(&id).copied());
        let ledger = memory.ledgers.entry(execution_id).or_default();
        let verdict = step.take(ledger, dispatched, now);
        // As it would come back from the table.
        *ledger = serde_json::from_value(serde_json::to_value(&*ledger)?)?;
        Ok(verdict)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::AppError;
    use std::sync::atomic::{AtomicI64, Ordering::SeqCst};

    const EXECUTION: i64 = 7;

    fn progress(facts: u64, commands: u64) -> Progress {
        Progress { facts, commands }
    }

    fn from_command(id: i64, input: Option<Progress>) -> Claim {
        static ATTEMPTS: AtomicI64 = AtomicI64::new(1);
        Claim {
            id: ATTEMPTS.fetch_add(1, SeqCst),
            origin: Origin::Command(id),
            input,
            first_seq: None,
        }
    }

    /// One command and no event, which nothing but the fence can tell from its
    /// own repetition.
    async fn one_command(store: &MemoryLedgers, claim: Claim, issued: &AtomicI64) -> Outcome<()> {
        let write = async {
            tokio::task::yield_now().await;
            issued.fetch_add(1, SeqCst);
            tokio::task::yield_now().await;
            let commands = 1;
            Ok((
                (),
                Written {
                    commands,
                    ..Default::default()
                },
            ))
        };
        apply_once(store, EXECUTION, claim, write).await.unwrap()
    }

    /// Two replicas get the same reply, or the replies of two drives that saw
    /// the same log, at the same moment.
    #[tokio::test]
    async fn of_two_simultaneous_replies_one_is_written() {
        for (ours, theirs) in [(1, 1), (1, 2), (2, 1)] {
            for input in [Some(progress(0, 1)), None] {
                let store = MemoryLedgers::default();
                store.dispatch(1);
                store.dispatch(2);
                let issued = AtomicI64::new(0);
                let (a, b) = tokio::join!(
                    one_command(&store, from_command(ours, input), &issued),
                    one_command(&store, from_command(theirs, input), &issued),
                );
                assert_eq!(issued.load(SeqCst), 1, "{ours} {theirs}");
                assert!(matches!(a, Outcome::Done(..)) != matches!(b, Outcome::Done(..)));
                // Delivered again, also after a restart.
                for id in [1, 2] {
                    let again = one_command(&store, from_command(id, input), &issued).await;
                    assert_eq!(again, Outcome::Void);
                }
                assert_eq!(issued.load(SeqCst), 1);
            }
        }
    }

    /// Dispatching voids nothing. Each drive takes longer than the guard, so
    /// the next one is always out before the last one answers.
    #[tokio::test]
    async fn drives_slower_than_the_guard_make_progress() {
        let store = MemoryLedgers::default();
        let issued = AtomicI64::new(0);
        store.dispatch(1);
        for round in 1..=5 {
            store.pass(41);
            store.dispatch(round * 10); // the guard of `round` expired
            store.pass(20);
            let seen = Some(progress(0, round as u64));
            let first = if round == 1 { 1 } else { round * 10 - 5 };
            let done = one_command(&store, from_command(first, seen), &issued).await;
            assert_eq!(done, Outcome::Done((), progress(0, round as u64 + 1)));
            // The replacement saw the same log: it comes too late.
            let late = one_command(&store, from_command(round * 10, seen), &issued).await;
            assert_eq!(late, Outcome::Void);
            store.dispatch((round + 1) * 10 - 5);
        }
        assert_eq!(issued.load(SeqCst), 5);
    }

    /// A drive that goes out while another result is being written, or that
    /// reads a table without it, would decide the same once more.
    #[tokio::test]
    async fn a_result_computed_without_the_last_one_is_refused() {
        let store = MemoryLedgers::default();
        store.dispatch(1);
        let claim = from_command(1, Some(progress(2, 2)));
        let write = async {
            store.dispatch(2);
            for input in [Some(progress(9, 9)), None] {
                let other = Step::Claim(from_command(2, input));
                let verdict = store.update(EXECUTION, other).await?;
                assert_eq!(verdict, Some(Verdict::Behind(Progress::default())));
            }
            let written = Written {
                last_seq: Some(4),
                commands: 1,
                ended: false,
            };
            Ok(((), written))
        };
        let done = apply_once(&store, EXECUTION, claim, write).await.unwrap();
        assert_eq!(done, Outcome::Done((), progress(4, 3)));

        let issued = AtomicI64::new(0);
        store.dispatch(3);
        for (id, input) in [
            (2, None), // dispatched before all was written
            (2, Some(progress(2, 2))),
            (3, Some(progress(4, 2))),
            (3, Some(progress(3, 3))),
        ] {
            let claim = from_command(id, input);
            let refused = one_command(&store, claim, &issued).await;
            assert_eq!(refused, Outcome::Behind(progress(4, 3)), "{id} {input:?}");
        }
        let mut reuses = from_command(3, None);
        reuses.first_seq = Some(4);
        let refused = one_command(&store, reuses, &issued).await;
        assert_eq!(refused, Outcome::Behind(progress(4, 3)));
        assert_eq!(issued.load(SeqCst), 0);
        // A refusal costs the drive nothing: it may have been too early only.
        let input = Some(progress(4, 3));
        let done = one_command(&store, from_command(3, input), &issued).await;
        assert_eq!(done, Outcome::Done((), progress(4, 4)));
    }

    /// The old reply arrives on one replica after the other one has applied a
    /// replacement, and everything that followed from it.
    #[tokio::test]
    async fn an_old_reply_stays_void_for_good() {
        let store = MemoryLedgers::default();
        let issued = AtomicI64::new(0);
        store.dispatch(1);
        for (id, commands) in [(2, 1), (3, 2), (4, 3)] {
            store.dispatch(id);
            let input = Some(progress(0, commands));
            let done = one_command(&store, from_command(id, input), &issued).await;
            assert!(matches!(done, Outcome::Done(..)));
            for input in [Some(progress(0, 1)), None, Some(progress(99, 99))] {
                let old = one_command(&store, from_command(1, input), &issued).await;
                assert_eq!(old, Outcome::Void);
            }
        }
        // One that nobody dispatched.
        let forged = one_command(&store, from_command(5, None), &issued).await;
        assert_eq!(forged, Outcome::Void);
        assert_eq!(issued.load(SeqCst), 3);
    }

    #[tokio::test]
    async fn a_failed_or_dead_writer_does_not_block_the_next_drive() {
        let store = MemoryLedgers::default();
        let issued = AtomicI64::new(0);
        let input = Some(progress(0, 1));
        store.dispatch(1);
        let failing = async { Err::<((), Written), _>(AppError::Internal("bus down".into())) };
        let failed = apply_once(&store, EXECUTION, from_command(1, input), failing).await;
        assert!(failed.is_err());
        let again = one_command(&store, from_command(1, input), &issued).await;
        assert_eq!(again, Outcome::Void, "who knows what it has written");
        store.dispatch(2);

        // The next one wins, and its server dies.
        let claim = from_command(2, input);
        let granted = store.update(EXECUTION, Step::Claim(claim)).await.unwrap();
        assert_eq!(granted, Some(Verdict::Granted(progress(0, 1))));
        store.dispatch(3);
        store.pass(20);
        // Not dead yet.
        store
            .update(EXECUTION, Step::Renew(claim.id))
            .await
            .unwrap();
        store.pass(20);
        let early = one_command(&store, from_command(3, input), &issued).await;
        assert!(matches!(early, Outcome::Behind(_)));
        store.pass(20);
        let done = one_command(&store, from_command(3, input), &issued).await;
        assert_eq!(done, Outcome::Done((), progress(0, 2)));
        assert_eq!(issued.load(SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_writer_keeps_its_claim() {
        let store = MemoryLedgers::default();
        store.dispatch(1);
        let write = async {
            for _ in 0..12 {
                tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                store.pass(10);
                let other = Claim {
                    id: -1,
                    origin: Origin::Here,
                    input: Some(progress(9, 9)),
                    first_seq: None,
                };
                let verdict = store.update(EXECUTION, Step::Claim(other)).await?;
                assert!(matches!(verdict, Some(Verdict::Behind(_))));
            }
            Ok(((), Written::default()))
        };
        let claim = from_command(1, Some(progress(0, 0)));
        let done = apply_once(&store, EXECUTION, claim, write).await.unwrap();
        assert!(matches!(done, Outcome::Done(..)));
    }

    /// Worker-local drives and drives of the server itself obey the same rule.
    #[tokio::test]
    async fn every_kind_of_drive_is_fenced() {
        let store = MemoryLedgers::default();
        let issued = AtomicI64::new(0);
        let local = Claim {
            origin: Origin::Begun(store.now()),
            ..from_command(0, Some(progress(0, 1)))
        };
        let here = Claim {
            origin: Origin::Here,
            ..local
        };
        store.dispatch(1);
        let done = one_command(&store, here, &issued).await;
        assert!(matches!(done, Outcome::Done(..)));
        assert_eq!(one_command(&store, local, &issued).await, Outcome::Void);
        let sent = from_command(1, local.input);
        assert_eq!(one_command(&store, sent, &issued).await, Outcome::Void);
        let again = one_command(&store, here, &issued).await;
        assert_eq!(again, Outcome::Behind(progress(0, 2)));
        assert_eq!(issued.load(SeqCst), 1);
    }

    #[tokio::test]
    async fn nothing_follows_the_end() {
        let store = MemoryLedgers::default();
        store.dispatch(1);
        let ended = true;
        let end = async {
            Ok((
                (),
                Written {
                    ended,
                    ..Default::default()
                },
            ))
        };
        let claim = from_command(1, None);
        let done = apply_once(&store, EXECUTION, claim, end).await.unwrap();
        assert!(matches!(done, Outcome::Done(..)));
        store.dispatch(2);
        let issued = AtomicI64::new(0);
        let claim = from_command(2, Some(progress(9, 9)));
        assert_eq!(one_command(&store, claim, &issued).await, Outcome::Ended);
        assert_eq!(issued.load(SeqCst), 0);
    }
}
