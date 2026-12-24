//! Freeing the store by reference (`rustc-cache-free-by-reference`,
//! docs/technical/rustc-cache.md "Freed by reference").
//!
//! The caller names the commits that are alive. An entry is freed when every
//! use of it is known ([`crate::uses`]) and none of them is a live commit's.
//! Age never frees an entry here. The size budget ([`crate::evict`]) stays the
//! outer limit and still removes the least recently used entries.

// Plan: rustc-cache-free-by-reference (forge plan section 4.7 item 7, section 5 ctl)
// Status: implemented, compile only, untested (Hero Pass mode). It runs only when a caller asks for `free` by name.
//         The feature id is not filed in the plan store. The
//         caller of `free` on a hosted store is Platform's (`platform-forge-build-store`), `platform/src/forge_store.rs`.

use std::collections::BTreeSet;
use std::fmt;
use std::path::Path;

use crate::{evict, uses, warm};

/// Why nothing was freed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveRefsRefused {
    /// The caller named no trunk commit, so every entry would look dead.
    NoTrunkCommit,
    /// A live commit is not a full object id, so no record can match it.
    NotACommit(String),
    /// These live commits have no recorded build here. What they use is
    /// unknown, so no entry can be called dead.
    UnrecordedCommits(Vec<String>),
    /// These builds of live commits have not reported what they used.
    UnsettledBuilds(Vec<String>),
    /// The store's build records cannot be read.
    Unreadable(String),
}

impl fmt::Display for LiveRefsRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LiveRefsRefused::NoTrunkCommit => {
                f.write_str("no trunk commit was named, so no entry can be called dead")
            }
            LiveRefsRefused::NotACommit(c) => write!(
                f,
                "{c:?} is not a full commit id (40 or 64 lowercase hex digits)"
            ),
            LiveRefsRefused::UnrecordedCommits(c) => write!(
                f,
                "no build of these live commits recorded what it used: {}. Build them with {} set, \
                 or name each one that was never built as never built",
                c.join(", "),
                uses::COMMIT_ENV
            ),
            LiveRefsRefused::UnsettledBuilds(b) => write!(
                f,
                "these builds of live commits are not closed, so what they used is unknown: {}",
                b.join(", ")
            ),
            LiveRefsRefused::Unreadable(why) => {
                write!(f, "the build records are unreadable: {why}")
            }
        }
    }
}

impl std::error::Error for LiveRefsRefused {}

/// The commits whose entries must stay.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LiveCommits {
    pub trunk: String,
    pub open_tickets: BTreeSet<String>,
    pub queued_candidates: BTreeSet<String>,
    /// Live commits the caller knows no build ever compiled. They use
    /// nothing yet, so they do not stop a pass. Trunk cannot be one.
    pub never_built: BTreeSet<String>,
}

impl LiveCommits {
    fn all(&self) -> BTreeSet<&String> {
        std::iter::once(&self.trunk)
            .chain(&self.open_tickets)
            .chain(&self.queued_candidates)
            .chain(&self.never_built)
            .collect()
    }

    /// Every live commit, once each has a complete record in `store`.
    fn checked(&self, store: &Path) -> Result<BTreeSet<&String>, LiveRefsRefused> {
        if self.trunk.is_empty() {
            return Err(LiveRefsRefused::NoTrunkCommit);
        }
        let all = self.all();
        if let Some(bad) = all.iter().find(|c| !uses::is_commit(c)) {
            return Err(LiveRefsRefused::NotACommit(bad.to_string()));
        }
        let unsettled = warm::unsettled_builds(store)
            .map_err(LiveRefsRefused::Unreadable)?
            .into_iter()
            .filter(|(_, commit)| all.contains(commit))
            .map(|(id, _)| id)
            .collect::<Vec<_>>();
        if !unsettled.is_empty() {
            return Err(LiveRefsRefused::UnsettledBuilds(unsettled));
        }
        let unrecorded: Vec<String> = all
            .iter()
            .filter(|c| **c == &self.trunk || !self.never_built.contains(**c))
            .filter(|c| !uses::has_commit(store, c))
            .map(|c| c.to_string())
            .collect();
        if !unrecorded.is_empty() {
            return Err(LiveRefsRefused::UnrecordedCommits(unrecorded));
        }
        Ok(all)
    }
}

/// What one pass did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Freed {
    pub freed: u64,
    pub freed_bytes: u64,
    /// Kept: a live commit's build used it.
    pub live: u64,
    /// Kept: some use of it is unknown. Only the size budget removes these.
    pub unknown: u64,
}

/// Free every entry whose uses are all known and none of them live.
pub fn free_by_reference(store: &Path, live: &LiveCommits) -> Result<Freed, LiveRefsRefused> {
    let live = live.checked(store)?;
    let mut out = Freed::default();
    for (n, entry) in evict::entries(store).into_iter().enumerate() {
        let key = entry.dir.file_name().and_then(|k| k.to_str());
        // The lock is what makes the answer still true at the rename.
        let guard = key
            .filter(|k| uses::is_key(k))
            .and_then(|k| Some((k, uses::lock(store, k).ok()?)));
        let Some((key, guard)) = guard else {
            out.unknown += 1;
            continue;
        };
        match uses::known_commits(store, key) {
            None => out.unknown += 1,
            Some(commits) if commits.iter().any(|c| live.contains(c)) => out.live += 1,
            Some(_) => {
                if let Some(gone) = evict::take_out(store, &entry, "unreferenced", n) {
                    uses::forget(store, key);
                    drop(guard);
                    evict::remove_tree(&gone);
                    out.freed += 1;
                    out.freed_bytes += entry.bytes;
                }
            }
        }
    }
    Ok(out)
}
