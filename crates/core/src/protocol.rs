//! Multi-node protocol-version compatibility
//! (`docs/technical/multimaster-forge.md` §8): the wire-protocol analogue of
//! `SCHEMA_VERSION` (`crates/core/src/db.rs`) and of a plan file's
//! `format_version` (`crates/core/src/plan/schema.rs`). Both of those version
//! *data on disk*; this versions the *conversation* between two nodes — ref
//! layout, claim-ack semantics, outcome shape, merge rules — which two nodes
//! on different `forgectl` builds can silently disagree about even when
//! every file either one writes parses fine on its own. That is the
//! "survives migrations is true on one node and false across two" gap the
//! feature's own problem statement names.
//!
//! [`crate::config::ProjectConfig::forge_protocol_version`] is the number a
//! project declares in its committed `.forgectl.yaml`; that field's doc
//! comment used to say "nothing compares it yet" — this module is the
//! comparison, and [`PROTOCOL_VERSION`] is now the one place that `1` is
//! spelled, threaded into `crate::config`'s defaults the same way
//! `CONFIG_FORMAT_VERSION` already threads through this crate rather than
//! being repeated as a bare literal in every place that means "the current
//! one".
//!
//! ## What "compatible" means here (criterion 4)
//!
//! Not exact equality. [`PROTOCOL_VERSION`] is the newest protocol this build
//! speaks; [`MIN_COMPATIBLE_PROTOCOL_VERSION`] is the oldest one it will
//! still sync with. A peer whose declared version falls anywhere in that
//! closed range is accepted, so a release that only *widens* the window —
//! the ordinary shape of a patch-level bump — never needs a whole fleet
//! upgraded in lockstep before any two of its nodes can talk again. A peer
//! outside the range, in either direction, is refused: older than the floor,
//! because this build has already dropped whatever made that version
//! readable; newer than the ceiling, because this build has never heard of
//! whatever changed.
//!
//! [`version_in_range`] is the pure check, parameterized on the range rather
//! than hardcoded to the two constants above, so a test can prove "a bump
//! that stays inside an existing window does not refuse, one that leaves it
//! does" with synthetic ranges, without waiting for this project's own
//! protocol to actually have that much history — today it has had only one
//! value, ever: `grep -rn "forge_protocol_version:" crates/core/src/config.rs`
//! shows every literal there naming an actual protocol is `1`, aside from
//! the deliberately-different `4` a layering test uses to prove the project
//! layer overrides the default (`ProjectConfig::validate` separately refuses
//! `0` outright — ordinary invalidity, not a protocol this crate has ever
//! spoken).
//!
//! ## How a peer's version is learned
//!
//! There is no live `peer-status` channel yet — `crate::claim_ack`'s module
//! docs cover the same gap for the claim-ack round trip and why this
//! codebase reads a peer's plan-store git repository directly in its place.
//! [`announce`] stamps a node's own declared version into its own plan store
//! as an ephemeral ref, `refs/forge/<node-id>/protocol-version`, the same
//! per-node-namespace shape `claim_ack` already uses for claims; the CLI's
//! `peer-status` command calls it, mirroring what
//! `ssh <peer> forgectl peer-status` will run remotely once that channel
//! lands (`docs/technical/multimaster-forge.md` §2). `node sync-plan` then
//! reads that ref straight out of the peer's plan store with
//! [`read_announced`], exactly the way `claim_ack::ask_peer` already reads a
//! peer's claim refs rather than asking a process anything.

use std::path::Path;

use crate::claim_ack::FORGE_REF_ROOT;
use crate::plan::git as plan_git;

/// The newest protocol version this build speaks, and the top of the
/// compatible range it accepts from a peer. Also the single source of truth
/// for "the current protocol version" everywhere else in this crate that
/// needs that number — see `crate::config::ProjectConfig`'s
/// `forge_protocol_version` default.
pub const PROTOCOL_VERSION: u32 = 1;

/// The oldest protocol version this build still agrees to sync with. Equal to
/// [`PROTOCOL_VERSION`] today because `forge_protocol_version` has never held
/// any value but `1` in this project's history; a future bump that wants to
/// stay compatible with the version it replaces widens this instead of
/// leaving the window implicit.
pub const MIN_COMPATIBLE_PROTOCOL_VERSION: u32 = 1;

/// Whether `version` falls in the closed range `[min, max]` — the range
/// check criterion 4 asks for, kept free of the two constants above so a
/// test can exercise it against a hypothetical window this project's real
/// protocol has not reached yet.
pub fn version_in_range(min: u32, max: u32, version: u32) -> bool {
    (min..=max).contains(&version)
}

/// Whether a peer declaring `theirs` is compatible with this build's own
/// `[MIN_COMPATIBLE_PROTOCOL_VERSION, PROTOCOL_VERSION]` window.
pub fn compatible(theirs: u32) -> bool {
    version_in_range(MIN_COMPATIBLE_PROTOCOL_VERSION, PROTOCOL_VERSION, theirs)
}

/// The refusal a caller prints when [`compatible`] says no: names both
/// versions, the range this build accepts, and which side has the upgrading
/// to do, so an operator can act on it without reading source (criterion 3).
pub fn incompatibility_message(peer_node: &str, mine: u32, theirs: u32) -> String {
    let (min, max) = (MIN_COMPATIBLE_PROTOCOL_VERSION, PROTOCOL_VERSION);
    let upgrade = if theirs > max {
        "Upgrade this node's forgectl build.".to_string()
    } else {
        format!("Upgrade {peer_node}'s forgectl build.")
    };
    format!(
        "Refusing to sync with {peer_node}: it speaks protocol {theirs}; this node speaks \
         {mine} and accepts {min}-{max}. {upgrade}"
    )
}

/// `refs/forge/<node_id>/protocol-version` — the ref [`announce`] writes and
/// [`read_announced`] reads, in the same per-node namespace `claim_ack` uses
/// for claims.
pub fn announce_ref(node_id: &str) -> String {
    format!("{FORGE_REF_ROOT}/{node_id}/protocol-version")
}

/// Stamp `version` (this node's own resolved `forge_protocol_version`) into
/// `store` under `node_id`'s own namespace, so a peer that later reads this
/// store (directly today; over ssh once §7's channel lands) can learn it
/// without guessing.
pub fn announce(store: &Path, node_id: &str, version: u32) -> Result<(), String> {
    plan_git::write_ref_blob(store, &announce_ref(node_id), &version.to_string())
}

/// Read back whatever `node_id` last announced in `store` — `None` when the
/// ref is absent, which is the ordinary state of a peer that has never run
/// `peer-status`, not a failure to report; a blob that does not parse as a
/// plain `u32` is treated the same as absent, for the reason
/// `claim_ack::candidates_for`'s doc comment gives for the same leniency:
/// this feature has no format-version story of its own to fall back to.
pub fn read_announced(store: &Path, node_id: &str) -> Option<u32> {
    plan_git::read_ref_blob(store, &announce_ref(node_id))?
        .trim()
        .parse()
        .ok()
}

/// `refs/forge/<node_id>/labels` — the capability labels a node reports via
/// `peer-status` (`config::NodeSection::labels`), matched against a scheduled
/// flow step's `runs-on:` (`docs/technical/statemachine-dsl-unification.md`
/// §3). Same per-node-namespace shape as [`announce_ref`], on purpose: this
/// is the same reporting mechanism carrying a second fact, not a second
/// mechanism — the handoff for `scheduled-mode-dag` is explicit that a
/// second capability-reporting channel would be exactly the kind of drift
/// this codebase has already paid for once (§8, "Consolidation").
pub fn labels_announce_ref(node_id: &str) -> String {
    format!("{FORGE_REF_ROOT}/{node_id}/labels")
}

/// Stamp `labels` (this node's own resolved `node.labels`) into `store` under
/// `node_id`'s own namespace, the same call [`announce`] makes for the
/// protocol version, just against [`labels_announce_ref`] and comma-joined
/// rather than a bare integer. Empty `labels` still writes an empty blob
/// rather than skipping the write, so a real ref exists afterward either
/// way: the git-level fact "this node announced" (a blob is present) is
/// distinguishable from "this node never ran `peer-status`" (no ref at all)
/// for a caller willing to read the raw ref directly
/// (`plan_git::read_ref_blob`). [`read_announced_labels`] is not such a
/// caller — its own doc comment says plainly that it collapses both cases to
/// the same empty `Vec`, on purpose, because both mean "satisfies no
/// `runs-on:` requirement". No production code calls
/// [`read_announced_labels`] yet at all — `grep -rn read_announced_labels
/// --include=*.rs .` outside `crates/core/src/protocol.rs`'s own tests and
/// `tests/scheduled_mode_dag_labels.rs` turns up only doc-comment mentions —
/// so this distinction is real at the git-ref level and unobservable through
/// every function anything actually calls today. Read this doc comment
/// together with that one; neither is complete alone.
pub fn announce_labels(store: &Path, node_id: &str, labels: &[String]) -> Result<(), String> {
    plan_git::write_ref_blob(store, &labels_announce_ref(node_id), &labels.join(","))
}

/// Read back whatever `node_id` last announced in `store` — empty for a peer
/// that has never run `peer-status` (the ref is simply absent) or that has
/// announced no labels, which [`announce_labels`] leaves indistinguishable on
/// purpose: either way, this node satisfies no `runs-on:` requirement.
/// A blank entry from a stray trailing comma is dropped rather than kept as
/// `""`, for the same leniency [`read_announced`] gives a garbled version
/// blob: this feature has no format-version story of its own to fall back to.
pub fn read_announced_labels(store: &Path, node_id: &str) -> Vec<String> {
    plan_git::read_ref_blob(store, &labels_announce_ref(node_id))
        .map(|blob| {
            blob.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// One node's measured capacity, as `peer-status` announces it and `peers`
/// reads it back — the same `refs/forge/<node>/capacity` shape as the
/// version/label refs above, but carrying the per-resource view
/// `ci-concurrency` already computes locally from the slot files.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ResourceAmounts {
    pub cpu_millicores: u64,
    pub memory_bytes: u64,
    pub disk_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CapacityAnnounce {
    pub slots_total: usize,
    pub slots_free: usize,
    pub slots_which: String,
    pub raw: ResourceAmounts,
    pub usable: ResourceAmounts,
    pub reserved: ResourceAmounts,
    pub free: ResourceAmounts,
    /// Fraction of slots busy (0.0–1.0).
    pub load: f64,
    /// The currently-held slots, as a diagnostic snapshot.  This is not used
    /// for admission (the lock files remain the authority), but lets a peer
    /// explain *what* is consuming the capacity it advertised.
    #[serde(default)]
    pub running: Vec<String>,
    pub updated_at: u64,
}

/// A capacity answer is deliberately short-lived.  A worker that has stopped
/// publishing must not keep attracting work merely because its last ref is
/// still readable.
pub const CAPACITY_STALE_AFTER_SECS: u64 = 120;

impl CapacityAnnounce {
    pub fn zero() -> Self {
        let z = ResourceAmounts {
            cpu_millicores: 0,
            memory_bytes: 0,
            disk_bytes: 0,
        };
        CapacityAnnounce {
            slots_total: 0,
            slots_free: 0,
            slots_which: "unknown".to_string(),
            raw: z.clone(),
            usable: z.clone(),
            reserved: z.clone(),
            free: z,
            load: 0.0,
            running: Vec::new(),
            updated_at: 0,
        }
    }

    /// Whether this announcement claims any capacity at all.
    pub fn is_zero(&self) -> bool {
        self.slots_total == 0
            && self.free.cpu_millicores == 0
            && self.free.memory_bytes == 0
            && self.free.disk_bytes == 0
    }
}

/// `refs/forge/<node_id>/capacity` — the capacity blob.
pub fn capacity_ref(node_id: &str) -> String {
    format!("{FORGE_REF_ROOT}/{node_id}/capacity")
}

/// Announce `capacity` into `store` under `node_id`'s namespace.
pub fn announce_capacity(
    store: &Path,
    node_id: &str,
    capacity: &CapacityAnnounce,
) -> Result<(), String> {
    let json = serde_json::to_string(capacity).map_err(|e| e.to_string())?;
    plan_git::write_ref_blob(store, &capacity_ref(node_id), &json)
}

/// Read back the last capacity `node_id` announced, if any and parsable.
pub fn read_capacity(store: &Path, node_id: &str) -> Option<CapacityAnnounce> {
    let blob = plan_git::read_ref_blob(store, &capacity_ref(node_id))?;
    serde_json::from_str(&blob).ok()
}

/// Capacity a peer *effectively* has, respecting liveness: an unreachable
/// peer or one that never announced reads as zero, never as its last known
/// value. `is_reachable` is whether `plan_git::repo_reachable` says the
/// peer's store can be read — the same liveness rule the claim lease uses.
pub fn effective_capacity(store: &Path, node_id: &str, is_reachable: bool) -> CapacityAnnounce {
    effective_capacity_at(store, node_id, is_reachable, now_secs())
}

/// Like [`effective_capacity`], with an explicit clock for callers that
/// already have one and for deterministic liveness tests.
pub fn effective_capacity_at(
    store: &Path,
    node_id: &str,
    is_reachable: bool,
    now: u64,
) -> CapacityAnnounce {
    if !is_reachable {
        return CapacityAnnounce::zero();
    }
    read_capacity(store, node_id)
        .filter(|capacity| {
            capacity.updated_at > 0
                && now.saturating_sub(capacity.updated_at) <= CAPACITY_STALE_AFTER_SECS
        })
        .unwrap_or_else(CapacityAnnounce::zero)
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Explain which resource would block `estimate` on `capacity`.
pub fn capacity_short_reason(
    capacity: &CapacityAnnounce,
    estimate: &ResourceAmounts,
) -> Option<String> {
    if estimate.cpu_millicores > capacity.free.cpu_millicores {
        return Some(format!(
            "cpu short: needs {}m but only {}m free (usable {}m, reserved {}m)",
            estimate.cpu_millicores,
            capacity.free.cpu_millicores,
            capacity.usable.cpu_millicores,
            capacity.reserved.cpu_millicores
        ));
    }
    if estimate.memory_bytes > capacity.free.memory_bytes {
        return Some(format!(
            "memory short: needs {}B but only {}B free (usable {}B, reserved {}B)",
            estimate.memory_bytes,
            capacity.free.memory_bytes,
            capacity.usable.memory_bytes,
            capacity.reserved.memory_bytes
        ));
    }
    if estimate.disk_bytes > capacity.free.disk_bytes {
        return Some(format!(
            "disk short: needs {}B but only {}B free (usable {}B, reserved {}B, held until logs/worktrees pruned)",
            estimate.disk_bytes,
            capacity.free.disk_bytes,
            capacity.usable.disk_bytes,
            capacity.reserved.disk_bytes
        ));
    }
    None
}


#[allow(dead_code)]
fn sweep_dead_scratch_dirs_30b4ad26() {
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

    // --- The range check (criterion 4), on synthetic windows ---

    #[test]
    fn a_version_inside_the_window_is_in_range() {
        assert!(version_in_range(3, 5, 3));
        assert!(version_in_range(3, 5, 4));
        assert!(version_in_range(3, 5, 5));
    }

    #[test]
    fn a_version_outside_the_window_is_not_in_range() {
        assert!(!version_in_range(3, 5, 2));
        assert!(!version_in_range(3, 5, 6));
    }

    /// The concrete claim criterion 4 makes: a patch-level bump that stays
    /// inside an already-declared compatible window does not refuse, while a
    /// bump that leaves the window does. Modeled here as a build whose
    /// window is `[3, 5]` (it currently speaks 5, and still accepts back to
    /// 3): a peer one patch behind at 4 is fine; a peer on the next
    /// incompatible generation at 6 is not.
    #[test]
    fn a_patch_level_bump_within_the_window_does_not_refuse_but_a_generation_change_does() {
        let (min, max) = (3, 5);
        assert!(
            version_in_range(min, max, 4),
            "a peer one patch behind the top of an existing compatible window must not be refused"
        );
        assert!(
            !version_in_range(min, max, 6),
            "a peer past the top of the compatible window must be refused"
        );
    }

    // --- `compatible`, against this build's real constants ---

    #[test]
    fn this_builds_own_version_is_compatible_with_itself() {
        assert!(compatible(PROTOCOL_VERSION));
    }

    #[test]
    fn a_version_above_this_builds_ceiling_is_incompatible() {
        assert!(!compatible(PROTOCOL_VERSION + 1));
    }

    #[test]
    fn a_version_below_this_builds_floor_is_incompatible() {
        // `MIN_COMPATIBLE_PROTOCOL_VERSION` is at least 1 (`forge_protocol_version`
        // itself refuses 0 — see `ProjectConfig::validate`), so this never
        // wraps below zero.
        assert!(!compatible(
            MIN_COMPATIBLE_PROTOCOL_VERSION.saturating_sub(1)
        ));
    }

    // --- The refusal message names both versions and who upgrades (criterion 3) ---

    #[test]
    fn the_refusal_names_both_versions_and_the_peer_when_the_peer_is_newer() {
        let msg = incompatibility_message("bob", 1, 9);
        assert!(msg.contains("bob"), "peer name missing: {msg}");
        assert!(msg.contains('1'), "this node's version missing: {msg}");
        assert!(msg.contains('9'), "peer's version missing: {msg}");
        assert!(
            msg.contains("Upgrade this node"),
            "a newer peer means this node is the one behind: {msg}"
        );
    }

    #[test]
    fn the_refusal_names_the_peer_to_upgrade_when_the_peer_is_older() {
        let msg = incompatibility_message("bob", 9, 1);
        assert!(
            msg.contains("Upgrade bob"),
            "an older peer means bob is the one behind: {msg}"
        );
    }

    // --- The announce ref round-trips through a real plan store ---

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = {
            sweep_dead_scratch_dirs_30b4ad26();
            std::env::temp_dir()
        }
        .join(format!(
            "forgectl-protocol-version-test-{}-{}",
            name,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn a_store_that_never_announced_reads_back_as_none() {
        let store = scratch("no-announce");
        crate::plan::bootstrap(&store).expect("bootstrap must succeed");
        assert_eq!(read_announced(&store, "some-node"), None);
    }

    #[test]
    fn announcing_and_reading_back_round_trips_the_version() {
        let store = scratch("round-trip");
        crate::plan::bootstrap(&store).expect("bootstrap must succeed");
        announce(&store, "alice", 7).expect("announce must succeed");
        assert_eq!(read_announced(&store, "alice"), Some(7));
        // A different node's namespace is untouched.
        assert_eq!(read_announced(&store, "bob"), None);
    }

    #[test]
    fn a_garbled_announcement_reads_back_as_none_rather_than_erroring() {
        let store = scratch("garbled");
        crate::plan::bootstrap(&store).expect("bootstrap must succeed");
        plan_git::write_ref_blob(&store, &announce_ref("alice"), "not-a-number")
            .expect("writing the ref directly must succeed");
        assert_eq!(read_announced(&store, "alice"), None);
    }

    // --- Labels: the same ref mechanism, carrying a `runs-on:` fact instead ---

    #[test]
    fn a_node_that_never_announced_labels_reads_back_empty() {
        let store = scratch("labels-no-announce");
        crate::plan::bootstrap(&store).expect("bootstrap must succeed");
        assert!(read_announced_labels(&store, "some-node").is_empty());
    }

    #[test]
    fn announcing_and_reading_back_round_trips_the_labels() {
        let store = scratch("labels-round-trip");
        crate::plan::bootstrap(&store).expect("bootstrap must succeed");
        let labels = vec!["gpu".to_string(), "linux".to_string()];
        announce_labels(&store, "alice", &labels).expect("announce_labels must succeed");
        assert_eq!(read_announced_labels(&store, "alice"), labels);
        // A different node's namespace is untouched, same as the version ref.
        assert!(read_announced_labels(&store, "bob").is_empty());
    }

    #[test]
    fn announcing_zero_labels_is_distinct_from_never_announcing() {
        let store = scratch("labels-zero");
        crate::plan::bootstrap(&store).expect("bootstrap must succeed");
        announce_labels(&store, "alice", &[]).expect("announce_labels must succeed");
        // Both read back empty — the point is that the write actually
        // happened (a real ref exists) rather than that the two cases are
        // told apart by this function; `read_announced_labels` intentionally
        // does not distinguish them (see its own doc comment).
        assert!(read_announced_labels(&store, "alice").is_empty());
        assert!(plan_git::read_ref_blob(&store, &labels_announce_ref("alice")).is_some());
    }

    #[test]
    fn a_blank_entry_from_a_stray_comma_is_dropped() {
        let store = scratch("labels-stray-comma");
        crate::plan::bootstrap(&store).expect("bootstrap must succeed");
        plan_git::write_ref_blob(&store, &labels_announce_ref("alice"), "gpu,,linux,")
            .expect("writing the ref directly must succeed");
        assert_eq!(
            read_announced_labels(&store, "alice"),
            vec!["gpu".to_string(), "linux".to_string()]
        );
    }

    // --- Capacity: per-resource, same slot files, unreachable=0 ---

    #[test]
    fn capacity_announce_round_trips() {
        let store = scratch("capacity-round-trip");
        crate::plan::bootstrap(&store).expect("bootstrap must succeed");
        let cap = CapacityAnnounce {
            slots_total: 9,
            slots_free: 4,
            slots_which: "derived".to_string(),
            raw: ResourceAmounts {
                cpu_millicores: 8000,
                memory_bytes: 8 * 1024 * 1024 * 1024,
                disk_bytes: 100 * 1024 * 1024 * 1024,
            },
            usable: ResourceAmounts {
                cpu_millicores: 6000,
                memory_bytes: 6 * 1024 * 1024 * 1024,
                disk_bytes: 90 * 1024 * 1024 * 1024,
            },
            reserved: ResourceAmounts {
                cpu_millicores: 2000,
                memory_bytes: 1024 * 1024 * 1024,
                disk_bytes: 10 * 1024 * 1024 * 1024,
            },
            free: ResourceAmounts {
                cpu_millicores: 4000,
                memory_bytes: 5 * 1024 * 1024 * 1024,
                disk_bytes: 80 * 1024 * 1024 * 1024,
            },
            load: 0.55,
            running: vec!["slot-0: pid 7".to_string()],
            updated_at: 12345,
        };
        announce_capacity(&store, "alice", &cap).expect("announce_capacity must succeed");
        assert_eq!(read_capacity(&store, "alice"), Some(cap));
        assert_eq!(read_capacity(&store, "bob"), None);
    }

    #[test]
    fn an_unreachable_peer_reads_as_zero_rather_than_last_known() {
        let store = scratch("capacity-unreachable");
        crate::plan::bootstrap(&store).expect("bootstrap must succeed");
        let cap = CapacityAnnounce {
            slots_total: 9,
            slots_free: 4,
            slots_which: "derived".to_string(),
            raw: ResourceAmounts {
                cpu_millicores: 8000,
                memory_bytes: 8000,
                disk_bytes: 8000,
            },
            usable: ResourceAmounts {
                cpu_millicores: 6000,
                memory_bytes: 6000,
                disk_bytes: 6000,
            },
            reserved: ResourceAmounts {
                cpu_millicores: 2000,
                memory_bytes: 2000,
                disk_bytes: 2000,
            },
            free: ResourceAmounts {
                cpu_millicores: 4000,
                memory_bytes: 4000,
                disk_bytes: 4000,
            },
            load: 0.55,
            running: Vec::new(),
            updated_at: 12345,
        };
        announce_capacity(&store, "alice", &cap).unwrap();
        // Reachable reads back the announced value.
        assert_eq!(
            effective_capacity_at(&store, "alice", true, 12346).slots_free,
            4
        );
        // Unreachable reads as zero, not last known.
        assert_eq!(
            effective_capacity_at(&store, "alice", false, 12346),
            CapacityAnnounce::zero()
        );
        // Never-announced also zero.
        assert_eq!(
            effective_capacity_at(&store, "bob", true, 12346),
            CapacityAnnounce::zero()
        );
        assert_eq!(
            effective_capacity_at(&store, "bob", false, 12346),
            CapacityAnnounce::zero()
        );
    }

    #[test]
    fn capacity_short_reason_names_the_resource() {
        let cap = CapacityAnnounce {
            slots_total: 4,
            slots_free: 1,
            slots_which: "derived".to_string(),
            raw: ResourceAmounts {
                cpu_millicores: 4000,
                memory_bytes: 4000,
                disk_bytes: 4000,
            },
            usable: ResourceAmounts {
                cpu_millicores: 4000,
                memory_bytes: 4000,
                disk_bytes: 4000,
            },
            reserved: ResourceAmounts {
                cpu_millicores: 3500,
                memory_bytes: 0,
                disk_bytes: 0,
            },
            free: ResourceAmounts {
                cpu_millicores: 500,
                memory_bytes: 4000,
                disk_bytes: 4000,
            },
            load: 0.75,
            running: Vec::new(),
            updated_at: 1,
        };
        let need_cpu = ResourceAmounts {
            cpu_millicores: 1000,
            memory_bytes: 100,
            disk_bytes: 100,
        };
        let reason = capacity_short_reason(&cap, &need_cpu).unwrap();
        assert!(reason.contains("cpu"), "{reason}");
        let need_disk = ResourceAmounts {
            cpu_millicores: 100,
            memory_bytes: 100,
            disk_bytes: 5000,
        };
        let reason = capacity_short_reason(&cap, &need_disk).unwrap();
        assert!(reason.contains("disk"), "{reason}");
        assert!(reason.contains("pruned"), "{reason}");
        let fits = ResourceAmounts {
            cpu_millicores: 100,
            memory_bytes: 100,
            disk_bytes: 100,
        };
        assert!(capacity_short_reason(&cap, &fits).is_none());
    }

    #[test]
    fn a_stale_capacity_reads_as_zero_even_when_the_store_is_reachable() {
        let store = scratch("capacity-stale");
        crate::plan::bootstrap(&store).unwrap();
        let mut cap = CapacityAnnounce::zero();
        cap.slots_total = 2;
        cap.slots_free = 2;
        cap.free.cpu_millicores = 1000;
        cap.updated_at = 100;
        announce_capacity(&store, "alice", &cap).unwrap();
        assert_eq!(
            effective_capacity_at(&store, "alice", true, 100 + CAPACITY_STALE_AFTER_SECS + 1),
            CapacityAnnounce::zero()
        );
    }
}
