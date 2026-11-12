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
//! The rest of the store (rotation, retirement, quiescence, read pins, epochs,
//! erasure, retrieval, compaction, continuation, channels, change feeds and
//! purge) stays on [`NamespaceStore`] until a product needs it ported.

use super::{CommitAck, CommitRequest, NamespaceStore, ObjectPath, StoreResult, StoreSnapshot};

/// An authoritative backend for one namespace.
pub trait ContextStore {
    /// Heads, retained digests and purge markers at one commit position. A
    /// snapshot never sees a commit made after it was taken. A backend that
    /// cannot read its state answers an error, never an empty snapshot.
    fn snapshot(&self) -> StoreResult<StoreSnapshot>;

    /// The committed head revision of `key`, or `None` when no revision is
    /// committed. A failed read is an error, never `None`.
    fn head(&self, key: &str) -> StoreResult<Option<String>>;

    /// A committed object's bytes; an unknown or purged path is `None`.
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
}
