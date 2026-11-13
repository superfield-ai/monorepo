//! What an ETL source must provide (blueprint ETL-A-001, ETL-P-006, ETL-D-007).
//!
//! An adapter hides one source's quirks behind three questions: who are you now (identity), what comes after
//! this cursor (fetch), and what exists after this cursor (enumerate, for audits). The framework owns
//! everything else: the journal, the sink, retries, the ledger, and reconciliation.

use std::cmp::Ordering;
use std::fmt;

/// A position in a source's own order. Sources with one sequence use `tie = 0`. A timestamp with a
/// tie-breaker uses the timestamp as `position` and the tie-breaker as `tie` (ETL-D-007). Never a page number
/// (ETL-X-006 refuses page numbers). A provider-issued continuation or delta token is an item-level cursor ETL-X-006
/// allows, but it cannot be compared, so it never goes in a `Cursor`: a [`TokenSource`] hands it to the runner, which
/// meets ETL-P-002 with its own commit sequence (`docs/decisions.md`, 2026-11-13). Ordered by position, then tie.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Cursor {
    pub position: i64,
    pub tie: i64,
}

impl Cursor {
    pub const START: Cursor = Cursor {
        position: 0,
        tie: 0,
    };

    pub fn new(position: i64, tie: i64) -> Cursor {
        Cursor { position, tie }
    }

    /// This cursor moved back by `overlap` positions, never below the start. Used to re-read behind the cursor.
    pub fn back(self, overlap: i64) -> Cursor {
        if overlap == 0 {
            return self;
        }
        Cursor {
            position: self.position.saturating_sub(overlap).max(0),
            tie: 0,
        }
    }
}

impl Ord for Cursor {
    fn cmp(&self, other: &Cursor) -> Ordering {
        self.position
            .cmp(&other.position)
            .then(self.tie.cmp(&other.tie))
    }
}

impl PartialOrd for Cursor {
    fn partial_cmp(&self, other: &Cursor) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for Cursor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.position, self.tie)
    }
}

/// One thing to ingest. `id` is the source's own stable identity for it (ETL-P-005). The runner never trusts
/// any other field as an identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub id: String,
    pub cursor: Cursor,
    pub payload: Vec<u8>,
}

/// What a fetch returns for one position: a good item, or one that could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fetched {
    Ok(Item),
    /// A poison item (ETL-T-004). It has a place in the order, so the stream can move past it or stop at it,
    /// depending on the source's policy.
    Bad {
        id: String,
        cursor: Cursor,
        reason: String,
        raw: Option<Vec<u8>>,
    },
}

impl Fetched {
    pub fn cursor(&self) -> Cursor {
        match self {
            Fetched::Ok(i) => i.cursor,
            Fetched::Bad { cursor, .. } => *cursor,
        }
    }

    pub fn id(&self) -> &str {
        match self {
            Fetched::Ok(i) => &i.id,
            Fetched::Bad { id, .. } => id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceError {
    /// The source is unreachable or failed. Nothing was fetched, so nothing advances.
    Unavailable(String),
    /// The source broke its own contract: out of order, duplicate cursors, or items at or before the cursor.
    Contract(String),
}

impl fmt::Display for SourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SourceError::Unavailable(m) => write!(f, "source unavailable: {m}"),
            SourceError::Contract(m) => write!(f, "source broke its contract: {m}"),
        }
    }
}

impl std::error::Error for SourceError {}

pub trait Source {
    /// A stable name for this stream, such as `imap:acct-7:INBOX`. Part of every journal and lineage key.
    fn key(&self) -> String;

    /// Who the source is right now. If this changes between runs, the cursor no longer means what it did
    /// (an IMAP UIDVALIDITY change, a database restore). The runner opens a new epoch (ETL-P-004).
    fn identity(&mut self) -> Result<String, SourceError>;

    /// Up to `limit` items strictly after `after`, in cursor order with no repeated cursor (ETL-P-006).
    fn fetch_after(&mut self, after: Cursor, limit: usize) -> Result<Vec<Fetched>, SourceError>;

    /// Ids and cursors strictly after `after`, without fetching content. For reconciliation level 3 (ETL-D-008).
    fn enumerate_after(
        &mut self,
        after: Cursor,
        limit: usize,
    ) -> Result<Vec<(String, Cursor)>, SourceError>;
}

/// Where a token source's next page comes from: more of the current round, or the end of the round.
#[derive(Clone, PartialEq, Eq)]
pub enum Continuation {
    /// The round goes on. The token (an OData `@odata.nextLink`) fetches the next page.
    More(String),
    /// The round is over. The token (an OData `@odata.deltaLink`) fetches every change made after this round.
    RoundEnd(String),
}

impl Continuation {
    pub fn token(&self) -> &str {
        match self {
            Continuation::More(t) | Continuation::RoundEnd(t) => t,
        }
    }
}

impl fmt::Debug for Continuation {
    // A token is a capability to the provider's change stream, so only its digest is ever shown.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Continuation::More(t) => write!(f, "More({})", token_digest(t)),
            Continuation::RoundEnd(t) => write!(f, "RoundEnd({})", token_digest(t)),
        }
    }
}

/// A short digest of a token: what logs, errors and the run ledger carry instead of the token itself.
pub fn token_digest(token: &str) -> String {
    use sha2::{Digest, Sha256};
    let h = Sha256::digest(token.as_bytes());
    h.iter().take(6).map(|b| format!("{b:02x}")).collect()
}

/// One page of a token source. The runner stamps each item's `cursor` with its own commit sequence and the item's
/// place in the page, so whatever cursor the source sets is ignored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenPage {
    pub items: Vec<Fetched>,
    pub next: Continuation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenError {
    /// The source failed. Nothing advances.
    Source(SourceError),
    /// The provider refused the token for good (an OData 410 Gone or `resyncRequired`). The runner records a resync,
    /// and the next run opens a new epoch with no token (ETL-P-004).
    Resync(String),
}

impl From<SourceError> for TokenError {
    fn from(e: SourceError) -> Self {
        TokenError::Source(e)
    }
}

/// A source whose only cursor is an opaque provider token, such as an OData delta feed (blueprint ETL-X-006,
/// ETL-P-002, ETL-P-004). The runner drives it with `Runner::run_tokens`, through the same journal, sink, ledger
/// and manifests as a [`Source`]. A page is the unit of commit: the runner persists the whole page and commits the
/// token that follows it in one transaction, or neither.
pub trait TokenSource {
    /// A stable name for this stream. Part of every journal and lineage key.
    fn key(&self) -> String;

    /// Who the source is right now. The runner adds its own resync generation to make the epoch.
    fn identity(&mut self) -> Result<String, SourceError>;

    /// The page `token` names, or the first page of a full round when `token` is `None`. It must not advance the
    /// provider: the same token asked again returns the same changes, or later state of the same items.
    fn fetch_page(&mut self, token: Option<&str>) -> Result<TokenPage, TokenError>;

    /// Reconciliation level 3 (ETL-D-008) lists what exists without content. A token feed cannot list what exists
    /// after a point without replaying it, so the default refuses with a clear error. Levels 1 and 2 (the ledger and
    /// the manifests) still hold for every token run.
    fn enumerate_round(&mut self) -> Result<Vec<String>, SourceError> {
        Err(SourceError::Contract(
            "reconciliation level 3 (enumerate) is refused for a token source: a delta token cannot list what exists \
             without replaying the feed; use the ledger and manifest checks (levels 1 and 2)"
                .into(),
        ))
    }
}

/// A source held in memory. It is a reference adapter and the source used in tests: real ordering, real
/// identity, and switches to inject the failures the runner must survive. It stands in for an external system,
/// which the runner talks to only through the `Source` trait.
#[derive(Debug, Clone)]
pub struct VecSource {
    pub name: String,
    pub identity: String,
    pub items: Vec<Fetched>,
    /// When set, the next `fetch_after` fails once with this message.
    pub fail_next_fetch: Option<String>,
    pub fetch_calls: usize,
}

impl VecSource {
    pub fn new(name: &str, identity: &str, items: Vec<Fetched>) -> VecSource {
        VecSource {
            name: name.into(),
            identity: identity.into(),
            items,
            fail_next_fetch: None,
            fetch_calls: 0,
        }
    }

    /// Items 1..=n with cursors 1..=n and payloads `item-<i>`.
    pub fn numbered(name: &str, identity: &str, n: i64) -> VecSource {
        let items = (1..=n)
            .map(|i| {
                Fetched::Ok(Item {
                    id: format!("m{i}"),
                    cursor: Cursor::new(i, 0),
                    payload: format!("item-{i}").into_bytes(),
                })
            })
            .collect();
        VecSource::new(name, identity, items)
    }
}

impl Source for VecSource {
    fn key(&self) -> String {
        self.name.clone()
    }

    fn identity(&mut self) -> Result<String, SourceError> {
        Ok(self.identity.clone())
    }

    fn fetch_after(&mut self, after: Cursor, limit: usize) -> Result<Vec<Fetched>, SourceError> {
        self.fetch_calls += 1;
        if let Some(m) = self.fail_next_fetch.take() {
            return Err(SourceError::Unavailable(m));
        }
        let mut out: Vec<Fetched> = self
            .items
            .iter()
            .filter(|f| f.cursor() > after)
            .cloned()
            .collect();
        out.sort_by_key(Fetched::cursor);
        out.truncate(limit);
        Ok(out)
    }

    fn enumerate_after(
        &mut self,
        after: Cursor,
        limit: usize,
    ) -> Result<Vec<(String, Cursor)>, SourceError> {
        let mut out: Vec<(String, Cursor)> = self
            .items
            .iter()
            .filter(|f| f.cursor() > after)
            .map(|f| (f.id().to_string(), f.cursor()))
            .collect();
        out.sort_by_key(|(_, c)| *c);
        out.truncate(limit);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursors_order_by_position_then_tie() {
        assert!(Cursor::new(1, 9) < Cursor::new(2, 0));
        assert!(Cursor::new(2, 0) < Cursor::new(2, 1));
        assert_eq!(Cursor::new(3, 3), Cursor::new(3, 3));
        assert!(Cursor::START < Cursor::new(0, 1));
    }

    #[test]
    fn going_back_never_goes_below_the_start_and_resets_the_tie() {
        assert_eq!(Cursor::new(100, 5).back(50), Cursor::new(50, 0));
        assert_eq!(Cursor::new(10, 5).back(50), Cursor::START);
        assert_eq!(Cursor::new(10, 5).back(0), Cursor::new(10, 5));
    }

    #[test]
    fn a_vec_source_returns_only_what_is_after_the_cursor_in_order_up_to_the_limit() {
        let mut s = VecSource::numbered("s", "e1", 10);
        let got = s.fetch_after(Cursor::new(3, 0), 4).unwrap();
        assert_eq!(
            got.iter().map(|f| f.id().to_string()).collect::<Vec<_>>(),
            ["m4", "m5", "m6", "m7"]
        );
        assert!(s.fetch_after(Cursor::new(10, 0), 4).unwrap().is_empty());
        s.fail_next_fetch = Some("down".into());
        assert!(matches!(
            s.fetch_after(Cursor::START, 1),
            Err(SourceError::Unavailable(_))
        ));
        assert!(
            s.fetch_after(Cursor::START, 1).is_ok(),
            "the failure was one-shot"
        );
        assert_eq!(s.enumerate_after(Cursor::new(8, 0), 10).unwrap().len(), 2);
    }
}
