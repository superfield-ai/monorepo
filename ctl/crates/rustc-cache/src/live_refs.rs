//! Freeing the store by reference, and who may warm it. Hero Pass candidate
//! (`docs/prototypes/forge-hero-pass/README.md`).
//!
//! The wrapper does not call this module. Eviction stays `evict`'s size budget, least recently used. Nothing here
//! removes an entry. Each block names its feature of `docs/prototypes/forge-prototype-plan.md` section 6. Those
//! ids are not filed in the plan store.

use std::collections::BTreeSet;
use std::fmt;
use std::path::Path;

/// Why the store cannot do what a hosted forge asks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveRefsUnsupported {
    /// The store records an entry's last use, and not the commits whose builds used it.
    NoEntryToCommitIndex,
    /// The caller named no trunk commit, so every entry would look dead.
    NoTrunkCommit,
    /// Only a clean tree at trunk's commit writes the store, in its own warm build
    /// (`docs/technical/rustc-cache.md`). Warming from a landed candidate's build changes that rule.
    WarmRuleNotChanged,
    /// A ticket's or a candidate's build never writes the shared store.
    NotATrunkBuild,
}

impl fmt::Display for LiveRefsUnsupported {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            LiveRefsUnsupported::NoEntryToCommitIndex => {
                "the store keeps no index from an entry to the commits that used it, so it frees by size only"
            }
            LiveRefsUnsupported::NoTrunkCommit => {
                "no trunk commit was named, so no entry can be called dead"
            }
            LiveRefsUnsupported::WarmRuleNotChanged => {
                "only a clean tree at trunk's commit writes the store, in its own warm build"
            }
            LiveRefsUnsupported::NotATrunkBuild => {
                "a ticket's or a candidate's build never writes the shared store"
            }
        })
    }
}

impl std::error::Error for LiveRefsUnsupported {}

// Plan: rustc-cache-free-by-reference (forge plan §4.7 item 7, §5 ctl)
// Intent: an entry no live commit uses is freed, and an entry a live commit uses is never freed by age.
// Approach: each build records the keys it restored or stored under its commit. The forge supplies the live
//           commits (trunk, open tickets, queued candidates), and the evictor frees the rest. `events.log` cannot
//           stand in for that record: its lines name a crate and a process, not a key and a commit.
// Status: `stored_keys` and `sort_by_reference` are implemented and untested. They read and compute only, over an
//         index the caller supplies. No build writes that index, so `free_by_reference` always refuses.
//         `evict::evict` is unchanged.
/// The commits whose entries must stay.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LiveCommits {
    pub trunk: String,
    pub open_tickets: BTreeSet<String>,
    pub queued_candidates: BTreeSet<String>,
}

impl LiveCommits {
    fn holds(&self, commit: &str) -> bool {
        self.trunk == commit
            || self.open_tickets.contains(commit)
            || self.queued_candidates.contains(commit)
    }
}

/// The keys one build restored or stored, under the commit it built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildUse {
    pub commit: String,
    pub keys: BTreeSet<String>,
}

/// The stored keys, by what the live commits say about them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ByReference {
    /// A live commit's build used it. It must stay.
    pub live: BTreeSet<String>,
    /// Builds used it, and none of their commits is live.
    pub dead: BTreeSet<String>,
    /// No recorded build used it. It must stay: a missing record is not proof of disuse.
    pub unrecorded: BTreeSet<String>,
}

/// The keys the store holds, read from its entry directories.
pub fn stored_keys(store: &Path) -> BTreeSet<String> {
    crate::evict::entries(store)
        .iter()
        .filter_map(|e| Some(e.dir.file_name()?.to_str()?.to_string()))
        .collect()
}

/// Sort `stored` by whether a live commit's build used each key. It removes nothing.
pub fn sort_by_reference(
    stored: &BTreeSet<String>,
    uses: &[BuildUse],
    live: &LiveCommits,
) -> Result<ByReference, LiveRefsUnsupported> {
    if live.trunk.is_empty() {
        return Err(LiveRefsUnsupported::NoTrunkCommit);
    }
    let mut out = ByReference::default();
    for key in stored {
        let mut users = uses.iter().filter(|u| u.keys.contains(key)).peekable();
        let side = if users.peek().is_none() {
            &mut out.unrecorded
        } else if users.any(|u| live.holds(&u.commit)) {
            &mut out.live
        } else {
            &mut out.dead
        };
        side.insert(key.clone());
    }
    Ok(out)
}

/// Free every entry no live commit uses. Always refused.
pub fn free_by_reference(_store: &Path, _live: &LiveCommits) -> Result<u64, LiveRefsUnsupported> {
    Err(LiveRefsUnsupported::NoEntryToCommitIndex)
}

// Plan: rustc-cache-warm-from-landed-candidate (forge plan §4.7 items 4 and 5, §5 ctl)
// Intent: only trunk code writes the shared store, and a landed candidate's own build could be that write.
// Approach: the wrapper learns the build's source from the job, never from the code it compiles. A landed
//           candidate is the tree trunk now names, so its build could stand as the warm build. The build ran
//           before the landing, so its entries wait in the job's scratch store until the landing is known.
// Status: refuses. `may_write_store` admits only the rule in force today. It is a statement of that rule and
//         guards nothing: the wrapper does not read it.
/// Where a build's code came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildSource {
    /// A separate build of a clean tree at trunk's commit.
    CleanTrunkWarm,
    /// The build that tested a candidate, after that candidate landed.
    LandedCandidate,
    /// A ticket's commit, or a candidate that has not landed.
    Ticket,
}

/// Whether a build from `source` may write the shared store under the rule in force.
pub fn may_write_store(source: BuildSource) -> Result<(), LiveRefsUnsupported> {
    match source {
        BuildSource::CleanTrunkWarm => Ok(()),
        BuildSource::LandedCandidate => Err(LiveRefsUnsupported::WarmRuleNotChanged),
        BuildSource::Ticket => Err(LiveRefsUnsupported::NotATrunkBuild),
    }
}
