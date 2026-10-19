//! The fleet roster: `peers/<node-id>.yaml` in the plan repo.
//!
//! `docs/technical/multimaster-forge.md` §7: "The joiner is committed to
//! `peers/<node-id>.yaml` in the plan repo; the roster syncs like any file,
//! so every node learns the newcomer." This module is only the *roster*
//! half of that sentence — a roster entry is an ordinary tracked file,
//! committed the ordinary way, so "gossip" needs no protocol of its own: it
//! is whatever git sync already does with any other file in the store.
//! Turning a learned entry into an actual `authorized_keys` line ("...and
//! authorizes it without a second human step") is `crate::access::reconcile`'s
//! job, not this module's, and — see that module's docs — it still costs
//! one real `node reconcile-keys` step on every node besides the one that
//! ran `pair`/`join`/`remove`. Nothing here opens a connection to a peer;
//! [`crate::pairing`] is the module that admits one, and calls back into
//! [`write_entry`] once it has.
//!
//! **Bootstrap seeds are not the roster.** `.forgectl.yaml`'s `peers:` list
//! (see `crate::config::ProjectConfig::peers`) is "enough to find the fleet
//! from a fresh clone", spelled `<node-id>=<location>` — the same convention
//! `crate::claim_ack::Peer`'s `--peer` flag already uses, reused rather than
//! reinvented. [`classify_seed`] is the "known_hosts" check §7 asks for: a
//! seed naming a node id the roster has never heard of is refused.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::plan::git as plan_git;
use crate::plan::yaml;

/// Where roster entries live, relative to the plan checkout's root.
pub const PEERS_DIR: &str = "peers";

/// One node's entry in the fleet roster — what `peers/<id>.yaml` holds.
///
/// Deliberately not [`crate::node::NodeIdentity`]: that type carries this
/// *node's* private key path, which has no business leaving this host, let
/// alone being committed to a git repository every peer clones.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RosterEntry {
    /// The node id — this entry's key's fingerprint, and the file's own name
    /// (`peers/<id>.yaml`). Carried in the body too, so a roster entry reads
    /// as a complete record on its own, independent of how it is filed.
    pub id: String,
    /// Human alias, `vm-b`. An alias, never the id — see `crate::node`.
    #[serde(default)]
    pub label: String,
    /// Where this node can be reached for ongoing sync. Opaque to this
    /// module: whatever `join --code`/`--unattended` was given, or the
    /// pairing node's local plan-store path in the multinode harness.
    pub url: String,
    /// The public key line — `ssh-ed25519 AAAA... comment` — exactly as it
    /// would appear in a peer's `authorized_keys`.
    pub pubkey: String,
}

fn peer_file_name(id: &str) -> String {
    format!("{id}.yaml")
}

/// `peers/<id>.yaml`, relative to the plan checkout.
pub fn peer_file_rel(id: &str) -> String {
    format!("{PEERS_DIR}/{}", peer_file_name(id))
}

fn peer_file_abs(store: &Path, id: &str) -> PathBuf {
    store.join(PEERS_DIR).join(peer_file_name(id))
}

/// Read one roster entry straight off disk, without asking git anything —
/// the roster is checked out, not stashed in a ref, so a plain read is
/// already consistent with whatever commit `HEAD` is on.
pub fn read_entry(store: &Path, id: &str) -> Option<RosterEntry> {
    let text = std::fs::read_to_string(peer_file_abs(store, id)).ok()?;
    yaml::parse(&text).ok()
}

/// Every roster entry in `store`, sorted by node id so two reads of an
/// unchanged roster always compare equal and print in the same order.
pub fn list(store: &Path) -> Vec<RosterEntry> {
    let dir = store.join(PEERS_DIR);
    let Ok(read_dir) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut entries: Vec<RosterEntry> = read_dir
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let path = e.path();
            if path.extension().and_then(|x| x.to_str()) != Some("yaml") {
                return None;
            }
            let text = std::fs::read_to_string(&path).ok()?;
            yaml::parse(&text).ok()
        })
        .collect();
    entries.sort_by(|a, b| a.id.cmp(&b.id));
    entries
}

/// Write (or overwrite) `entry` and commit it, unless the roster already
/// holds exactly this record — `join`/`pair` call this on every admission,
/// including a retried one, and a retry must not grow the plan repo's
/// history with an identical commit each time.
///
/// Signed with `signer` when this node has a key, the same as every other
/// plan-repo commit (`crate::node::Signer`) — attribution, not defense; see
/// that module's docs.
pub fn write_entry(
    store: &Path,
    entry: &RosterEntry,
    signer: &crate::node::Signer,
    subject: &str,
) -> Result<(), String> {
    // Held across the read-check-write-commit sequence, the same span
    // `crate::plan::save` holds it for: a roster commit and a `db.save`
    // share one working tree and one git index, so a write here that ran
    // unlocked could interleave with a concurrent save's own `add`/`commit`
    // and corrupt either's staged changes.
    let _guard = hold_write_lock(store)?;
    ensure_live_checkout(store)?;
    if read_entry(store, &entry.id).as_ref() == Some(entry) {
        return Ok(());
    }
    let dir = store.join(PEERS_DIR);
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("could not create {}: {e}", dir.display()))?;
    let text = yaml::emit(entry)?;
    let abs = peer_file_abs(store, &entry.id);
    std::fs::write(&abs, text).map_err(|e| format!("could not write {}: {e}", abs.display()))?;
    commit(store, &peer_file_rel(&entry.id), signer, subject)
}

/// [`crate::plan::lock::hold`], with its refusal flattened to a plain
/// message — every caller here already returns `Result<_, String>`.
pub(crate) fn hold_write_lock(store: &Path) -> Result<crate::plan::lock::PlanLock, String> {
    crate::plan::lock::hold(store).map_err(|e| match e {
        crate::plan::lock::Refusal::Busy(m) | crate::plan::lock::Refusal::Broken(m) => m,
    })
}

/// Bootstrap `store` if it is not already a live checkout — the same guard
/// `crate::plan::save` applies before it writes anything, needed here for
/// the same reason: a caller may reach `pair`/`join`/`remove` against a
/// store nothing has saved to yet (a fresh `--db` that only ran `node
/// init`), and a roster commit is as much a write to the plan repo as a
/// feature save is.
pub(crate) fn ensure_live_checkout(store: &Path) -> Result<(), String> {
    if crate::plan::is_live_checkout(store) {
        return Ok(());
    }
    crate::plan::bootstrap(store)?;
    Ok(())
}

/// Delete `id`'s roster entry and commit the removal — revocation, per §7:
/// "revocation is removing the roster entry". Returns `false` when there was
/// no entry to remove, which is not an error: removing an id twice is
/// idempotent the same way `crate::plan::git::delete_ref` is.
pub fn remove_entry(
    store: &Path,
    id: &str,
    signer: &crate::node::Signer,
    subject: &str,
) -> Result<bool, String> {
    let _guard = hold_write_lock(store)?;
    ensure_live_checkout(store)?;
    let abs = peer_file_abs(store, id);
    if !abs.is_file() {
        return Ok(false);
    }
    let rel = peer_file_rel(id);
    let rm = plan_git::run(store, &["rm", "--quiet", "--", &rel]);
    if !rm.ok {
        return Err(format!("git rm {rel} failed: {}", rm.stderr.trim()));
    }
    commit(store, &rel, signer, subject)?;
    Ok(true)
}

/// `git add <rel> && git commit`, signed, skipping the commit when the add
/// left nothing staged — the same "nothing changed" shape
/// `crate::plan::mod::save` treats as success rather than as an empty commit.
pub(crate) fn commit(
    store: &Path,
    rel: &str,
    signer: &crate::node::Signer,
    subject: &str,
) -> Result<(), String> {
    // `git rm` above already staged the deletion; a write needs its own `add`.
    if store.join(rel).is_file() {
        let add = plan_git::run(store, &["add", "--", rel]);
        if !add.ok {
            return Err(format!("git add {rel} failed: {}", add.stderr.trim()));
        }
    }
    let staged = plan_git::run(store, &["diff", "--cached", "--quiet"]);
    if staged.ok {
        // Exit 0 from `diff --quiet` means no difference — nothing staged.
        return Ok(());
    }
    let mut args: Vec<&str> = signer.git_options();
    args.push("commit");
    args.push("--quiet");
    if let Some(flag) = signer.commit_tree_flag() {
        args.push(flag);
    }
    args.push("-m");
    args.push(subject);
    let commit = plan_git::run(store, &args);
    if !commit.ok {
        return Err(format!(
            "git commit -m {subject:?} failed: {}",
            commit.stderr.trim()
        ));
    }
    Ok(())
}

/// A bootstrap seed named a node id the roster does not hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeedRefusal {
    /// Not `<node-id>=<location>` at all.
    Malformed(String),
    /// Well-formed, but `id` is not in the roster — "a URL whose key is not
    /// in the roster is refused, like an unknown `known_hosts` entry" (§7).
    NotInRoster { id: String, location: String },
}

impl std::fmt::Display for SeedRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SeedRefusal::Malformed(reason) => write!(f, "{reason}"),
            SeedRefusal::NotInRoster { id, location } => write!(
                f,
                "refused: {id} (seed {location}) is not in the roster — pair with it first"
            ),
        }
    }
}

/// Parse one `.forgectl.yaml` bootstrap seed as `<node-id>=<location>` (the
/// convention `crate::claim_ack`'s `--peer` flag already uses) and check it
/// against the roster committed in `store`.
///
/// `Ok((id, location))` only when the seed is well-formed *and* the roster
/// already has that id — a fresh clone gets the whole roster for free
/// (§7's "the roster syncs like any file"), so this never has to contact
/// anything to answer.
pub fn classify_seed(store: &Path, seed: &str) -> Result<(String, String), SeedRefusal> {
    let (id, location) = seed.split_once('=').ok_or_else(|| {
        SeedRefusal::Malformed(format!("seed {seed:?} is not `<node-id>=<location>`"))
    })?;
    if id.is_empty() || location.is_empty() {
        return Err(SeedRefusal::Malformed(format!(
            "seed {seed:?} is not `<node-id>=<location>` (empty id or location)"
        )));
    }
    if read_entry(store, id).is_some() {
        Ok((id.to_string(), location.to_string()))
    } else {
        Err(SeedRefusal::NotInRoster {
            id: id.to_string(),
            location: location.to_string(),
        })
    }
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_99af38f6() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.contains("forge")
            && !name_str.contains("workctl")
            && !name_str.contains("trunk")
        {
            continue;
        }

        let mut belongs_to_us = false;
        let mut has_pid = false;
        let mut all_pids_dead = true;

        for part in name_str.split(|c: char| !c.is_ascii_digit()) {
            if part.is_empty() {
                continue;
            }
            if let Ok(pid) = part.parse::<u32>() {
                has_pid = true;
                if pid == std::process::id() {
                    belongs_to_us = true;
                }
                #[cfg(unix)]
                if pid > 1 && std::path::Path::new(&format!("/proc/{pid}")).exists() {
                    all_pids_dead = false;
                }
            }
        }
        if has_pid && !belongs_to_us && all_pids_dead {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = {
            sweep_dead_scratch_dirs_99af38f6();
            std::env::temp_dir()
        }
        .join(crate::plan::test_support::scratch_name(name));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn bootstrapped_store(name: &str) -> PathBuf {
        let root = scratch(name);
        let store = root.join("proj.plan");
        crate::plan::bootstrap(&store).unwrap();
        store
    }

    fn entry(id: &str) -> RosterEntry {
        RosterEntry {
            id: id.to_string(),
            label: "vm-b".to_string(),
            url: "127.0.0.1:9".to_string(),
            pubkey: "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBBB alice".to_string(),
        }
    }

    #[test]
    fn write_then_read_round_trips() {
        let store = bootstrapped_store("roster-round-trip");
        let e = entry("aa11");
        write_entry(&store, &e, &crate::node::Signer::default(), "admit aa11").unwrap();
        assert_eq!(read_entry(&store, "aa11"), Some(e));
        assert_eq!(list(&store).len(), 1);
    }

    #[test]
    fn writing_the_same_entry_twice_makes_one_commit() {
        let store = bootstrapped_store("roster-idempotent");
        let e = entry("bb22");
        let signer = crate::node::Signer::default();
        write_entry(&store, &e, &signer, "admit bb22").unwrap();
        let before = plan_git::output(&store, &["rev-list", "--count", "HEAD"]).unwrap();
        write_entry(&store, &e, &signer, "admit bb22").unwrap();
        let after = plan_git::output(&store, &["rev-list", "--count", "HEAD"]).unwrap();
        assert_eq!(before, after, "a repeat admission must not add a commit");
    }

    #[test]
    fn remove_entry_deletes_and_is_idempotent() {
        let store = bootstrapped_store("roster-remove");
        let signer = crate::node::Signer::default();
        let e = entry("cc33");
        write_entry(&store, &e, &signer, "admit cc33").unwrap();
        assert!(remove_entry(&store, "cc33", &signer, "revoke cc33").unwrap());
        assert_eq!(read_entry(&store, "cc33"), None);
        // Removing an id already gone is `Ok(false)`, not an error.
        assert!(!remove_entry(&store, "cc33", &signer, "revoke cc33 again").unwrap());
    }

    #[test]
    fn classify_seed_accepts_a_known_id_and_refuses_an_unknown_one() {
        let store = bootstrapped_store("roster-seeds");
        let signer = crate::node::Signer::default();
        write_entry(&store, &entry("dd44"), &signer, "admit dd44").unwrap();

        assert_eq!(
            classify_seed(&store, "dd44=forge@bob:/srv/forge/ctl"),
            Ok(("dd44".to_string(), "forge@bob:/srv/forge/ctl".to_string()))
        );
        assert_eq!(
            classify_seed(&store, "ee55=forge@mallory:/srv/forge/ctl"),
            Err(SeedRefusal::NotInRoster {
                id: "ee55".to_string(),
                location: "forge@mallory:/srv/forge/ctl".to_string(),
            })
        );
        assert!(matches!(
            classify_seed(&store, "no-equals-sign"),
            Err(SeedRefusal::Malformed(_))
        ));
    }
}
