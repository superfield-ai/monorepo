//! The ingest runner: the ordered loop every source goes through (blueprint ETL-A-002, ETL-P-001, ETL-P-002, ETL-P-003,
//! ETL-P-004, ETL-D-005, ETL-D-006, ETL-D-008, ETL-D-009, ETL-D-010, ETL-D-012).
//!
//! ```text
//! lock stream → load journal → check identity (epoch) → loop {
//!     fetch after the read position → persist the batch AND commit the cursor in one transaction → next
//! } until the source is drained, the budget is spent, or a poison item halts the stream
//! ```
//!
//! The sink and the journal share one Postgres, so "persist, then commit the cursor" is one transaction. A crash or
//! a refused commit rolls both back: no loss, no duplicate, and the next run reads the same items again.
//! The committed cursor only moves forward, and only to the last item actually persisted or quarantined.
//!
//! A token source (`TokenSource`, such as `graph::GraphDeltaSource`) goes through `Runner::run_tokens`: the same lock,
//! epochs, sink, manifests and ledger, with a whole page as the batch. Its cursor is an opaque provider token, which
//! cannot be compared, so the journal keeps its own commit sequence in `etl_journal.committed_pos` and the sealed token
//! beside it in `etl_token_journal`. A commit names the sequence it read from and is refused unless that is still the
//! committed one, so a token only ever replaces the token it was fetched from (ETL-P-002). The epoch is the source's
//! identity plus a resync generation the journal records (ETL-P-004).

use crate::config::escape_component;
pub use crate::config::{Budget, Config, PoisonPolicy};
use crate::source::{
    token_digest, Continuation, Cursor, Fetched, Item, Source, SourceError, TokenError, TokenSource,
};
use melt_cred::kms::{Kms, KmsError};
use melt_pg::{Connection, PgError};
use sha2::{Digest, Sha256};
use std::fmt;
use std::sync::Arc;
use std::time::Instant;

#[derive(Debug)]
pub enum EtlError {
    Pg(PgError),
    Source(SourceError),
    Kms(KmsError),
    /// Another runner holds this stream (ETL-D-009).
    Locked,
    /// A hook refused the commit. Nothing from that batch was kept.
    Aborted(String),
    /// The run broke an invariant it checks about itself: a counter mismatch or a cursor that would go backward.
    Invariant(String),
    Config(&'static str),
}

impl fmt::Display for EtlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EtlError::Pg(e) => write!(f, "{e}"),
            EtlError::Source(e) => write!(f, "{e}"),
            EtlError::Kms(e) => write!(f, "{e}"),
            EtlError::Locked => write!(f, "another runner holds this stream"),
            EtlError::Aborted(m) => write!(f, "commit refused: {m}"),
            EtlError::Invariant(m) => write!(f, "invariant broken: {m}"),
            EtlError::Config(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for EtlError {}

impl From<PgError> for EtlError {
    fn from(e: PgError) -> Self {
        EtlError::Pg(e)
    }
}

impl From<SourceError> for EtlError {
    fn from(e: SourceError) -> Self {
        EtlError::Source(e)
    }
}

impl From<KmsError> for EtlError {
    fn from(e: KmsError) -> Self {
        EtlError::Kms(e)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// The source had nothing more.
    Completed,
    /// A budget ended the run. The rest waits for the next run.
    Budget,
    /// A poison item stopped the stream.
    Halted,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Status::Completed => "completed",
            Status::Budget => "budget",
            Status::Halted => "halted",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub run_id: String,
    pub epoch: String,
    pub started_from: Cursor,
    pub ended_at: Cursor,
    pub fetched: u64,
    pub persisted: u64,
    /// Items the sink already had.
    pub duplicates: u64,
    pub quarantined: u64,
    pub batches: u32,
    pub bytes: u64,
    pub status: Status,
    /// The item and source reason that stopped a Halt-policy run.
    pub halt_reason: Option<String>,
    /// True if this run found a new source identity and opened a new epoch.
    pub epoch_rolled_over: bool,
}

/// What `Runner::run_tokens` did. `run` is the ordinary report: its cursors carry the commit sequence as `position`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenReport {
    pub run: Report,
    /// The digest of the token committed last, never the token itself.
    pub token_digest: Option<String>,
    /// True when the run reached the end of a round and committed its delta token.
    pub round_ended: bool,
    /// Set when the provider refused the token: the run failed and recorded a resync.
    pub resync: Option<String>,
}

/// The epoch of a token source: its identity plus the resync generation, so a resync is a new epoch (ETL-P-004).
pub fn token_epoch(identity: &str, generation: i64) -> String {
    format!("{}:r{generation}", escape_component(identity))
}

/// Commit a token in the caller's transaction: the commit sequence moves from `predecessor` to `predecessor + 1` and
/// the sealed token is stored beside it. Refused unless `predecessor` is the committed sequence of `epoch`, so a token
/// only replaces the one it was fetched from. Only the sequence is compared, never the token (ETL-P-002).
#[allow(clippy::too_many_arguments)]
pub fn advance_token(
    conn: &mut Connection,
    key: &str,
    epoch: &str,
    predecessor: i64,
    sealed: &str,
    digest: &str,
    round_end: bool,
    run_id: Option<&str>,
) -> Result<i64, EtlError> {
    let next = predecessor
        .checked_add(1)
        .ok_or_else(|| EtlError::Invariant("the commit sequence is exhausted".into()))?;
    let (pred, nxt) = (predecessor.to_string(), next.to_string());
    let r = conn.query(
        "update etl_journal set committed_pos = $3::bigint, committed_tie = 0, updated_at = now() where source_key = $1 and epoch = $2 and committed_pos = $4::bigint",
        &[Some(key), Some(epoch), Some(&nxt), Some(&pred)],
    )?;
    if r.affected() != Some(1) {
        return Err(EtlError::Invariant(format!(
            "the token commit names sequence {predecessor} as its predecessor, which is not the committed one, so someone else moved it"
        )));
    }
    conn.query(
        "insert into etl_journal_history (source_key, epoch, committed_pos, committed_tie, run_id) values ($1, $2, $3::bigint, 0, $4::uuid)",
        &[Some(key), Some(epoch), Some(&nxt), run_id],
    )?;
    conn.query(
        "insert into etl_token_journal (source_key, epoch, seq, token, digest, round_end, run_id) values ($1, $2, $3::bigint, $4, $5, $6::boolean, $7::uuid)",
        &[Some(key), Some(epoch), Some(&nxt), Some(sealed), Some(digest), Some(if round_end { "true" } else { "false" }), run_id],
    )?;
    Ok(next)
}

/// Extension points around the commit. The default does nothing. A hook can refuse a commit, which rolls the
/// batch back, and that is how tests reproduce a crash between persist and commit.
pub trait Hooks {
    fn before_commit(&mut self, _batch_no: u32) -> Result<(), String> {
        Ok(())
    }
}

pub struct NoHooks;
impl Hooks for NoHooks {}

fn lock_key(source_key: &str) -> i64 {
    // FNV-1a, folded into a Postgres advisory lock key. Different streams get different keys.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in source_key.bytes().chain(*b"melt-etl") {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h as i64
}

pub(crate) fn context(source_key: &str, epoch: &str, item_id: &str) -> String {
    let escape = |value: &str| value.replace('%', "%25").replace('|', "%7C");
    format!(
        "{}|{}|{}",
        escape(source_key),
        escape(epoch),
        escape(item_id)
    )
}

fn digest_of(ids: &[String]) -> String {
    let mut sorted: Vec<&String> = ids.iter().collect();
    sorted.sort();
    let mut h = Sha256::new();
    for id in sorted {
        h.update((id.len() as u32).to_be_bytes());
        h.update(id.as_bytes());
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn text_array(ids: &[String]) -> String {
    // A Postgres array literal built for a bound parameter, with every element quoted and escaped.
    let quoted: Vec<String> = ids
        .iter()
        .map(|s| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")))
        .collect();
    format!("{{{}}}", quoted.join(","))
}

struct Journal {
    epoch: String,
    cursor: Cursor,
}

pub struct Runner<'a> {
    conn: &'a mut Connection,
    kms: Arc<Kms>,
    cfg: Config,
}

impl<'a> Runner<'a> {
    /// `conn` connects as the app role to the app database.
    pub fn new(conn: &'a mut Connection, kms: Arc<Kms>, cfg: Config) -> Runner<'a> {
        Runner { conn, kms, cfg }
    }

    fn load_journal(&mut self, key: &str) -> Result<Option<Journal>, EtlError> {
        let r = self.conn.query("select epoch, committed_pos::text, committed_tie::text from etl_journal where source_key = $1", &[Some(key)])?;
        let Some(row) = r.rows.first() else {
            return Ok(None);
        };
        let n = |i: usize| row[i].as_deref().and_then(|s| s.parse::<i64>().ok());
        let (Some(epoch), Some(pos), Some(tie)) = (row[0].clone(), n(1), n(2)) else {
            return Err(EtlError::Invariant("unreadable journal row".into()));
        };
        Ok(Some(Journal {
            epoch,
            cursor: Cursor::new(pos, tie),
        }))
    }

    /// Open the first epoch, or roll over to a new one when the source's identity changed. Old data is kept.
    fn settle_epoch(&mut self, key: &str, identity: &str) -> Result<(Journal, bool), EtlError> {
        let existing = self.load_journal(key)?;
        match existing {
            Some(j) if j.epoch == identity => Ok((j, false)),
            other => {
                let rolled = other.is_some();
                self.conn.batch_execute("begin")?;
                let result = (|| -> Result<(), EtlError> {
                    if let Some(old) = &other {
                        self.conn.query("update etl_epochs set closed_at = now() where source_key = $1 and epoch = $2 and closed_at is null", &[Some(key), Some(&old.epoch)])?;
                    }
                    self.conn.query("insert into etl_epochs (source_key, epoch) values ($1, $2) on conflict do nothing", &[Some(key), Some(identity)])?;
                    self.conn.query(
                        "insert into etl_journal (source_key, epoch, committed_pos, committed_tie) values ($1, $2, 0, 0)
                         on conflict (source_key) do update set epoch = excluded.epoch, committed_pos = 0, committed_tie = 0, updated_at = now()",
                        &[Some(key), Some(identity)],
                    )?;
                    self.conn.query("insert into etl_journal_history (source_key, epoch, committed_pos, committed_tie) values ($1, $2, 0, 0)", &[Some(key), Some(identity)])?;
                    Ok(())
                })();
                match result {
                    Ok(()) => self.conn.batch_execute("commit")?,
                    Err(e) => {
                        let _ = self.conn.batch_execute("rollback");
                        return Err(e);
                    }
                };
                Ok((
                    Journal {
                        epoch: identity.to_string(),
                        cursor: Cursor::START,
                    },
                    rolled,
                ))
            }
        }
    }

    /// Run one source until it is drained, its budget is spent, or a poison item halts it.
    pub fn run(
        &mut self,
        source: &mut dyn Source,
        hooks: &mut dyn Hooks,
    ) -> Result<Report, EtlError> {
        if self.cfg.batch == 0 || self.cfg.batch > 5000 || self.cfg.overlap < 0 {
            return Err(EtlError::Config(
                "batch must be 1 to 5000 and overlap must not be negative",
            ));
        }
        let key = source.key();
        self.locked(&key, |r| r.run_locked(source, &key, hooks))
    }

    /// Hold the stream's advisory lock around `f` (ETL-D-009).
    fn locked<T>(
        &mut self,
        key: &str,
        f: impl FnOnce(&mut Self) -> Result<T, EtlError>,
    ) -> Result<T, EtlError> {
        let lock = lock_key(key).to_string();
        let got = self.conn.query(
            "select pg_try_advisory_lock($1::bigint)::text",
            &[Some(&lock)],
        )?;
        if got.rows[0][0].as_deref() != Some("true") {
            return Err(EtlError::Locked);
        }
        let result = f(self);
        let _ = self
            .conn
            .query("select pg_advisory_unlock($1::bigint)", &[Some(&lock)]);
        result
    }

    /// Run one token source until its round ends, its budget is spent, or a poison item halts it. Each page is
    /// persisted and its following token committed in one transaction. A run ends at the first round end, so a
    /// delta feed is read once per run. `Config.overlap` must be 0: a token has no position to step back from, and a
    /// replayed token is absorbed by the source's version-keyed item ids instead. `Config.batch` is not used: a page
    /// is the batch, so `Budget::max_items` may be passed by up to one page.
    ///
    /// A provider that refuses the token (`TokenError::Resync`) ends the run as `SourceError::Contract`, with nothing
    /// of that response committed. The run records a resync, so the next run opens a new epoch with no token and
    /// starts a full round. The old epoch's rows are kept.
    pub fn run_tokens(
        &mut self,
        source: &mut dyn TokenSource,
        hooks: &mut dyn Hooks,
    ) -> Result<TokenReport, EtlError> {
        if self.cfg.overlap != 0 {
            return Err(EtlError::Config(
                "a token source has no position to step back from, so Config.overlap must be 0",
            ));
        }
        let key = source.key();
        self.locked(&key, |r| r.run_tokens_locked(source, &key, hooks))
    }

    fn generation(&mut self, key: &str) -> Result<i64, EtlError> {
        let r = self.conn.query(
            "select generation::text from etl_token_streams where source_key = $1",
            &[Some(key)],
        )?;
        match r.rows.first() {
            None => Ok(0),
            Some(row) => row[0]
                .as_deref()
                .and_then(|g| g.parse().ok())
                .ok_or_else(|| EtlError::Invariant("unreadable resync generation".into())),
        }
    }

    fn record_resync(&mut self, key: &str, reason: &str) -> Result<(), EtlError> {
        self.conn.query(
            "insert into etl_token_streams (source_key, generation, reason) values ($1, 1, $2)
             on conflict (source_key) do update set generation = etl_token_streams.generation + 1, reason = excluded.reason, updated_at = now()",
            &[Some(key), Some(reason)],
        )?;
        Ok(())
    }

    fn token_context(key: &str, epoch: &str, seq: i64) -> String {
        context(key, epoch, &format!("token:{seq}"))
    }

    /// The committed token of `epoch`, unsealed. Sequence 0 is the start of a full round, with no token.
    fn load_token(&mut self, key: &str, epoch: &str, seq: i64) -> Result<Option<String>, EtlError> {
        if seq == 0 {
            return Ok(None);
        }
        let r = self.conn.query(
            "select token from etl_token_journal where source_key = $1 and epoch = $2 and seq = $3::bigint",
            &[Some(key), Some(epoch), Some(&seq.to_string())],
        )?;
        let Some(sealed) = r.rows.first().and_then(|row| row[0].clone()) else {
            return Err(EtlError::Invariant(format!(
                "the journal is at sequence {seq} but holds no token for it"
            )));
        };
        let plain = self.kms.decrypt(
            &self.cfg.kms_key_id,
            &Self::token_context(key, epoch, seq),
            &sealed,
        )?;
        String::from_utf8(plain.to_vec())
            .map(Some)
            .map_err(|_| EtlError::Invariant("the committed token is not UTF-8".into()))
    }

    fn run_tokens_locked(
        &mut self,
        source: &mut dyn TokenSource,
        key: &str,
        hooks: &mut dyn Hooks,
    ) -> Result<TokenReport, EtlError> {
        let started = Instant::now();
        let run_id = uuid::Uuid::new_v4().to_string();
        self.conn.query(
            "insert into etl_runs (run_id, source_key, epoch, start_pos, start_tie, status) values ($1::uuid, $2, '', 0, 0, 'running')",
            &[Some(&run_id), Some(key)],
        )?;
        let setup = (|| -> Result<(Journal, bool, Option<String>), EtlError> {
            let identity = source.identity()?;
            let generation = self.generation(key)?;
            let (journal, rolled) = self.settle_epoch(key, &token_epoch(&identity, generation))?;
            let token = self.load_token(key, &journal.epoch, journal.cursor.position)?;
            self.conn.query(
                "update etl_runs set epoch = $2, start_pos = $3::bigint, start_tie = 0 where run_id = $1::uuid",
                &[Some(&run_id), Some(&journal.epoch), Some(&journal.cursor.position.to_string())],
            )?;
            Ok((journal, rolled, token))
        })();
        let (journal, rolled, token) = match setup {
            Ok(result) => result,
            Err(e) => {
                let _ = self.conn.batch_execute("rollback");
                let _ = self.conn.query(
                    "update etl_runs set status = 'failed', ended_at = now(), error = $2 where run_id = $1::uuid",
                    &[Some(&run_id), Some(&e.to_string())],
                );
                return Err(e);
            }
        };
        let start = Cursor::new(journal.cursor.position, 0);
        let mut report = TokenReport {
            run: Report {
                run_id: run_id.clone(),
                epoch: journal.epoch.clone(),
                started_from: start,
                ended_at: start,
                fetched: 0,
                persisted: 0,
                duplicates: 0,
                quarantined: 0,
                batches: 0,
                bytes: 0,
                status: Status::Completed,
                halt_reason: None,
                epoch_rolled_over: rolled,
            },
            token_digest: token.as_deref().map(token_digest),
            round_ended: false,
            resync: None,
        };
        let outcome = self.loop_pages(source, key, &journal, token, &mut report, started, hooks);
        match &outcome {
            Ok(()) => self.finish_run(
                &run_id,
                &report.run,
                report.run.status.as_str(),
                report.run.halt_reason.as_deref(),
            )?,
            Err(e) => {
                let _ = self.conn.batch_execute("rollback");
                // The resync is recorded outside the page's transaction, which held nothing of the refused response.
                // The run is marked failed either way, and a failed record is reported over the source error.
                let recorded = match &report.resync {
                    Some(reason) => self.record_resync(key, reason),
                    None => Ok(()),
                };
                let _ = self.finish_run(&run_id, &report.run, "failed", Some(&e.to_string()));
                recorded?;
            }
        }
        outcome.map(|()| report)
    }

    #[allow(clippy::too_many_arguments)]
    fn loop_pages(
        &mut self,
        source: &mut dyn TokenSource,
        key: &str,
        journal: &Journal,
        mut token: Option<String>,
        report: &mut TokenReport,
        started: Instant,
        hooks: &mut dyn Hooks,
    ) -> Result<(), EtlError> {
        let mut seq = journal.cursor.position;
        let mut fresh_items = 0u64;
        let mut fresh_bytes = 0u64;
        loop {
            if self.cfg.budget.max_items.is_some_and(|m| fresh_items >= m)
                || self.cfg.budget.max_bytes.is_some_and(|m| fresh_bytes >= m)
                || self
                    .cfg
                    .budget
                    .max_duration
                    .is_some_and(|d| started.elapsed() >= d)
            {
                report.run.status = Status::Budget;
                return Ok(());
            }
            let page = match source.fetch_page(token.as_deref()) {
                Ok(page) => page,
                Err(TokenError::Source(e)) => return Err(e.into()),
                Err(TokenError::Resync(reason)) => {
                    let msg = format!(
                        "resync required: {reason}; nothing of that response is committed, and the next run opens a new epoch and starts a full round"
                    );
                    report.resync = Some(reason);
                    return Err(SourceError::Contract(msg).into());
                }
            };
            let next_seq = seq
                .checked_add(1)
                .ok_or_else(|| EtlError::Invariant("the commit sequence is exhausted".into()))?;
            let mut items = page.items;
            for (i, f) in items.iter_mut().enumerate() {
                let c = Cursor::new(next_seq, i as i64 + 1);
                match f {
                    Fetched::Ok(item) => item.cursor = c,
                    Fetched::Bad { cursor, .. } => *cursor = c,
                }
            }
            if self.cfg.poison == PoisonPolicy::Halt {
                if let Some(Fetched::Bad { id, reason, .. }) =
                    items.iter().find(|f| matches!(f, Fetched::Bad { .. }))
                {
                    // A page is the unit of commit, so nothing of it is kept and the token stays where it was.
                    report.run.halt_reason =
                        Some(format!("item {id}: {reason}").chars().take(2000).collect());
                    report.run.status = Status::Halted;
                    return Ok(());
                }
            }
            let round_end = matches!(page.next, Continuation::RoundEnd(_));
            let next_token = page.next.token().to_string();
            if items.is_empty() && token.as_deref() == Some(next_token.as_str()) {
                // Nothing changed and the provider handed back the same token: nothing to commit.
                report.round_ended = round_end;
                report.run.status = Status::Completed;
                return Ok(());
            }
            report.run.batches += 1;
            let batch_no = report.run.batches;
            let digest = token_digest(&next_token);
            let sealed = self.kms.encrypt(
                &self.cfg.kms_key_id,
                &Self::token_context(key, &journal.epoch, next_seq),
                next_token.as_bytes(),
            )?;
            self.conn.batch_execute("begin")?;
            let body = (|| -> Result<Counts, EtlError> {
                let counts =
                    self.write_items(key, &journal.epoch, &report.run.run_id, &items, batch_no)?;
                hooks.before_commit(batch_no).map_err(EtlError::Aborted)?;
                advance_token(
                    self.conn,
                    key,
                    &journal.epoch,
                    seq,
                    &sealed,
                    &digest,
                    round_end,
                    Some(&report.run.run_id),
                )?;
                Ok(counts)
            })();
            let counts = match body {
                Ok(counts) => {
                    self.conn.batch_execute("commit")?;
                    counts
                }
                Err(e) => {
                    let _ = self.conn.batch_execute("rollback");
                    return Err(e);
                }
            };
            let bytes: u64 = items
                .iter()
                .map(|f| match f {
                    Fetched::Ok(i) => i.payload.len() as u64,
                    Fetched::Bad { .. } => 0,
                })
                .sum();
            report.run.fetched += items.len() as u64;
            report.run.persisted += counts.persisted;
            report.run.duplicates += counts.duplicates;
            report.run.quarantined += counts.quarantined;
            report.run.bytes += bytes;
            fresh_items += items.len() as u64;
            fresh_bytes += bytes;
            seq = next_seq;
            report.run.ended_at = Cursor::new(seq, 0);
            report.token_digest = Some(digest);
            token = Some(next_token);
            if round_end {
                report.round_ended = true;
                report.run.status = Status::Completed;
                return Ok(());
            }
        }
    }

    fn run_locked(
        &mut self,
        source: &mut dyn Source,
        key: &str,
        hooks: &mut dyn Hooks,
    ) -> Result<Report, EtlError> {
        let started = Instant::now();
        let run_id = uuid::Uuid::new_v4().to_string();
        // The epoch is unknown until identity() succeeds. An empty value in a failed run means
        // the source could not be identified; it is never used as a journal epoch.
        self.conn.query(
            "insert into etl_runs (run_id, source_key, epoch, start_pos, start_tie, status) values ($1::uuid, $2, '', 0, 0, 'running')",
            &[Some(&run_id), Some(key)],
        )?;
        let setup = (|| -> Result<(Journal, bool), EtlError> {
            let identity = source.identity()?;
            let (journal, rolled) = self.settle_epoch(key, &identity)?;
            self.conn.query(
                "update etl_runs set epoch = $2, start_pos = $3::bigint, start_tie = $4::bigint where run_id = $1::uuid",
                &[Some(&run_id), Some(&journal.epoch), Some(&journal.cursor.position.to_string()), Some(&journal.cursor.tie.to_string())],
            )?;
            Ok((journal, rolled))
        })();
        let (journal, rolled) = match setup {
            Ok(result) => result,
            Err(e) => {
                let _ = self.conn.batch_execute("rollback");
                let _ = self.conn.query(
                    "update etl_runs set status = 'failed', ended_at = now(), error = $2 where run_id = $1::uuid",
                    &[Some(&run_id), Some(&e.to_string())],
                );
                return Err(e);
            }
        };
        let start = journal.cursor;
        let mut report = Report {
            run_id: run_id.clone(),
            epoch: journal.epoch.clone(),
            started_from: start,
            ended_at: start,
            fetched: 0,
            persisted: 0,
            duplicates: 0,
            quarantined: 0,
            batches: 0,
            bytes: 0,
            status: Status::Completed,
            halt_reason: None,
            epoch_rolled_over: rolled,
        };
        let outcome = self.loop_batches(source, key, &journal, &mut report, started, hooks);
        match &outcome {
            Ok(()) => self.finish_run(
                &run_id,
                &report,
                report.status.as_str(),
                report.halt_reason.as_deref(),
            )?,
            Err(e) => {
                let _ = self.conn.batch_execute("rollback");
                let _ = self.finish_run(&run_id, &report, "failed", Some(&e.to_string()));
            }
        }
        outcome.map(|()| report)
    }

    fn finish_run(
        &mut self,
        run_id: &str,
        r: &Report,
        status: &str,
        error: Option<&str>,
    ) -> Result<(), EtlError> {
        self.conn.query(
            "update etl_runs set status = $2, end_pos = $3::bigint, end_tie = $4::bigint, expected = $5::bigint, persisted = $6::bigint, duplicates = $7::bigint, quarantined = $8::bigint, ended_at = now(), error = $9 where run_id = $1::uuid",
            &[Some(run_id), Some(status), Some(&r.ended_at.position.to_string()), Some(&r.ended_at.tie.to_string()), Some(&r.fetched.to_string()), Some(&r.persisted.to_string()), Some(&r.duplicates.to_string()), Some(&r.quarantined.to_string()), error],
        )?;
        Ok(())
    }

    fn loop_batches(
        &mut self,
        source: &mut dyn Source,
        key: &str,
        journal: &Journal,
        report: &mut Report,
        started: Instant,
        hooks: &mut dyn Hooks,
    ) -> Result<(), EtlError> {
        let mut committed = journal.cursor;
        let mut fresh_items = 0u64;
        let mut fresh_bytes = 0u64;
        // Where reading resumes. The overlap puts it behind the commit point, and never past it.
        let mut read = committed.back(self.cfg.overlap);
        loop {
            if self.cfg.budget.max_items.is_some_and(|m| fresh_items >= m)
                || self.cfg.budget.max_bytes.is_some_and(|m| fresh_bytes >= m)
                || self
                    .cfg
                    .budget
                    .max_duration
                    .is_some_and(|d| started.elapsed() >= d)
            {
                report.status = Status::Budget;
                return Ok(());
            }
            let room = self
                .cfg
                .budget
                .max_items
                .map_or(u64::MAX, |m| m - fresh_items);
            let limit = self
                .cfg
                .batch
                .min(usize::try_from(room).unwrap_or(usize::MAX));
            let mut items = source.fetch_after(read, limit)?;
            if items.is_empty() {
                report.status = Status::Completed;
                return Ok(());
            }
            check_order(&items, read)?;
            let mut halted = false;
            if self.cfg.poison == PoisonPolicy::Halt {
                if let Some(bad) = items.iter().position(|f| matches!(f, Fetched::Bad { .. })) {
                    if let Fetched::Bad { id, reason, .. } = &items[bad] {
                        report.halt_reason =
                            Some(format!("item {id}: {reason}").chars().take(2000).collect());
                    }
                    items.truncate(bad);
                    halted = true;
                }
            }
            if !items.is_empty() {
                report.batches += 1;
                let last = items.last().map(Fetched::cursor).unwrap_or(read);
                let newly_read = items.iter().filter(|f| f.cursor() > committed).count() as u64;
                let newly_read_bytes: u64 = items
                    .iter()
                    .filter(|f| f.cursor() > committed)
                    .map(|f| match f {
                        Fetched::Ok(i) => i.payload.len() as u64,
                        Fetched::Bad { .. } => 0,
                    })
                    .sum();
                let counts = self.commit_batch(
                    key,
                    journal,
                    &report.run_id,
                    &items,
                    report.batches,
                    committed,
                    last,
                    hooks,
                )?;
                report.fetched += items.len() as u64;
                fresh_items += newly_read;
                fresh_bytes += newly_read_bytes;
                report.persisted += counts.persisted;
                report.duplicates += counts.duplicates;
                report.quarantined += counts.quarantined;
                report.bytes += items
                    .iter()
                    .map(|f| {
                        if let Fetched::Ok(i) = f {
                            i.payload.len() as u64
                        } else {
                            0
                        }
                    })
                    .sum::<u64>();
                read = last;
                if last > committed {
                    committed = last;
                }
                report.ended_at = committed;
            }
            if halted {
                report.status = Status::Halted;
                return Ok(());
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn commit_batch(
        &mut self,
        key: &str,
        journal: &Journal,
        run_id: &str,
        items: &[Fetched],
        batch_no: u32,
        committed: Cursor,
        last: Cursor,
        hooks: &mut dyn Hooks,
    ) -> Result<Counts, EtlError> {
        self.conn.batch_execute("begin")?;
        let body = self.write_batch(
            key, journal, run_id, items, batch_no, committed, last, hooks,
        );
        match body {
            Ok(counts) => {
                self.conn.batch_execute("commit")?;
                Ok(counts)
            }
            Err(e) => {
                let _ = self.conn.batch_execute("rollback");
                Err(e)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn write_batch(
        &mut self,
        key: &str,
        journal: &Journal,
        run_id: &str,
        items: &[Fetched],
        batch_no: u32,
        committed: Cursor,
        last: Cursor,
        hooks: &mut dyn Hooks,
    ) -> Result<Counts, EtlError> {
        let counts = self.write_items(key, &journal.epoch, run_id, items, batch_no)?;
        hooks.before_commit(batch_no).map_err(EtlError::Aborted)?;
        // The commit point moves forward, in the same transaction, and only forward (ETL-P-002).
        if last > committed {
            let r = self.conn.query(
                "update etl_journal set committed_pos = $3::bigint, committed_tie = $4::bigint, updated_at = now() where source_key = $1 and epoch = $2 and (committed_pos, committed_tie) < ($3::bigint, $4::bigint)",
                &[Some(key), Some(&journal.epoch), Some(&last.position.to_string()), Some(&last.tie.to_string())],
            )?;
            if r.affected() != Some(1) {
                return Err(EtlError::Invariant(
                    "the committed cursor would not move forward, so someone else moved it".into(),
                ));
            }
            self.conn.query(
                "insert into etl_journal_history (source_key, epoch, committed_pos, committed_tie, run_id) values ($1, $2, $3::bigint, $4::bigint, $5::uuid)",
                &[Some(key), Some(&journal.epoch), Some(&last.position.to_string()), Some(&last.tie.to_string()), Some(run_id)],
            )?;
        }
        Ok(counts)
    }

    /// Persist a batch into the sink or quarantine, and write its manifest. The caller holds the transaction and
    /// commits the cursor after it.
    fn write_items(
        &mut self,
        key: &str,
        epoch: &str,
        run_id: &str,
        items: &[Fetched],
        batch_no: u32,
    ) -> Result<Counts, EtlError> {
        let mut counts = Counts::default();
        let mut ids = Vec::with_capacity(items.len());
        for f in items {
            match f {
                Fetched::Ok(Item {
                    id,
                    cursor,
                    payload,
                }) => {
                    let sealed = self.kms.encrypt(
                        &self.cfg.kms_key_id,
                        &context(key, epoch, id),
                        payload,
                    )?;
                    let r = self.conn.query(
                        "insert into etl_raw (source_key, epoch, item_id, cursor_pos, cursor_tie, run_id, payload) values ($1, $2, $3, $4::bigint, $5::bigint, $6::uuid, $7) on conflict (source_key, epoch, item_id) do nothing",
                        &[Some(key), Some(epoch), Some(id), Some(&cursor.position.to_string()), Some(&cursor.tie.to_string()), Some(run_id), Some(&sealed)],
                    )?;
                    match r.affected() {
                        Some(1) => counts.persisted += 1,
                        Some(0) => counts.duplicates += 1,
                        other => {
                            return Err(EtlError::Invariant(format!(
                                "batch {batch_no}: unexpected raw insert count {other:?}"
                            )))
                        }
                    }
                    ids.push(id.clone());
                }
                Fetched::Bad {
                    id,
                    cursor,
                    reason,
                    raw,
                } => {
                    let sealed = match raw {
                        Some(bytes) => Some(self.kms.encrypt(
                            &self.cfg.kms_key_id,
                            &context(key, epoch, id),
                            bytes,
                        )?),
                        None => None,
                    };
                    let r = self.conn.query(
                        "insert into etl_quarantine (source_key, epoch, item_id, cursor_pos, cursor_tie, run_id, reason, raw) values ($1, $2, $3, $4::bigint, $5::bigint, $6::uuid, $7, $8) on conflict (source_key, epoch, item_id) do nothing",
                        &[Some(key), Some(epoch), Some(id), Some(&cursor.position.to_string()), Some(&cursor.tie.to_string()), Some(run_id), Some(reason), sealed.as_deref()],
                    )?;
                    match r.affected() {
                        Some(1) => counts.quarantined += 1,
                        Some(0) => counts.duplicates += 1,
                        other => {
                            return Err(EtlError::Invariant(format!(
                                "batch {batch_no}: unexpected quarantine insert count {other:?}"
                            )))
                        }
                    }
                }
            }
        }
        // Every item is accounted for exactly once: persisted, already present, or quarantined (ETL-T-003, ETL-D-008 level 1).
        if counts.persisted + counts.duplicates + counts.quarantined != items.len() as u64 {
            return Err(EtlError::Invariant(format!(
                "batch {batch_no}: {} items but {} accounted for",
                items.len(),
                counts.persisted + counts.duplicates + counts.quarantined
            )));
        }
        if !ids.is_empty() {
            self.conn.query(
                "insert into etl_manifest (run_id, batch_no, item_count, digest, item_ids) values ($1::uuid, $2::int, $3::int, $4, $5::text[])",
                &[Some(run_id), Some(&batch_no.to_string()), Some(&ids.len().to_string()), Some(&digest_of(&ids)), Some(&text_array(&ids))],
            )?;
        }
        Ok(counts)
    }
}

#[derive(Debug, Default)]
struct Counts {
    persisted: u64,
    duplicates: u64,
    quarantined: u64,
}

/// A source must return items strictly after `after`, in strictly increasing cursor order.
fn check_order(items: &[Fetched], after: Cursor) -> Result<(), SourceError> {
    let mut prev = after;
    for f in items {
        if f.cursor() <= prev {
            return Err(SourceError::Contract(format!(
                "item {} has cursor {} which is not after {}",
                f.id(),
                f.cursor(),
                prev
            )));
        }
        prev = f.cursor();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::Item;

    fn ok(id: &str, pos: i64) -> Fetched {
        Fetched::Ok(Item {
            id: id.into(),
            cursor: Cursor::new(pos, 0),
            payload: vec![],
        })
    }

    #[test]
    fn order_checks_catch_repeats_and_going_backwards() {
        assert!(check_order(&[ok("a", 2), ok("b", 3)], Cursor::new(1, 0)).is_ok());
        for (items, after) in [
            (vec![ok("a", 1)], Cursor::new(1, 0)),
            (vec![ok("a", 2), ok("b", 2)], Cursor::new(1, 0)),
            (vec![ok("a", 3), ok("b", 2)], Cursor::new(1, 0)),
            (vec![ok("a", 0)], Cursor::new(1, 0)),
        ] {
            assert!(matches!(
                check_order(&items, after),
                Err(SourceError::Contract(_))
            ));
        }
    }

    #[test]
    fn lock_keys_differ_per_stream_and_are_stable() {
        assert_eq!(lock_key("imap:a"), lock_key("imap:a"));
        assert_ne!(lock_key("imap:a"), lock_key("imap:b"));
    }

    #[test]
    fn kms_context_components_cannot_collide_at_delimiters() {
        assert_ne!(context("a|b", "c", "d"), context("a", "b|c", "d"));
        assert_ne!(context("a", "b|c", "d"), context("a", "b", "c|d"));
        assert_ne!(context("a%7Cb", "c", "d"), context("a|b", "c", "d"));
    }

    #[test]
    fn manifest_digests_ignore_order_but_not_content() {
        let a = vec!["m1".to_string(), "m2".to_string()];
        let b = vec!["m2".to_string(), "m1".to_string()];
        assert_eq!(digest_of(&a), digest_of(&b));
        assert_ne!(
            digest_of(&a),
            digest_of(&["m1".to_string(), "m3".to_string()])
        );
        assert_ne!(
            digest_of(&["ab".to_string(), "c".to_string()]),
            digest_of(&["a".to_string(), "bc".to_string()]),
            "boundaries are part of the digest"
        );
    }

    #[test]
    fn text_arrays_quote_hostile_ids() {
        assert_eq!(text_array(&["a".into(), "b c".into()]), "{\"a\",\"b c\"}");
        assert_eq!(
            text_array(&["x\"y".into(), "p\\q".into(), "{}".into(), ",".into()]),
            "{\"x\\\"y\",\"p\\\\q\",\"{}\",\",\"}"
        );
        assert_eq!(text_array(&[]), "{}");
    }
}
