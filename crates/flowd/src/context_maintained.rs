//! The maintained-projection dispatcher hosted in flowd
//! (`ctx-maintained-projections`, `docs/contextctl/architecture.md` §§5, 9.2, 13).
//!
//! The dispatcher owns maintained heads and refreshes them on [`Dispatcher::tick`]
//! through [`contextctl::maintained::refresh_at`]. It is never on the read path:
//! [`Dispatcher::read`] pins a snapshot and validates the head's certificate
//! itself, so a paused or lagging dispatcher makes a head stale, never falsely
//! current. Curator edits go through [`Dispatcher::curate`], the same atomic
//! typed apply the executor's patches use, so neither overwrites the other.
//!
//! A dispatcher only exists once [`prerequisites`] holds: dependency checking
//! and immediate withdrawal are wired in this build, and a supported consumer
//! other than workctl must be named.

use contextctl::freshness::{pin, Freshness, FreshnessError};
use contextctl::maintained::{
    refresh_at, serve, Changes, Delta, Enabled, MaintainedState, Missing, NotMaintained, Outcome,
    Prerequisites, Selector,
};
use contextctl::schema::ProjectionLifecycle;
use contextctl::store::NamespaceStore;
use contextctl::template::{apply, Context, Patch, Projection, Rejection, TemplateDef};
use std::collections::BTreeMap;

/// The prerequisites as this build provides them. Dependency checking is
/// [`contextctl::freshness::validate`] on every read here and in
/// `context_publication`; immediate withdrawal is the purge barrier
/// `context_purge` commits before it acknowledges. A consumer is real only when
/// one is named and it is not workctl.
pub fn prerequisites(consumer: Option<&str>) -> Prerequisites {
    Prerequisites {
        dependency_checking: true,
        immediate_withdrawal: true,
        real_consumer: consumer.is_some_and(|c| !c.trim().is_empty() && c != "workctl"),
    }
}

/// What the last refresh of a head did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefreshStatus {
    NotRun,
    Advanced {
        changes: Changes,
    },
    NoOp {
        covered_through: u64,
    },
    /// Retrieval failed; the head kept its content and coverage.
    Failed {
        reason: String,
    },
    /// The executor's patch was rejected whole; the head is unchanged.
    Rejected {
        rejection: Rejection,
    },
}

/// The executor that turns a delta into a typed patch for one head.
pub type Proposer<'a> = &'a dyn Fn(&str, &Delta, &MaintainedState) -> Patch;

struct Head {
    template: TemplateDef,
    ctx: Context,
    selectors: Vec<Selector>,
    state: MaintainedState,
    last: RefreshStatus,
}

/// A maintained head as a consumer reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaintainedRead {
    pub projection: Projection,
    pub freshness: Freshness,
    pub covered_through: u64,
    pub last_refresh: RefreshStatus,
}

pub struct Dispatcher {
    enabled: Enabled,
    paused: bool,
    heads: BTreeMap<String, Head>,
}

impl Dispatcher {
    /// A dispatcher, or every prerequisite that is missing.
    pub fn new(prerequisites: Prerequisites) -> Result<Self, Vec<Missing>> {
        Ok(Dispatcher {
            enabled: prerequisites.enable()?,
            paused: false,
            heads: BTreeMap::new(),
        })
    }

    /// Take ownership of a maintained head. Any other lifecycle is refused.
    pub fn register(
        &mut self,
        template: TemplateDef,
        ctx: Context,
        selectors: Vec<Selector>,
        state: MaintainedState,
    ) -> Result<(), NotMaintained> {
        let lifecycle = state.projection.projection.lifecycle;
        if lifecycle != ProjectionLifecycle::Maintained {
            return Err(NotMaintained(lifecycle));
        }
        self.heads.insert(
            state.projection.projection.id.clone(),
            Head {
                template,
                ctx,
                selectors,
                state,
                last: RefreshStatus::NotRun,
            },
        );
        Ok(())
    }

    pub fn pause(&mut self) {
        self.paused = true;
    }

    pub fn resume(&mut self) {
        self.paused = false;
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    /// Apply a curator's patch to a head. Rejected whole or accepted whole.
    pub fn curate(&mut self, id: &str, patch: &Patch) -> Result<(), Rejection> {
        let Some(head) = self.heads.get_mut(id) else {
            return Err(Rejection { reasons: vec![] });
        };
        head.state.projection = apply(&head.template, &head.state.projection, patch, &head.ctx)?;
        Ok(())
    }

    /// Refresh every head once. `acknowledged` is the commit the caller was
    /// told was durable: a store behind it is a failed retrieval. Paused, it
    /// refreshes nothing and returns nothing.
    pub fn tick(
        &mut self,
        store: &NamespaceStore,
        acknowledged: Option<u64>,
        propose: Proposer<'_>,
    ) -> Vec<(String, RefreshStatus)> {
        if self.paused {
            return Vec::new();
        }
        let ids: Vec<String> = self.heads.keys().cloned().collect();
        ids.into_iter()
            .filter_map(|id| {
                let status = self.refresh(store, acknowledged, &id, propose)?;
                Some((id, status))
            })
            .collect()
    }

    /// Refresh one head, paused or not: the caller decides when work runs.
    /// `None` when no such head is registered.
    pub fn refresh(
        &mut self,
        store: &NamespaceStore,
        acknowledged: Option<u64>,
        id: &str,
        propose: Proposer<'_>,
    ) -> Option<RefreshStatus> {
        let snapshot = pin(store, acknowledged).map_err(|e| e.to_string());
        let head = self.heads.get_mut(id)?;
        let outcome = refresh_at(
            &self.enabled,
            &head.template,
            &head.state,
            snapshot.as_ref().map_err(Clone::clone),
            &head.selectors,
            &head.ctx,
            &|d: &Delta, s: &MaintainedState| propose(id, d, s),
        );
        // `register` admits only maintained heads.
        let outcome = outcome.ok()?;
        head.last = match outcome {
            Outcome::FailedRefresh { reason } => RefreshStatus::Failed { reason },
            Outcome::NoOp(next) => {
                head.state = next;
                RefreshStatus::NoOp {
                    covered_through: head.state.covered_through,
                }
            }
            Outcome::Advanced { state, changes } => {
                head.state = state;
                RefreshStatus::Advanced { changes }
            }
            Outcome::Rejected { rejection, .. } => RefreshStatus::Rejected { rejection },
        };
        Some(head.last.clone())
    }

    /// The selectors a head draws from.
    pub fn selectors(&self, id: &str) -> Option<&[Selector]> {
        self.heads.get(id).map(|h| h.selectors.as_slice())
    }

    /// Every registered head id.
    pub fn heads(&self) -> impl Iterator<Item = &str> {
        self.heads.keys().map(String::as_str)
    }

    /// Read a head at the store's current position. Freshness is validated
    /// here, whether or not the dispatcher has caught up.
    pub fn read(
        &self,
        store: &NamespaceStore,
        id: &str,
        now: u64,
    ) -> Result<Option<MaintainedRead>, FreshnessError> {
        let Some(head) = self.heads.get(id) else {
            return Ok(None);
        };
        let snapshot = pin(store, None)?;
        let served = serve(&snapshot, &head.state, now);
        Ok(Some(MaintainedRead {
            projection: served.projection,
            freshness: served.freshness,
            covered_through: served.covered_through,
            last_refresh: head.last.clone(),
        }))
    }

    /// The head's state, for inspection.
    pub fn state(&self, id: &str) -> Option<&MaintainedState> {
        self.heads.get(id).map(|h| &h.state)
    }
}
