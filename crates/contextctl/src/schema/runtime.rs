//! The three envelopes the durable operation runtime (architecture §7, the
//! flowd transport amendment of 2026-10-09) shares with the schema layer.
//!
//! They name a namespace, a pinned snapshot of it and an operation against
//! it. Deliberately, none of them carries execution state — no status,
//! lease, attempt or progress field: that record is flowd's, on the other
//! side of the boundary, and keeping it there is what lets the schema stay
//! a pure library.

use super::envelope::Digest;
use super::ids::{NamespaceId, OperationId, RevisionId};
use serde::{Deserialize, Serialize};

/// A namespace at a custody generation (architecture §12.1's cutover
/// generation): clients with an old generation must reconnect.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct NamespaceRef {
    pub namespace: NamespaceId,
    pub generation: u64,
}

/// The authoritative snapshot a read or an operation input was pinned at
/// (architecture §5): the commit position `R` and the digest of the state
/// at `R`, so two parties can agree they saw the same thing.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PinnedSnapshot {
    pub namespace: NamespaceRef,
    pub commit_position: u64,
    pub state_digest: Digest,
}

/// A durable context operation by identity: which namespace, which
/// registered plan revision, which input snapshot. Status, leases and
/// attempts live in the runtime's own record and are looked up by this.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OperationRef {
    pub namespace: NamespaceRef,
    pub operation_id: OperationId,
    pub plan_revision: RevisionId,
    pub input_snapshot: PinnedSnapshot,
}
