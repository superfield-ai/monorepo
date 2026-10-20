//! Bounded maintenance of maintained heads in flowd (`ctx-bounded-maintenance`,
//! `docs/contextctl/architecture.md` §§7.2, 9.2, 10).
//!
//! [`Maintenance`] turns committed changes and rule revisions into idempotent
//! operations on a [`contextctl::propagation::Ledger`], and runs at most
//! `per_tick` of them per [`Maintenance::tick`] through the
//! [`Dispatcher`](crate::context_maintained::Dispatcher). That per-tick
//! reservation is the whole of maintenance's share: [`Maintenance::read`] goes
//! straight to the dispatcher's validated read, never through the ledger, so a
//! burst of merges or a paused dispatcher makes a head stale, never slow and
//! never falsely current.
//!
//! An advanced head triggers a refresh of the heads registered as depending on
//! it, one causation generation deeper; a no-op stops there, so a cyclic
//! dependency graph converges or parks by depth. The commit cursor advances
//! only past commits whose triggers were all admitted: a busy ledger leaves the
//! rest to the next [`Maintenance::observe`]. [`Maintenance::save`] and
//! [`Maintenance::restore`] carry the ledger and cursor across a restart, and
//! restore returns in-flight work to the queue.

use crate::context_maintained::{Dispatcher, MaintainedRead, Proposer, RefreshStatus};
use contextctl::freshness::FreshnessError;
use contextctl::propagation::{
    Admission, Ledger, Limits, OpKind, TargetKey, Trigger, Work, WorkResult,
};
use contextctl::store::{CommitSummary, NamespaceStore, StoreError};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Runs one investigation of a target and reports what it found.
pub type Investigator<'a> = &'a dyn Fn(&str, &NamespaceStore) -> WorkResult;

/// What [`Maintenance::observe`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observed {
    pub admitted: usize,
    /// The last commit whose triggers were all admitted.
    pub cursor: u64,
    /// The ledger refused a new target; later commits were left for the next call.
    pub busy: bool,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    ledger: Ledger,
    cursor: u64,
}

pub struct Maintenance {
    ledger: Ledger,
    dispatcher: Dispatcher,
    /// Head id to the heads refreshed when it advances.
    dependents: BTreeMap<String, BTreeSet<String>>,
    cursor: u64,
    paused: bool,
    per_tick: usize,
    owner: String,
}

impl Maintenance {
    /// `per_tick` is the most operations one tick runs; `owner` answers for
    /// parked work.
    pub fn new(
        dispatcher: Dispatcher,
        namespace: &str,
        limits: Limits,
        per_tick: usize,
        owner: &str,
    ) -> Self {
        Maintenance {
            ledger: Ledger::new(namespace, limits),
            dispatcher,
            dependents: BTreeMap::new(),
            cursor: 0,
            paused: false,
            per_tick,
            owner: owner.into(),
        }
    }

    /// Refresh `dependent` whenever `on` advances.
    pub fn depends_on(&mut self, dependent: &str, on: &str) {
        self.dependents
            .entry(on.into())
            .or_default()
            .insert(dependent.into());
    }

    /// The heads a commit can change: every head whose selector covers a head
    /// the commit moved, and every head when the commit carried a purge.
    fn affected(&self, c: &CommitSummary) -> Vec<String> {
        self.dispatcher
            .heads()
            .filter(|id| {
                c.purge_markers > 0
                    || self.dispatcher.selectors(id).is_some_and(|sels| {
                        sels.iter().any(|s| {
                            let prefix = format!("{}/{}", s.kind, s.scope_prefix);
                            c.heads.iter().any(|(k, _)| k.starts_with(&prefix))
                        })
                    })
            })
            .map(String::from)
            .collect()
    }

    /// Admit a refresh for each head the commits since the cursor affect.
    /// When the journal no longer holds them, every head is refreshed through
    /// the store's head.
    pub fn observe(&mut self, store: &NamespaceStore) -> Result<Observed, StoreError> {
        let mut admitted = 0;
        let changes = match store.changes_since(self.cursor) {
            Ok(changes) => changes,
            Err(StoreError::HistoryExpired { .. }) => {
                let seq = store.head_commit_seq();
                let ids: Vec<String> = self.dispatcher.heads().map(String::from).collect();
                for id in ids {
                    let t = Trigger::commit(OpKind::Refresh, &id, seq, &self.owner);
                    match self.ledger.admit(t) {
                        Admission::Busy => {
                            return Ok(Observed {
                                admitted,
                                cursor: self.cursor,
                                busy: true,
                            })
                        }
                        Admission::Duplicate(_) => {}
                        _ => admitted += 1,
                    }
                }
                self.cursor = seq;
                return Ok(Observed {
                    admitted,
                    cursor: seq,
                    busy: false,
                });
            }
            Err(e) => return Err(e),
        };
        for c in changes {
            for id in self.affected(&c) {
                let t = Trigger::commit(OpKind::Refresh, &id, c.commit_seq, &self.owner);
                match self.ledger.admit(t) {
                    // Stop before this commit; its admitted triggers replay as duplicates.
                    Admission::Busy => {
                        return Ok(Observed {
                            admitted,
                            cursor: self.cursor,
                            busy: true,
                        })
                    }
                    Admission::Duplicate(_) => {}
                    _ => admitted += 1,
                }
            }
            self.cursor = c.commit_seq;
        }
        Ok(Observed {
            admitted,
            cursor: self.cursor,
            busy: false,
        })
    }

    /// Admit `kind` operations on `targets` for a rule revision published at
    /// commit `frontier`.
    pub fn rule_revised(
        &mut self,
        rule: &str,
        revision: &str,
        kind: OpKind,
        targets: &[&str],
        frontier: u64,
    ) -> Vec<Admission> {
        targets
            .iter()
            .map(|t| {
                self.ledger.admit(Trigger::rule(
                    kind,
                    t,
                    rule,
                    revision,
                    frontier,
                    &self.owner,
                ))
            })
            .collect()
    }

    /// Stop running operations. Admission and reads continue.
    pub fn pause(&mut self) {
        self.paused = true;
    }

    pub fn resume(&mut self) {
        self.paused = false;
    }

    /// Run at most `per_tick` operations. Paused, it runs none.
    pub fn tick(
        &mut self,
        store: &NamespaceStore,
        propose: Proposer<'_>,
        investigate: Investigator<'_>,
    ) -> Vec<(Work, WorkResult)> {
        if self.paused {
            return Vec::new();
        }
        let mut out = Vec::new();
        for work in self.ledger.dispatch(self.per_tick) {
            let target = work.target().to_string();
            let result = match work.kind() {
                OpKind::Investigate => investigate(&target, store),
                OpKind::Refresh => match self.dispatcher.refresh(store, None, &target, propose) {
                    Some(RefreshStatus::Advanced { .. }) => WorkResult::Changed {
                        followups: self
                            .dependents
                            .get(&target)
                            .into_iter()
                            .flatten()
                            .map(|d| TargetKey {
                                kind: OpKind::Refresh,
                                target: d.clone(),
                            })
                            .collect(),
                    },
                    Some(RefreshStatus::NoOp { .. }) => WorkResult::NoOp,
                    Some(RefreshStatus::Failed { reason }) => {
                        WorkResult::RetrievalFailed { reason }
                    }
                    Some(RefreshStatus::Rejected { rejection }) => WorkResult::Failed {
                        reason: format!("patch rejected: {:?}", rejection.reasons),
                    },
                    Some(RefreshStatus::NotRun) | None => WorkResult::Failed {
                        reason: format!("no maintained head {target}"),
                    },
                },
            };
            // The token was handed out just above, so it is in flight.
            let _ = self.ledger.complete(work.token, 1, result.clone());
            out.push((work, result));
        }
        out
    }

    /// A consumer's read: the dispatcher's validated read, independent of the
    /// ledger and of whether maintenance has caught up.
    pub fn read(
        &self,
        store: &NamespaceStore,
        id: &str,
        now: u64,
    ) -> Result<Option<MaintainedRead>, FreshnessError> {
        self.dispatcher.read(store, id, now)
    }

    /// Resume parked work for `target`, as `by`.
    pub fn unpark(&mut self, kind: OpKind, target: &str, by: &str) -> bool {
        self.ledger.resume(
            &TargetKey {
                kind,
                target: target.into(),
            },
            by,
        )
    }

    pub fn ledger(&self) -> &Ledger {
        &self.ledger
    }

    pub fn dispatcher(&self) -> &Dispatcher {
        &self.dispatcher
    }

    pub fn dispatcher_mut(&mut self) -> &mut Dispatcher {
        &mut self.dispatcher
    }

    /// Persist the ledger and cursor, replacing `path` atomically.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let saved = Saved {
            ledger: self.ledger.clone(),
            cursor: self.cursor,
        };
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec(&saved)?)?;
        std::fs::rename(tmp, path)
    }

    /// Restart from `path`. In-flight work goes back to the queue and its
    /// old tokens are fenced. Maintained heads are not persisted: the caller
    /// registers them on `dispatcher` again.
    pub fn restore(
        dispatcher: Dispatcher,
        path: &Path,
        per_tick: usize,
        owner: &str,
    ) -> std::io::Result<Self> {
        let saved: Saved = serde_json::from_slice(&std::fs::read(path)?)?;
        let mut ledger = saved.ledger;
        ledger.recover();
        Ok(Maintenance {
            ledger,
            dispatcher,
            dependents: BTreeMap::new(),
            cursor: saved.cursor,
            paused: false,
            per_tick,
            owner: owner.into(),
        })
    }
}
