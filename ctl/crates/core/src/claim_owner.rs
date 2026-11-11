//! A statically configured claim owner per project epoch.
//!
//! Git replication cannot give exclusive claims during a partition, so one
//! node, the *claim owner*, is the only one allowed to grant claims in a
//! given epoch. The record lives in the plan repo at `claim-owner/current.yaml`
//! and syncs like any tracked file. It is optional: a plan store with no
//! record behaves exactly as before, so single-node and node-less checkouts
//! are untouched, and no plan, feature or group file changes shape.
//!
//! Rules this module enforces, and the only ones:
//! - The owner is named by an operator ([`configure`]), never elected.
//! - Only the current owner can change it, and only by an explicit
//!   [`handover`] that raises the epoch by exactly one. Nothing here ever
//!   picks an owner, so two owners cannot be auto-elected.
//! - A non-owner may claim only while it can reach the owner and the owner's
//!   store agrees on the same epoch and owner ([`authorize`]). A partitioned
//!   or stale peer is refused, never allowed to claim alone.
//! - After a handover the old owner sees a higher epoch in its own record
//!   and refuses to grant.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::plan::git as plan_git;
use crate::plan::yaml;

/// Directory inside the plan store holding the record.
pub const OWNER_DIR: &str = "claim-owner";
const OWNER_FILE: &str = "current.yaml";

/// The claim owner for one epoch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimOwner {
    /// Starts at 1. Raised by exactly one per handover.
    pub epoch: u64,
    /// Node id of the only node allowed to grant claims in this epoch.
    pub owner: String,
}

fn rel() -> String {
    format!("{OWNER_DIR}/{OWNER_FILE}")
}

// SCOUT(forgectl-build-output-release-path-safety) EDIT: return `Result<Option<ClaimOwner>, String>`: a missing file
// is Ok(None), a file that fails to read or parse is Err naming the file and a repair command (CTL-N-12), never None.
// Callers to update: this file's handover, claim and peer checks, ctl/src/cmd/workflow.rs and
// ctl/src/fragments/ci_support.rs; rewrite this doc comment too.
/// The record in `store`, or `None` when no owner is configured (or the file
/// does not parse, which is treated as unconfigured rather than a refusal so
/// a damaged file never locks every claim out).
pub fn read(store: &Path) -> Option<ClaimOwner> {
    let text = std::fs::read_to_string(store.join(rel())).ok()?;
    yaml::parse(&text).ok()
}

fn write(
    store: &Path,
    rec: &ClaimOwner,
    signer: &crate::node::Signer,
    subject: &str,
) -> Result<(), String> {
    let _guard = crate::roster::hold_write_lock(store)?;
    crate::roster::ensure_live_checkout(store)?;
    let dir = store.join(OWNER_DIR);
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("could not create {}: {e}", dir.display()))?;
    let text = yaml::emit(rec)?;
    let abs = store.join(rel());
    std::fs::write(&abs, text).map_err(|e| format!("could not write {}: {e}", abs.display()))?;
    crate::roster::commit(store, &rel(), signer, subject)
}

/// Name the first owner (epoch 1). Refused when an owner is already
/// configured: changing it is a [`handover`], never a re-configure.
pub fn configure(
    store: &Path,
    owner: &str,
    signer: &crate::node::Signer,
) -> Result<ClaimOwner, String> {
    if owner.trim().is_empty() {
        return Err("claim owner node id is empty".to_string());
    }
    // SCOUT(forgectl-build-output-release-path-safety) EDIT: read now returns Result; propagate Err (a damaged record
    // refuses configure, naming the file) instead of treating it as no owner.
    if let Some(cur) = read(store) {
        return Err(format!(
            "a claim owner is already configured (epoch {}, owner {}); use a handover to change it",
            cur.epoch, cur.owner
        ));
    }
    let rec = ClaimOwner {
        epoch: 1,
        owner: owner.to_string(),
    };
    write(store, &rec, signer, "claim-owner: configure")?;
    Ok(rec)
}

/// Hand the owner role from `self_node` to `to`, raising the epoch by one.
/// Refused unless `self_node` is the current owner in `store`. The new record
/// is written into `store` and into every store in `also_write` (the new
/// owner's, at least), so the successor can grant at once. Returns the new
/// record.
pub fn handover(
    store: &Path,
    self_node: &str,
    to: &str,
    also_write: &[PathBuf],
    signer: &crate::node::Signer,
) -> Result<ClaimOwner, String> {
    // SCOUT(forgectl-build-output-release-path-safety) EDIT: read now returns Result; becomes
    // `read(store)?.ok_or(...)?` so a damaged record refuses the handover naming the file.
    let cur = read(store).ok_or("no claim owner is configured; nothing to hand over")?;
    if cur.owner != self_node {
        return Err(format!(
            "only the current owner ({}) can hand over epoch {}; this node is {self_node}",
            cur.owner, cur.epoch
        ));
    }
    if to.trim().is_empty() || to == self_node {
        return Err("handover target must be a different, non-empty node id".to_string());
    }
    let next = ClaimOwner {
        epoch: cur.epoch + 1,
        owner: to.to_string(),
    };
    let subject = format!("claim-owner: handover epoch {} to {to}", next.epoch);
    // Write the successor's copies first: if one fails, this node is still
    // the owner and no epoch has changed anywhere that matters.
    for other in also_write {
        write(other, &next, signer, &subject)?;
    }
    write(store, &next, signer, &subject)?;
    Ok(next)
}

// SCOUT(forgectl-build-output-release-path-safety) EDIT: authorize returns Result<(), Refusal>, so refusing a damaged record
// needs a new variant, e.g. `Unreadable { file: PathBuf, why: String }`, plus its arm in the exhaustive Display
// match below ("claim owner record {file} is unreadable: {why}; repair or remove it").
/// Why a claim attempt was refused by the owner rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// This node's own record names someone else as owner.
    NotOwner { owner: String, epoch: u64 },
    /// A non-owner could not reach the owner, or the owner is not a peer of
    /// this run. Disconnected peers get no new claims.
    OwnerUnreachable { owner: String, epoch: u64 },
    /// The owner's record disagrees with this node's (older or newer epoch,
    /// or a different owner). Sync the plan, or finish the handover.
    EpochMismatch { ours: u64, theirs: u64 },
    /// A reachable peer already records a higher epoch than this node's.
    Superseded { ours: u64, theirs: u64 },
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::NotOwner { owner, epoch } => {
                write!(f, "{owner} owns claims in epoch {epoch}, not this node")
            }
            Refusal::OwnerUnreachable { owner, epoch } => write!(
                f,
                "claim owner {owner} (epoch {epoch}) is unreachable; no new claims until it is"
            ),
            Refusal::EpochMismatch { ours, theirs } => write!(
                f,
                "claim epoch mismatch (this node {ours}, owner's store {theirs}); sync or finish the handover"
            ),
            Refusal::Superseded { ours, theirs } => write!(
                f,
                "claim epoch {ours} is superseded by epoch {theirs}; this node no longer grants"
            ),
        }
    }
}

/// Decide whether `self_node` may claim now. `Ok(())` when no owner is
/// configured, or the rules above allow it. `peers` is the run's explicit
/// `(node id, store)` list.
pub fn authorize(
    store: &Path,
    self_node: &str,
    peers: &[(String, PathBuf)],
) -> Result<(), Refusal> {
    // SCOUT(forgectl-build-output-release-path-safety) EDIT: read now returns Result; an Err (damaged record) must
    // refuse the claim naming the file, not return Ok as if no owner were configured.
    let Some(cur) = read(store) else {
        return Ok(());
    };
    if cur.owner == self_node {
        // The owner grants, unless a reachable peer already knows a later epoch.
        for (_, p) in peers {
            if !plan_git::repo_reachable(p) {
                continue;
            }
            // SCOUT(forgectl-build-output-release-path-safety) EDIT: read now returns Result; an Err from a peer store
            // must refuse (or be reported naming the file), not be skipped as no owner.
            if let Some(theirs) = read(p) {
                if theirs.epoch > cur.epoch {
                    return Err(Refusal::Superseded {
                        ours: cur.epoch,
                        theirs: theirs.epoch,
                    });
                }
            }
        }
        return Ok(());
    }
    let owner_store = peers
        .iter()
        .find(|(id, _)| *id == cur.owner)
        .map(|(_, p)| p)
        .filter(|p| plan_git::repo_reachable(p))
        .ok_or_else(|| Refusal::OwnerUnreachable {
            owner: cur.owner.clone(),
            epoch: cur.epoch,
        })?;
    // SCOUT(forgectl-build-output-release-path-safety) EDIT: read now returns Result; match Ok(Some), Ok(None) and
    // Err, and handle Err as a refusal naming the file, not as no owner.
    match read(owner_store) {
        Some(theirs) if theirs == cur => Ok(()),
        Some(theirs) => Err(Refusal::EpochMismatch {
            ours: cur.epoch,
            theirs: theirs.epoch,
        }),
        None => Err(Refusal::EpochMismatch {
            ours: cur.epoch,
            theirs: 0,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claim_ack::{attempt_claim, ClaimOutcome, ClaimRequest, Peer};
    use crate::plan::test_support::{lock_process_env, scratch_name};

    fn signer() -> crate::node::Signer {
        crate::node::Signer::for_key(Path::new("/nonexistent/claim-owner-test-key"))
    }

    fn store(root: &Path, name: &str) -> PathBuf {
        let s = root.join(format!("{name}.plan"));
        crate::plan::bootstrap(&s).unwrap();
        s
    }

    fn root(name: &str) -> PathBuf {
        let r = std::env::temp_dir().join(scratch_name(name));
        let _ = std::fs::remove_dir_all(&r);
        std::fs::create_dir_all(&r).unwrap();
        r
    }

    fn claim(store: &Path, node: &str, task: &str, peers: &[Peer]) -> ClaimOutcome {
        attempt_claim(&ClaimRequest {
            self_store: store,
            self_node: node,
            agent: "agent",
            task,
            peers,
            now: 100,
            ack_timeout_secs: 5,
            lease_secs: 600,
            holder: None,
        })
        .unwrap()
    }

    fn peer(id: &str, s: &Path) -> Peer {
        Peer {
            node_id: id.into(),
            store: s.to_path_buf(),
        }
    }

    // SCOUT(forgectl-build-output-release-path-safety) TEST: add
    // `fn an_unparseable_claim_owner_record_refuses_rather_than_reading_as_no_owner()`: write a truncated
    // claim-owner/current.yaml, assert read() is Err and claim() is refused; this test's `read(&a).is_none()` becomes
    // `read(&a).unwrap().is_none()`.
    #[test]
    fn no_owner_configured_leaves_claims_unchanged() {
        let _g = lock_process_env();
        let r = root("claim-owner-none");
        let a = store(&r, "a");
        assert!(read(&a).is_none());
        let out = claim(&a, "a", "t", &[]);
        assert!(matches!(out, ClaimOutcome::Held { .. }), "{out:?}");
    }

    #[test]
    fn owner_grants_and_renews() {
        let _g = lock_process_env();
        let r = root("claim-owner-grants");
        let a = store(&r, "a");
        configure(&a, "a", &signer()).unwrap();
        assert!(matches!(
            claim(&a, "a", "t", &[]),
            ClaimOutcome::Held { .. }
        ));
        // Renewal is another attempt by the owner; still granted.
        assert!(matches!(
            claim(&a, "a", "t", &[]),
            ClaimOutcome::Held { .. }
        ));
    }

    #[test]
    fn configure_twice_is_refused() {
        let _g = lock_process_env();
        let r = root("claim-owner-twice");
        let a = store(&r, "a");
        configure(&a, "a", &signer()).unwrap();
        assert!(configure(&a, "b", &signer()).is_err());
        // SCOUT(forgectl-build-output-release-path-safety) TEST: read returns Result; becomes
        // `read(&a).unwrap().unwrap().owner`.
        assert_eq!(read(&a).unwrap().owner, "a");
    }

    #[test]
    fn peer_cannot_claim_when_owner_is_unreachable() {
        let _g = lock_process_env();
        let r = root("claim-owner-partition");
        let a = store(&r, "a");
        let b = store(&r, "b");
        configure(&a, "a", &signer()).unwrap();
        configure(&b, "a", &signer()).unwrap();
        // Reachable owner: b may claim.
        let ok = claim(&b, "b", "t1", &[peer("a", &a)]);
        assert!(matches!(ok, ClaimOutcome::Held { .. }), "{ok:?}");
        // Partition: the owner's store is gone.
        let gone = r.join("missing.plan");
        let out = claim(&b, "b", "t2", &[peer("a", &gone)]);
        assert!(matches!(out, ClaimOutcome::Refused { .. }), "{out:?}");
        // And an owner that is not a peer at all is the same refusal.
        let out = claim(&b, "b", "t3", &[]);
        assert!(matches!(out, ClaimOutcome::Refused { .. }), "{out:?}");
        assert!(
            crate::plan::git::read_ref_blob(&b, &crate::claim_ack::claim_ref("b", "t2")).is_none()
        );
    }

    #[test]
    fn handover_moves_the_owner_and_the_old_owner_refuses() {
        let _g = lock_process_env();
        let r = root("claim-owner-handover");
        let a = store(&r, "a");
        let b = store(&r, "b");
        configure(&a, "a", &signer()).unwrap();
        configure(&b, "a", &signer()).unwrap();
        // Only the owner can hand over.
        assert!(handover(&b, "b", "b", &[], &signer()).is_err());
        let next = handover(&a, "a", "b", std::slice::from_ref(&b), &signer()).unwrap();
        assert_eq!(
            next,
            ClaimOwner {
                epoch: 2,
                owner: "b".into()
            }
        );
        // SCOUT(forgectl-build-output-release-path-safety) TEST: read returns Result; becomes
        // `assert_eq!(read(&b).unwrap(), Some(next.clone()))`.
        assert_eq!(read(&b), Some(next.clone()));
        // The old owner no longer grants alone: without the new owner it is refused.
        let old = claim(&a, "a", "t", &[]);
        assert!(matches!(old, ClaimOutcome::Refused { .. }), "{old:?}");
        // A node still on the old epoch is superseded by the new owner's record.
        write(
            &a,
            &ClaimOwner {
                epoch: 1,
                owner: "a".into(),
            },
            &signer(),
            "test: stale record",
        )
        .unwrap();
        let old = claim(&a, "a", "t", &[peer("b", &b)]);
        assert!(matches!(old, ClaimOutcome::Refused { .. }), "{old:?}");
        write(&a, &next, &signer(), "test: restore").unwrap();
        let new = claim(&b, "b", "t", &[peer("a", &a)]);
        assert!(matches!(new, ClaimOutcome::Held { .. }), "{new:?}");
        // The old owner cannot hand over again.
        assert!(handover(&a, "a", "a2", &[], &signer()).is_err());
    }

    #[test]
    fn stale_owner_that_missed_the_handover_is_superseded() {
        let _g = lock_process_env();
        let r = root("claim-owner-stale");
        let a = store(&r, "a");
        let b = store(&r, "b");
        configure(&a, "a", &signer()).unwrap();
        // b learns of a higher epoch through its own record.
        write(
            &b,
            &ClaimOwner {
                epoch: 2,
                owner: "b".into(),
            },
            &signer(),
            "test",
        )
        .unwrap();
        let out = claim(&a, "a", "t", &[peer("b", &b)]);
        assert!(matches!(out, ClaimOutcome::Refused { .. }), "{out:?}");
    }

    #[test]
    fn epoch_mismatch_with_the_owner_store_refuses_a_peer() {
        let _g = lock_process_env();
        let r = root("claim-owner-mismatch");
        let a = store(&r, "a");
        let b = store(&r, "b");
        configure(&a, "a", &signer()).unwrap();
        configure(&b, "a", &signer()).unwrap();
        handover(&a, "a", "c", &[], &signer()).unwrap();
        // b still records epoch 1 owned by a; a's store now says epoch 2.
        let out = claim(&b, "b", "t", &[peer("a", &a)]);
        assert!(matches!(out, ClaimOutcome::Refused { .. }), "{out:?}");
    }
}
