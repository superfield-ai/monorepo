//! Acceptance and defeat-run evidence contracts. A record shape and a refusal check only: nothing here
//! runs a case, observes a process or records a pass. `CATALOG`, `PROFILES` and `Report::validate` are
//! unchanged, and no runner, test or CI step reads this module.
//!
//! It reuses the conformance vocabulary instead of copying it: the run's subject is a [`Subject`]
//! (provider kind, evidence tier, protected flag, host), each case is a [`CaseResult`] with its
//! [`Outcome`], and a skip is `Outcome::Skipped`. Melt reuses it through its `fastenv` link
//! (`melt_runtime::scheduler::RECOVERY_ACCEPTANCE`). Platform may not link FastEnv
//! (`scripts/product-deps.toml`), so `superfield_platform::acceptance` keeps its own smaller copy.

use std::collections::BTreeMap;

use super::{CaseResult, EvidenceTier, Outcome, Subject};

// Plan: fastenv-defeat-run-i5, fastenv-native-containment-prototype, melt-scheduler-recovery-acceptance
// Intent: name, before any run exists, the cases an acceptance or defeat run must record, the real
//         processes each case must observe, and the minimum evidence tier, so a fixture relabelled as a
//         pass, a skip, a refusal or a missing case cannot be read as acceptance.
// Approach: a static contract per feature; `AcceptanceContract::refusals` compares a recorded run with
//           it and returns only reasons to refuse. There is no accepted state: while a contract is at
//           `PROPOSED_VERSION` it always refuses with `ContractIsProposal`, and even a later empty list
//           is not a pass. Acceptance is recorded by the owning feature's protected run and the plan.
// Status: proposed scaffold. No run feeds it; the case ids are proposals each feature may rename.
pub const PROPOSED_VERSION: u32 = 0;

/// What one required case is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaseRole {
    /// Behavior the run must show working.
    Positive,
    /// A request that must be denied.
    Refusal,
    /// A control that shows the observation could see the forbidden behavior at all.
    PositiveControl,
    /// The defeat run: the protection is removed in a controlled fixture and the case must then fail.
    DefeatRun,
}

#[derive(Debug, Clone, Copy)]
pub struct RequiredCase {
    pub id: &'static str,
    pub role: CaseRole,
    pub claim: &'static str,
    /// Processes the case must observe as real processes, never a fixture standing in for them.
    pub real_processes: &'static [&'static str],
}

#[derive(Debug, Clone, Copy)]
pub struct AcceptanceContract {
    pub feature: &'static str,
    pub version: u32,
    pub minimum_tier: EvidenceTier,
    /// A developer-host run is advisory; only a protected runner may satisfy this contract.
    pub protected_required: bool,
    pub cases: &'static [RequiredCase],
}

/// What a run recorded, copied from the run as unverified data. Nothing here proves a field is true.
#[derive(Debug, Clone)]
pub struct RecordedRun {
    pub feature: String,
    pub head: String,
    pub base: String,
    pub profile: String,
    pub subject: Subject,
    pub results: Vec<CaseResult>,
    /// Case id to the processes the run says it observed for that case.
    pub observed_processes: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcceptanceRefusal {
    /// The contract is still a proposal, so nothing can satisfy it.
    ContractIsProposal {
        feature: &'static str,
    },
    NoRecordedRun {
        feature: &'static str,
    },
    WrongFeature {
        recorded: String,
    },
    MissingHead,
    MissingBase,
    MissingProfile,
    /// The run claims more than its provider kind can ever produce (a fixture relabelled as grant proof).
    TierAboveProviderCeiling {
        recorded: EvidenceTier,
        ceiling: EvidenceTier,
    },
    TierBelowContract {
        recorded: EvidenceTier,
        required: EvidenceTier,
    },
    NotProtected,
    GrantHostAbsent,
    MissingCase {
        case: &'static str,
    },
    /// The case is present but did not execute: skipped, not covered, unknown or refused as unsupported.
    NotExecuted {
        case: &'static str,
        outcome: String,
    },
    Failed {
        case: &'static str,
        reason: String,
    },
    NoAssertions {
        case: &'static str,
    },
    MissingRealProcess {
        case: &'static str,
        process: &'static str,
    },
}

impl AcceptanceContract {
    /// The refusals for the run recorded for this contract's feature, or `NoRecordedRun`.
    pub fn review(&self, runs: &[RecordedRun]) -> Vec<AcceptanceRefusal> {
        match runs.iter().find(|r| r.feature == self.feature) {
            Some(run) => self.refusals(run),
            None => {
                let mut out = vec![AcceptanceRefusal::NoRecordedRun {
                    feature: self.feature,
                }];
                if self.version == PROPOSED_VERSION {
                    out.push(AcceptanceRefusal::ContractIsProposal {
                        feature: self.feature,
                    });
                }
                out
            }
        }
    }

    /// Every reason this run cannot count as acceptance. It never returns an accepted state.
    pub fn refusals(&self, run: &RecordedRun) -> Vec<AcceptanceRefusal> {
        use AcceptanceRefusal as R;
        let mut out = Vec::new();
        if self.version == PROPOSED_VERSION {
            out.push(R::ContractIsProposal {
                feature: self.feature,
            });
        }
        if run.feature != self.feature {
            out.push(R::WrongFeature {
                recorded: run.feature.clone(),
            });
        }
        if run.head.trim().is_empty() {
            out.push(R::MissingHead);
        }
        if run.base.trim().is_empty() {
            out.push(R::MissingBase);
        }
        if run.profile.trim().is_empty() {
            out.push(R::MissingProfile);
        }
        let ceiling = run.subject.kind.ceiling();
        if run.subject.evidence > ceiling {
            out.push(R::TierAboveProviderCeiling {
                recorded: run.subject.evidence,
                ceiling,
            });
        }
        if run.subject.evidence < self.minimum_tier {
            out.push(R::TierBelowContract {
                recorded: run.subject.evidence,
                required: self.minimum_tier,
            });
        }
        if self.protected_required && !run.subject.protected {
            out.push(R::NotProtected);
        }
        if self.minimum_tier == EvidenceTier::Grant && !run.subject.host.host_grant {
            out.push(R::GrantHostAbsent);
        }
        for case in self.cases {
            let Some(result) = run.results.iter().find(|r| r.id == case.id) else {
                out.push(R::MissingCase { case: case.id });
                continue;
            };
            match &result.outcome {
                Outcome::Failed { reason } => out.push(R::Failed {
                    case: case.id,
                    reason: reason.clone(),
                }),
                outcome if !outcome.executed() => out.push(R::NotExecuted {
                    case: case.id,
                    outcome: format!("{outcome:?}"),
                }),
                outcome if outcome.assertions() == 0 => out.push(R::NoAssertions { case: case.id }),
                _ => {}
            }
            let observed = run.observed_processes.get(case.id);
            for process in case.real_processes {
                if !observed.is_some_and(|seen| seen.iter().any(|p| p == process)) {
                    out.push(R::MissingRealProcess {
                        case: case.id,
                        process,
                    });
                }
            }
        }
        out
    }
}

// Plan: fastenv-defeat-run-i5
// Intent: grant-tier proof of claim I-5 and its 5a denylist (redesign-architecture.md section 7, runs
//         5 and 5a) with positive host-grant controls, ordinary syscalls still working, and the defeat
//         run that drops a seccomp restriction and shows the control exposes the forbidden behavior.
// Approach: the run is the conformance `grant-isolation` gap row this feature already owns
//           (`cases.rs`); its report is checked against this contract. Grant tier, a protected runner
//           and a grant host are required, so a fixture, Docker or local-launcher run always refuses.
// Status: proposed scaffold. No probe ran and no I-5 proof is claimed; `ns/seccomp.rs` and the
//         `grant_host.rs` tests are unchanged and still listed in `ci/not-run-in-ci.tsv`.
const NS_PAYLOAD: &[&str] = &["fastenv-ns", "payload"];
pub const I5_DEFEAT_RUN: AcceptanceContract = AcceptanceContract {
    feature: "fastenv-defeat-run-i5",
    version: PROPOSED_VERSION,
    minimum_tier: EvidenceTier::Grant,
    protected_required: true,
    cases: &[
        RequiredCase { id: "i5-host-grant-positive-control", role: CaseRole::PositiveControl,
            claim: "the same probe outside the filter shows the host would allow the call", real_processes: &["fastenv-ns"] },
        RequiredCase { id: "i5-no-user-namespace", role: CaseRole::Refusal,
            claim: "unshare(CLONE_NEWUSER) and clone(CLONE_NEWUSER) fail in the payload", real_processes: NS_PAYLOAD },
        RequiredCase { id: "i5a-no-mount-family", role: CaseRole::Refusal,
            claim: "mount, unshare(CLONE_NEWNS) and pivot_root fail in the payload after setup", real_processes: NS_PAYLOAD },
        RequiredCase { id: "i5a-denylist", role: CaseRole::Refusal,
            claim: "io_uring_setup, keyctl, userfaultfd and pidfd_getfd are denied", real_processes: NS_PAYLOAD },
        RequiredCase { id: "i5-foreign-arch-and-x32", role: CaseRole::Refusal,
            claim: "a foreign-architecture or x32 syscall kills the process on this architecture", real_processes: NS_PAYLOAD },
        RequiredCase { id: "i5-ordinary-syscalls-work", role: CaseRole::Positive,
            claim: "cargo, rustc, the linker, git and a shell run unchanged under the filter", real_processes: NS_PAYLOAD },
        RequiredCase { id: "i5-defeat-dropped-restriction", role: CaseRole::DefeatRun,
            claim: "with one restriction dropped, the control exposes the call or names an independent blocking layer", real_processes: NS_PAYLOAD },
    ],
};

// Plan: fastenv-native-containment-prototype
// Intent: a bounded three-level native prototype that shows descendant PID containment, ancestry
//         resource bounds, parent-owned lifetime and independent pinned parent authority under the
//         existing setup-only host grant, before fastenv-recursive-containment builds the mechanism.
// Approach: the scout's run is checked against this contract; its findings use `ScoutFinding`, which
//           cannot record a new host privilege as accepted. `containment::DescendantBoundary` is the
//           mechanism vocabulary fastenv-recursive-containment owns; this contract is the scout's proof.
// Status: proposed scaffold. No namespace, cgroup or child is created and no prototype ran.
const THREE_LEVELS: &[&str] = &["fastenv-ns", "level-1", "level-2", "level-3"];
pub const NATIVE_CONTAINMENT_PROTOTYPE: AcceptanceContract = AcceptanceContract {
    feature: "fastenv-native-containment-prototype",
    version: PROPOSED_VERSION,
    minimum_tier: EvidenceTier::Grant,
    protected_required: true,
    cases: &[
        RequiredCase { id: "nest-host-grant-positive-control", role: CaseRole::PositiveControl,
            claim: "the independent controls can observe a canary escape at all", real_processes: &["fastenv-ns"] },
        RequiredCase { id: "nest-descendant-pid-containment", role: CaseRole::Positive,
            claim: "each level's PID namespace descends from its parent's", real_processes: THREE_LEVELS },
        RequiredCase { id: "nest-ancestry-resource-bounds", role: CaseRole::Positive,
            claim: "a grandchild stays inside every ancestor's resource bound", real_processes: THREE_LEVELS },
        RequiredCase { id: "nest-parent-owned-lifetime", role: CaseRole::Positive,
            claim: "ending a parent ends its whole subtree", real_processes: THREE_LEVELS },
        RequiredCase { id: "nest-independent-parent-authority", role: CaseRole::Positive,
            claim: "parent policy and resource authority are pinned and enforced outside the child", real_processes: THREE_LEVELS },
        RequiredCase { id: "nest-escalation-denied", role: CaseRole::Refusal,
            claim: "child and grandchild escalation requests are denied", real_processes: THREE_LEVELS },
        RequiredCase { id: "nest-cancel-versus-activation", role: CaseRole::Positive,
            claim: "concurrent spawn and cancel resolve without an orphan", real_processes: THREE_LEVELS },
        RequiredCase { id: "nest-crash-recovery", role: CaseRole::Positive,
            claim: "after a crash the subtree is recovered or cleaned, never adopted by name", real_processes: THREE_LEVELS },
        RequiredCase { id: "nest-payload-namespace-denial", role: CaseRole::Refusal,
            claim: "the payload still cannot create a namespace (I-5 unchanged)", real_processes: THREE_LEVELS },
        RequiredCase { id: "nest-unrepresentable-restriction-refused", role: CaseRole::Refusal,
            claim: "a restriction the mechanism cannot express is refused, not weakened", real_processes: THREE_LEVELS },
        RequiredCase { id: "nest-defeat-approved-outside-request", role: CaseRole::DefeatRun,
            claim: "an approved outside mount, network or resource request is still denied by independent confinement", real_processes: THREE_LEVELS },
        RequiredCase { id: "nest-defeat-disabled-independent-layer", role: CaseRole::DefeatRun,
            claim: "with the independent layer disabled the controlled canary is exposed", real_processes: THREE_LEVELS },
    ],
};

/// A scout finding about one mechanism. A new host privilege is never accepted here: an amendment is
/// recorded by the owner in canon, and this type only names the need.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScoutFinding {
    /// Shown under the existing setup-only host grant, citing the case that showed it.
    ShownUnderExistingGrant {
        case: &'static str,
    },
    /// The mechanism cannot express the restriction, so it must refuse.
    RefusedUnrepresentable {
        restriction: String,
    },
    /// The mechanism would need a persistent setup capability or host privilege. Not authorized.
    NeedsApprovedAmendment {
        privilege: String,
    },
    NotYetObserved,
}
