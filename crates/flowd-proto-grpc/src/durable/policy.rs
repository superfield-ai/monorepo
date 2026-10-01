//! Persisted policy generation.
//!
//! The policy generation is a monotonically increasing counter kept inside
//! the store's single mutation lock. Every revocation-class mutation (session
//! revoke, credential rotate-out, delegation / enrollment changes that alter
//! the hierarchy) increments it under that lock and persists the new value
//! before the lock is released. Every admission records the generation it was
//! checked against in its canonical [`super::AdmissionRecord`].
//!
//! Because admission and revocation take the same write lock for their whole
//! check-and-write, an admission checked at generation `g` can only commit at
//! generation `g`. This module makes the counter survive restarts so a
//! replayed admission can be compared with a later revocation.

use super::{write_atomic_at, Boundary, DurableError, DurableStoreInner};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Name of the persisted generation file inside the storage directory.
pub const POLICY_GENERATION_FILE: &str = "policy-generation.json";

/// First generation of a fresh store.
pub const INITIAL_POLICY_GENERATION: u64 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct PolicyGenerationFile {
    generation: u64,
}

/// Path of the generation file for `storage_dir`.
pub fn policy_generation_path(storage_dir: &Path) -> PathBuf {
    storage_dir.join(POLICY_GENERATION_FILE)
}

/// Load the persisted generation, if any. A missing or unreadable file yields
/// `None`; the caller then derives a floor from the loaded records.
pub(super) fn load(storage_dir: &Path) -> Option<u64> {
    let bytes = std::fs::read(policy_generation_path(storage_dir)).ok()?;
    serde_json::from_slice::<PolicyGenerationFile>(&bytes)
        .ok()
        .map(|f| f.generation)
}

/// Persist `generation` atomically.
pub(super) fn persist(storage_dir: &Path, generation: u64) -> Result<(), DurableError> {
    let data = serde_json::to_vec_pretty(&PolicyGenerationFile { generation })
        .map_err(|e| DurableError::Serialization(e.to_string()))?;
    write_atomic_at(
        Boundary::PolicyGeneration,
        &policy_generation_path(storage_dir),
        &data,
    )?;
    Ok(())
}

/// Advance the generation by one under the mutation lock and persist the new
/// value before returning. The in-memory counter only moves once the value is
/// on disk, so a failed persist leaves the store at the old generation.
pub(super) fn advance_locked(
    storage_dir: &Path,
    inner: &mut DurableStoreInner,
) -> Result<u64, DurableError> {
    let next = inner.policy_generation + 1;
    persist(storage_dir, next)?;
    inner.policy_generation = next;
    Ok(next)
}

/// Compute the generation a reopened store must start at: the persisted
/// value, never below any generation already recorded by a session
/// revocation (a crash between the session write and the generation write
/// must not let the counter move backwards).
pub(super) fn floor_on_open(storage_dir: &Path, inner: &DurableStoreInner) -> u64 {
    let persisted = load(storage_dir).unwrap_or(INITIAL_POLICY_GENERATION);
    let from_sessions = inner
        .sessions
        .values()
        .filter_map(|s| s.revoked_generation)
        .max()
        .unwrap_or(INITIAL_POLICY_GENERATION);
    persisted.max(from_sessions)
}
