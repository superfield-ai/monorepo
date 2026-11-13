//! The store port: the backend contract of `architecture.md` §12.1.
//!
//! [`ContextStore`] is what pinning a snapshot, retaining a pinned projection
//! and loading it back need from an authoritative backend, and nothing more.
//! The file-backed [`NamespaceStore`] is the baseline implementation. A
//! product that keeps its knowledge in its own database implements the same
//! trait and passes the same contract: atomic expected-head commit, snapshot
//! reads, idempotency lookup.
//!
//! The trait is synchronous, like the flow crate's `LogStore`: a caller whose
//! backend is asynchronous bridges it the way it bridges that port.
//!
//! Withdrawal is part of the port (`contextctl-maintained-enable-on-store-port`):
//! [`ContextStore::commit_withdrawal`] commits a purge barrier, and from that
//! commit every read treats what it withdrew as absent. Purge planning and the
//! barrier ([`crate::purge::plan`], [`crate::purge::withdraw`]) run on any
//! backend that passes the contract, so a product on its own store can claim
//! immediate withdrawal truthfully.
//!
//! The change feed is part of the port (`contextctl-change-feed-on-store-port`):
//! [`ContextStore::salted_ref`], [`ContextStore::head_commit_seq`] and
//! [`ContextStore::changes_since`] are what [`crate::changes::snapshot_cursor`],
//! [`crate::changes::watch_changes`] and [`crate::freshness::historical_read`]
//! need, so a product on its own store follows changes from contextctl's feed
//! instead of a private watermark. `salted_ref` and `changes_since` are
//! required: a store that keeps no ordered history or no secret salt refuses
//! them with an error, as a store that never purges refuses a withdrawal.
//!
//! The rest of the store (rotation, retirement, quiescence, read pins, epochs,
//! physical erasure and the cleanup ledger, retrieval, compaction,
//! continuation and channels) stays on [`NamespaceStore`] until a product
//! needs it ported.

use super::{
    CommitAck, CommitRequest, CommitSummary, NamespaceStore, ObjectPath, StoreResult, StoreSnapshot,
};

/// An authoritative backend for one namespace.
pub trait ContextStore {
    /// Heads, retained digests and purge markers at one commit position. A
    /// snapshot never sees a commit made after it was taken. A backend that
    /// cannot read its state answers an error, never an empty snapshot. A
    /// backend records its committed markers with
    /// [`StoreSnapshot::with_purge_markers`], which also drops every head and
    /// retained object they withdraw.
    fn snapshot(&self) -> StoreResult<StoreSnapshot>;

    /// The committed head revision of `key`, or `None` when no revision is
    /// committed or that revision's object is withdrawn. A failed read is an
    /// error, never `None`.
    fn head(&self, key: &str) -> StoreResult<Option<String>>;

    /// A committed object's bytes; an unknown or withdrawn path is `None`.
    fn read_object(&self, path: &ObjectPath) -> StoreResult<Option<Vec<u8>>>;

    /// Atomically commit one immutable object as the next revision of its
    /// head. The commit is refused with an error, and nothing is written, when
    /// an expected head in `request` is not the current head. A key already
    /// committed with the same request digest replays its first result
    /// (`replayed: true`) and writes nothing.
    fn commit_object(
        &self,
        path: ObjectPath,
        bytes: &[u8],
        request: CommitRequest,
    ) -> StoreResult<CommitAck>;

    /// Atomically commit a purge barrier: `request.purge_markers` and no
    /// object. The markers are salted hashes made with the salt of this
    /// store's snapshots ([`StoreSnapshot::path_marker`],
    /// [`StoreSnapshot::digest_marker`]). From the acknowledged commit on,
    /// `head`, `read_object` and `snapshot` treat every path or digest with a
    /// committed marker as absent, before any physical cleanup. Idempotency
    /// keys replay and conflict exactly as in [`ContextStore::commit_object`].
    fn commit_withdrawal(&self, request: CommitRequest) -> StoreResult<CommitAck>;

    /// `<domain>:<sha256(salt ++ value)>` with this store's secret salt: the
    /// salt of its snapshots ([`StoreSnapshot::salted_ref`] answers the same).
    /// The change feed keys and authenticates its cursors and event identities
    /// with it, so the salt must stay secret, and stable for the store's
    /// lifetime, or every cursor a client holds stops resuming. A store with
    /// no salt answers an error, never an unsalted hash.
    fn salted_ref(&self, domain: &str, value: &str) -> StoreResult<String>;

    /// The position of the last commit: the `current_at` of a snapshot taken
    /// now. The default takes a snapshot. A store that reads its position
    /// more cheaply overrides it.
    fn head_commit_seq(&self) -> StoreResult<u64> {
        Ok(self.snapshot()?.current_at)
    }

    /// What each commit after position `after` changed, oldest first, up to
    /// the head, one summary per commit with no gap: the objects it published,
    /// the heads it moved and how many purge markers it carried. Empty when
    /// `after` is at or past the head. `StoreError::HistoryExpired` when the
    /// store no longer holds commit `after + 1`, so the caller takes a fresh
    /// snapshot instead of silently skipping. A store that keeps no ordered
    /// history answers an error.
    fn changes_since(&self, after: u64) -> StoreResult<Vec<CommitSummary>>;
}

/// The baseline: stage under the namespace directory, then commit through the
/// journal, exactly as callers did with the inherent methods.
impl ContextStore for NamespaceStore {
    fn snapshot(&self) -> StoreResult<StoreSnapshot> {
        Ok(NamespaceStore::snapshot(self))
    }

    fn head(&self, key: &str) -> StoreResult<Option<String>> {
        Ok(NamespaceStore::head(self, key))
    }

    fn read_object(&self, path: &ObjectPath) -> StoreResult<Option<Vec<u8>>> {
        NamespaceStore::read_object(self, path)
    }

    fn commit_object(
        &self,
        path: ObjectPath,
        bytes: &[u8],
        request: CommitRequest,
    ) -> StoreResult<CommitAck> {
        let mut tx = self.begin()?;
        if let Err(e) = self.stage_object(&mut tx, path, bytes) {
            self.abort(tx);
            return Err(e);
        }
        self.commit(tx, request)
    }

    fn commit_withdrawal(&self, request: CommitRequest) -> StoreResult<CommitAck> {
        let tx = self.begin()?;
        self.commit(tx, request)
    }

    fn salted_ref(&self, domain: &str, value: &str) -> StoreResult<String> {
        Ok(NamespaceStore::salted_ref(self, domain, value))
    }

    fn head_commit_seq(&self) -> StoreResult<u64> {
        Ok(NamespaceStore::head_commit_seq(self))
    }

    fn changes_since(&self, after: u64) -> StoreResult<Vec<CommitSummary>> {
        NamespaceStore::changes_since(self, after)
    }
}
