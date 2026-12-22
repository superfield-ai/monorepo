//! Freeing the store by reference, and who may warm it. Hero Pass scaffold
//! (`docs/prototypes/forge-hero-pass/README.md`).
//!
//! The wrapper does not call this module. Eviction stays `evict`'s size budget, least recently used. Nothing
//! here reads or removes an entry.

use std::collections::BTreeSet;
use std::fmt;

/// Why the store cannot do what a hosted forge asks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveRefsUnsupported {
    /// The store records an entry's last use, and not the commits whose builds used it.
    NoEntryToCommitIndex,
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

// Plan: docs/prototypes/forge-prototype-plan.md §5 ctl row 8, first half (the rustc store freed by
//       reference); §4.7, item 7
// Intent: an entry no live commit uses is freed, and an entry a live commit uses is never freed by age.
// Approach: each build records the keys it restored or stored under its commit. The forge supplies the live
//           commits (trunk, open tickets, queued candidates), and the evictor frees the rest.
// Status: proposed scaffold; not yet implemented. The store holds no such record, so `free_by_reference`
//         always refuses. `evict::evict` is unchanged.
/// The commits whose entries must stay.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LiveCommits {
    pub trunk: String,
    pub open_tickets: BTreeSet<String>,
    pub queued_candidates: BTreeSet<String>,
}

/// The keys that may be freed because no live commit uses them. Always refused.
pub fn free_by_reference(_live: &LiveCommits) -> Result<BTreeSet<String>, LiveRefsUnsupported> {
    Err(LiveRefsUnsupported::NoEntryToCommitIndex)
}

// Plan: docs/prototypes/forge-prototype-plan.md §5 ctl row 8, second half (warmed from a landed candidate's
//       build); §4.7, items 4 and 5
// Intent: only trunk code writes the shared store, and a landed candidate's own build could be that write.
// Approach: the wrapper learns the build's source from the job, never from the code it compiles. A landed
//           candidate is the tree trunk now names, so its build could stand as the warm build.
// Status: proposed scaffold; not yet implemented. `may_write_store` admits only the rule in force today.
//         It is a statement of that rule and guards nothing: the wrapper does not read it.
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
