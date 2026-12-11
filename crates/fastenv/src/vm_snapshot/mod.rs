// vm_snapshot — optional, experimental snapshot and resume of an org VM, with deduplicated storage.
//
// Canonical docs:
//   - crates/fastenv/docs/ext-vm-design.md, section 9 (this extension), and "Durable data and recovery"
//   - docs/engineering-strategy.md, "Buy versus build" (the dedup mechanism record, 8 December 2026)
//
// Plan: fastenv-vm-snapshot-resume-dedup
// Status: EXPERIMENTAL and OFF. Everything here sits behind the `vm-snapshot` cargo feature and
//         behind an explicit `SnapshotProfile` flag. Without the feature none of it is compiled.
//         With the feature and the flag unset, `park` and `resume` refuse by name
//         (`OperatorConfiguration`). A refused request never falls back to a cold boot or to
//         another store. The default boot, stop and adopt path is untouched.
//
// Evidence tier: advisory and experimental, against the stand-in VMM of the tests. No Firecracker
// and no KVM ran. Real Firecracker snapshot files and a real guest are a separate, unrecorded tier.
//
// What is stored. A parked VM is two byte streams, its guest memory file and its data volume.
// Each is cut into fixed-size chunks (`CHUNK_BYTES`), and each chunk is stored once under the
// SHA-256 of its content, inside the owning org's own store. A snapshot is a manifest that lists
// the chunk addresses. Two snapshots that share content share chunks.

pub mod store;

use std::fmt;

use crate::placement::OrgVmPrerequisite;

pub use store::{allocated_bytes, ChunkStore, Manifest, PartRecord, Sharing, ZERO_ADDR};
// The park and resume methods live in `org_vm::snapshot_ext`, a child of `org_vm`, so they reach its
// private lifecycle helpers. Their report types are re-exported here.
pub use crate::org_vm::snapshot_ext::{ParkReport, ResumeReport, SnapshotLayout};

/// Chunk size. Guest memory is page-aligned and changes in place, so fixed-size chunks find the
/// shared content. A byte inserted early in a stream would shift every chunk after it, which a
/// VM memory or block image never does.
pub const CHUNK_BYTES: usize = 256 * 1024;

/// The explicit operator flag. The default is off.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SnapshotProfile {
    pub enabled: bool,
}

impl SnapshotProfile {
    /// The operator opted in to the experimental snapshot profile.
    pub fn experimental() -> Self {
        Self { enabled: true }
    }

    /// Refuses by name when the flag is unset. It runs before any side effect.
    pub(crate) fn require(&self) -> Result<(), SnapshotError> {
        if self.enabled {
            Ok(())
        } else {
            Err(SnapshotError::Refused {
                prerequisite: OrgVmPrerequisite::OperatorConfiguration,
                reason: "the experimental vm-snapshot profile flag is not set",
            })
        }
    }
}

/// Typed refusals. Callers downcast an `anyhow::Error` to this to branch on the reason.
/// No variant carries a chunk address, so a refusal tells a prober nothing about what exists.
#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    #[error("vm snapshot refused ({prerequisite:?}): {reason}")]
    Refused {
        prerequisite: OrgVmPrerequisite,
        reason: &'static str,
    },
    #[error("org '{org}' VM is not running, so there is nothing to park")]
    NotRunning { org: String },
    #[error("org '{org}' has no parked snapshot for its current generation")]
    NoSnapshot { org: String },
    /// A chunk is missing from this org's store, or its address is not valid. One refusal for both,
    /// and for an address that belongs to another org, so a prober learns nothing.
    #[error("the chunk is not available in this org's store")]
    ChunkUnavailable,
    #[error("a chunk of this org's store does not match its address")]
    ChunkCorrupt,
    #[error("the chunk store is not this org's own")]
    StoreForeign,
    #[error("the snapshot manifest is not this org's own, or it is damaged")]
    ManifestInvalid,
    #[error("the VMM keeps no guest memory file at {0}, so it cannot be snapshotted")]
    VmmCannotSnapshot(String),
    #[error("the VMM did not load the restored memory file, so the resume is refused")]
    NotLoaded,
    #[error("snapshot I/O: {0}")]
    Io(String),
}

impl From<std::io::Error> for SnapshotError {
    fn from(e: std::io::Error) -> Self {
        SnapshotError::Io(e.to_string())
    }
}

impl SnapshotError {
    pub(crate) fn io(what: impl fmt::Display, e: std::io::Error) -> Self {
        SnapshotError::Io(format!("{what}: {e}"))
    }
}
