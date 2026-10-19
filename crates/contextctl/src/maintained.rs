//! Maintained projections (`ctx-maintained-projections`,
//! `docs/contextctl/architecture.md` §§5, 9.2, 13).
//!
//! A maintained projection is a saved head that refresh advances through
//! accepted patches. This module is pure: it works out what changed against
//! the cumulative evidence of the head, asks an executor for a typed patch and
//! applies it through [`template::apply`]. It never writes the store, so a
//! pinned revision stays exactly as it was retained.
//!
//! Three rules shape every outcome:
//! - A failed retrieval is not an empty input set. It preserves the head and
//!   reports a failed refresh.
//! - A no-op advances coverage only when the prescribed window was examined.
//! - A rejected patch leaves the head and its input evidence untouched, so the
//!   same changes are seen again by the next refresh.
//!
//! Maintained heads are only refreshed with an [`Enabled`] token, which
//! [`Prerequisites::enable`] grants once dependency checking, immediate
//! withdrawal and a real consumer are all present.

use crate::schema::ProjectionLifecycle;
use crate::template::{apply, Context, Patch, ProjectionState, Rejection, TemplateDef};
use std::collections::{BTreeMap, BTreeSet};

/// Evidence that the §13 prerequisites hold for this deployment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Prerequisites {
    /// Current-read dependency checking (`freshness::validate`) is wired.
    pub dependency_checking: bool,
    /// Purge and revocation withdraw dependent projections immediately
    /// (`purge::plan` and the barrier).
    pub immediate_withdrawal: bool,
    /// A supported consumer other than workctl receives the projection.
    pub real_consumer: bool,
}

/// A prerequisite that is not present.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Missing {
    DependencyChecking,
    ImmediateWithdrawal,
    RealConsumer,
}

/// Proof that every prerequisite holds. Only [`Prerequisites::enable`] makes one.
#[derive(Debug)]
pub struct Enabled(());

impl Prerequisites {
    /// Enable maintained heads, or name every prerequisite that is missing.
    pub fn enable(self) -> Result<Enabled, Vec<Missing>> {
        let mut missing = Vec::new();
        if !self.dependency_checking {
            missing.push(Missing::DependencyChecking);
        }
        if !self.immediate_withdrawal {
            missing.push(Missing::ImmediateWithdrawal);
        }
        if !self.real_consumer {
            missing.push(Missing::RealConsumer);
        }
        if missing.is_empty() {
            Ok(Enabled(()))
        } else {
            Err(missing)
        }
    }
}

/// What retrieval returned for one refresh.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Harvest {
    /// Retrieval ran. `live` is the current membership as input id to content
    /// digest. `examined` says the prescribed window was read in full, and
    /// `window` is the frontier that read covered. `retracted` lists inputs a
    /// source retraction or purge removed, which win over membership.
    Examined {
        window: u64,
        examined: bool,
        live: BTreeMap<String, String>,
        retracted: BTreeSet<String>,
    },
    /// Retrieval failed. Never treated as an empty membership.
    Failed { reason: String },
}

/// The maintained head and the cumulative evidence behind it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaintainedState {
    pub projection: ProjectionState,
    /// Input id to content digest, as the accepted head incorporated them.
    pub inputs: BTreeMap<String, String>,
    /// The highest window frontier validated by an examined refresh.
    pub covered_through: u64,
}

/// How the live membership differs from the head's evidence.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Changes {
    pub added: BTreeSet<String>,
    pub edited: BTreeSet<String>,
    pub removed: BTreeSet<String>,
    pub retracted: BTreeSet<String>,
}

impl Changes {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty()
            && self.edited.is_empty()
            && self.removed.is_empty()
            && self.retracted.is_empty()
    }

    fn all(&self) -> BTreeSet<String> {
        self.added
            .iter()
            .chain(&self.edited)
            .chain(&self.removed)
            .chain(&self.retracted)
            .cloned()
            .collect()
    }
}

/// The delta an executor must reflect in its patch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delta {
    pub changes: Changes,
    /// The live membership after retraction, input id to content digest.
    pub live: BTreeMap<String, String>,
}

/// The result of one refresh. The input state is never changed in place.
#[derive(Debug)]
pub enum Outcome {
    /// Retrieval failed. The head is unchanged and the refresh is reported failed.
    FailedRefresh { reason: String },
    /// Nothing changed. Coverage moved only if the window was examined.
    NoOp(MaintainedState),
    /// The executor's patch was accepted and the head advanced.
    Advanced {
        state: MaintainedState,
        changes: Changes,
    },
    /// The patch was rejected as a whole. The head and its evidence are unchanged.
    Rejected {
        changes: Changes,
        rejection: Rejection,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotMaintained(pub ProjectionLifecycle);

impl std::fmt::Display for NotMaintained {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "only a maintained projection refreshes, not {:?}",
            self.0
        )
    }
}

impl std::error::Error for NotMaintained {}

/// Work out the membership delta between the head's evidence and retrieval.
pub fn diff(
    previous: &BTreeMap<String, String>,
    harvest_live: &BTreeMap<String, String>,
    retracted: &BTreeSet<String>,
) -> (Delta, Changes) {
    let live: BTreeMap<String, String> = harvest_live
        .iter()
        .filter(|(id, _)| !retracted.contains(*id))
        .map(|(id, d)| (id.clone(), d.clone()))
        .collect();
    let mut changes = Changes::default();
    for (id, digest) in &live {
        match previous.get(id) {
            None => {
                changes.added.insert(id.clone());
            }
            Some(old) if old != digest => {
                changes.edited.insert(id.clone());
            }
            Some(_) => {}
        }
    }
    for id in previous.keys() {
        if retracted.contains(id) {
            changes.retracted.insert(id.clone());
        } else if !live.contains_key(id) {
            changes.removed.insert(id.clone());
        }
    }
    (
        Delta {
            changes: changes.clone(),
            live,
        },
        changes,
    )
}

/// Refresh a maintained head against one retrieval.
///
/// `propose` builds the executor's patch from the delta. Its `incorporates`
/// field is replaced with the changed input ids, so a patch cannot claim an
/// input the delta does not contain. The head advances only through
/// [`apply`], which keeps untouched sections byte for byte.
pub fn refresh(
    _enabled: &Enabled,
    template: &TemplateDef,
    state: &MaintainedState,
    harvest: &Harvest,
    ctx: &Context,
    propose: &dyn Fn(&Delta, &MaintainedState) -> Patch,
) -> Result<Outcome, NotMaintained> {
    let lifecycle = state.projection.projection.lifecycle;
    if lifecycle != ProjectionLifecycle::Maintained {
        return Err(NotMaintained(lifecycle));
    }
    let (live, retracted, window, examined) = match harvest {
        Harvest::Failed { reason } => {
            return Ok(Outcome::FailedRefresh {
                reason: reason.clone(),
            })
        }
        Harvest::Examined {
            live,
            retracted,
            window,
            examined,
        } => (live, retracted, *window, *examined),
    };
    let (delta, changes) = diff(&state.inputs, live, retracted);
    if changes.is_empty() {
        let mut next = state.clone();
        if examined {
            next.covered_through = next.covered_through.max(window);
        }
        return Ok(Outcome::NoOp(next));
    }
    let mut patch = propose(&delta, state);
    patch.incorporates = changes.all();
    match apply(template, &state.projection, &patch, ctx) {
        Ok(projection) => {
            let mut covered_through = state.covered_through;
            if examined {
                covered_through = covered_through.max(window);
            }
            Ok(Outcome::Advanced {
                state: MaintainedState {
                    projection,
                    inputs: delta.live,
                    covered_through,
                },
                changes,
            })
        }
        Err(rejection) => Ok(Outcome::Rejected { changes, rejection }),
    }
}
