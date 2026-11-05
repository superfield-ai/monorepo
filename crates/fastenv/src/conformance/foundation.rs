//! Native foundation evidence contract (feature `fastenv-native-foundation-conformance`).
//!
//! A record shape, a static versioned contract and a refusal check. Nothing here runs a case or starts a
//! process. `CATALOG`, `PROFILES` and `Report::validate` are unchanged: [`FoundationContract::refusals`]
//! compares a recorded run with the contract and returns only reasons to refuse.
//!
//! The contract names every case a native foundation pass needs, the mechanism it proves and the open
//! plan feature that owns closing it. A foundational pass proves the foundation. It never advertises
//! `native-worker`, `native-agent-proxy`, `native-service` or `ci-isolated`: those profiles need their own
//! required cases, which [`FoundationContract::downstream_gaps`] lists with their owners.
//!
//! No Native provider serves version 1 yet, so no run satisfies this contract. The only providers that
//! exist (fixture, local launcher, Docker) are refused by tier and kind. That is the honest state, and the
//! owner of the integrated service (`fastenv-seam-services`) is the feature that can change it.

// Plan: fastenv-native-foundation-conformance
// Intent: an explicit versioned foundation evidence contract that names every required case, the
//         mechanism it proves and its active owning feature; a foundational pass never advertises the
//         native-worker, native-agent-proxy, native-service or ci-isolated profiles.
// Approach: a static contract value checked against a recorded run (`FoundationRun`, built from a
//           `Report` plus the exact head and base). runtime-grant-profile-release-evidence cites its
//           version (ctl `protected_runner`). Owners must be open plan features: `ACTIVE_OWNERS` is the
//           list, and a test holds every `cases.rs` gap owner to it.
// Status: version 2. The contract and its refusals are implemented and tested, including the defeat run.
//         No Native provider exists, so no real run can satisfy it yet and none is claimed.

use std::collections::BTreeSet;

use super::{
    CaseKind, CaseResult, EvidenceTier, Outcome, ProviderKind, Report, Subject, CATALOG, PROFILES,
};

/// The version of the foundation evidence contract. Version 0 would be a proposal that refuses every run.
/// Version 2 (5 November 2026) requires `storage-volumes-and-writer-fencing` in place of the former
/// `storage-volumes-fencing-and-hard-quota`: the matrix profile, `native-service`, needs no hard quota.
pub const FOUNDATION_CONTRACT_VERSION: u32 = 2;

/// The catalog profile whose case list sources the foundation matrix. Running it is not a claim of it.
pub const MATRIX_PROFILE: &str = "native-service";

/// Plan features that are open and may own a required case. A merged or archived feature cannot.
pub const ACTIVE_OWNERS: &[&str] = &[
    "fastenv-seam-services",
    "fastenv-credential-activation",
    "melt-scheduler",
    "ctl-nested-containers-via-fastenv",
    "ctl-ci-fastenv-backend",
    "fastenv-native-foundation-conformance",
];

/// The integrated native foundation service, which wires every foundation mechanism to a provider.
const SERVICE_OWNER: &str = "fastenv-seam-services";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Mechanism {
    Authority,
    Image,
    Lifecycle,
    Resource,
    Network,
    Volume,
    Recovery,
}

impl Mechanism {
    pub const ALL: [Mechanism; 7] = [
        Mechanism::Authority,
        Mechanism::Image,
        Mechanism::Lifecycle,
        Mechanism::Resource,
        Mechanism::Network,
        Mechanism::Volume,
        Mechanism::Recovery,
    ];
}

#[derive(Debug, Clone, Copy)]
pub struct FoundationRequirement {
    pub case_id: &'static str,
    pub mechanism: Mechanism,
    pub owner_feature: &'static str,
}

#[derive(Debug, Clone, Copy)]
pub struct FoundationContract {
    pub version: u32,
    pub requirements: &'static [FoundationRequirement],
    /// Profiles a foundation report must never claim, whatever it executed.
    pub never_claimed_profiles: &'static [&'static str],
}

macro_rules! req {
    ($id:expr, $m:ident) => {
        FoundationRequirement {
            case_id: $id,
            mechanism: Mechanism::$m,
            owner_feature: SERVICE_OWNER,
        }
    };
}

/// The native foundation contract, version 2.
pub const NATIVE_FOUNDATION: FoundationContract = FoundationContract {
    version: FOUNDATION_CONTRACT_VERSION,
    requirements: &[
        req!("authorization-enrolled-principals", Authority),
        req!("wire-refuses-unknown-fields-and-host-hooks", Authority),
        req!("grant-isolation", Authority),
        req!("image-admission-at-native-and-ci-backends", Image),
        req!("lifecycle-generations-and-incarnations", Lifecycle),
        req!("activation-barrier-holds-application-code", Lifecycle),
        req!("retry-identity-duplicate-returns-recorded-state", Lifecycle),
        req!("retry-lost-reply-repeats-no-effect", Lifecycle),
        req!("limits-oom-cpu-pids-and-observed-disk", Resource),
        req!("networking-declared-paths-and-denials", Network),
        req!("egress-collector-is-never-automatic", Network),
        req!("storage-volumes-and-writer-fencing", Volume),
        req!("unproven-disk-bound-is-refused", Volume),
        req!("recovery-death-at-every-durable-boundary", Recovery),
        req!(
            "recovery-process-mount-pin-and-credential-inventories",
            Recovery
        ),
    ],
    never_claimed_profiles: &[
        "native-worker",
        "native-agent-proxy",
        "native-service",
        "ci-isolated",
    ],
};

/// What a run recorded, copied from the run as unverified data. Nothing here proves a field is true.
#[derive(Debug, Clone)]
pub struct FoundationRun {
    pub head: String,
    pub base: String,
    /// The catalog profile that was run.
    pub profile: String,
    pub subject: Subject,
    pub results: Vec<CaseResult>,
    /// Profiles the run advertises or claims support for.
    pub claimed_profiles: Vec<String>,
}

impl FoundationRun {
    /// Record a report. The claimed profiles are the report's own claim: the profile it ran when it
    /// says that profile is supported. A caller adds more by pushing to `claimed_profiles`.
    pub fn from_report(report: &Report, head: &str, base: &str) -> FoundationRun {
        FoundationRun {
            head: head.to_owned(),
            base: base.to_owned(),
            profile: report.profile.clone(),
            subject: report.subject.clone(),
            results: report.results.clone(),
            claimed_profiles: if report.claims.profile_supported {
                vec![report.profile.clone()]
            } else {
                vec![]
            },
        }
    }

    /// The skips the run recorded, with their reasons.
    pub fn skips(&self) -> Vec<(&str, &str)> {
        self.results
            .iter()
            .filter_map(|r| match &r.outcome {
                Outcome::Skipped { reason } => Some((r.id.as_str(), reason.as_str())),
                _ => None,
            })
            .collect()
    }

    /// The assertions the run actually counted.
    pub fn assertions(&self) -> u32 {
        self.results.iter().map(|r| r.outcome.assertions()).sum()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FoundationRefusal {
    /// The contract is version 0, a proposal that nothing satisfies.
    ContractIsProposal,
    MissingHead,
    MissingBase,
    /// The kernel the run recorded is empty or `unknown`.
    MissingKernel,
    MissingProfile,
    /// The run is not of the profile that sources the matrix.
    WrongMatrixProfile {
        recorded: String,
    },
    NotNativeProvider {
        recorded: ProviderKind,
    },
    TierAboveProviderCeiling {
        recorded: EvidenceTier,
        ceiling: EvidenceTier,
    },
    TierBelowGrant {
        recorded: EvidenceTier,
    },
    NotProtected,
    GrantHostAbsent,
    MissingCase {
        case: &'static str,
    },
    DuplicateCase {
        case: &'static str,
    },
    /// The recorded kind differs from the catalog's: a refusal relabeled as positive, or the reverse.
    KindRelabeled {
        case: &'static str,
        catalog: CaseKind,
        recorded: CaseKind,
    },
    /// A positive case recorded as a verified refusal, or a refusal case recorded as an assertion.
    OutcomeWrongForKind {
        case: &'static str,
    },
    /// Skipped, not covered, unknown or refused as unsupported: the case did not execute.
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
    /// The run claims a profile a foundation pass must never claim.
    DownstreamProfileClaimed {
        profile: String,
    },
}

/// A defect in the contract itself, not in a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContractDefect {
    UnknownCase {
        case: &'static str,
    },
    DuplicateCase {
        case: &'static str,
    },
    OwnerNotActive {
        case: &'static str,
        owner: &'static str,
    },
    MechanismUncovered {
        mechanism: Mechanism,
    },
    UnknownNeverClaimedProfile {
        profile: &'static str,
    },
}

impl FoundationContract {
    /// Every defect of the contract: an unknown or repeated case, an owner that is not open, a mechanism
    /// with no case, or a never-claimed profile that does not exist.
    pub fn defects(&self) -> Vec<ContractDefect> {
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        for r in self.requirements {
            if !CATALOG.iter().any(|c| c.id == r.case_id) {
                out.push(ContractDefect::UnknownCase { case: r.case_id });
            }
            if !seen.insert(r.case_id) {
                out.push(ContractDefect::DuplicateCase { case: r.case_id });
            }
            if !ACTIVE_OWNERS.contains(&r.owner_feature) {
                out.push(ContractDefect::OwnerNotActive {
                    case: r.case_id,
                    owner: r.owner_feature,
                });
            }
        }
        for m in Mechanism::ALL {
            if !self.requirements.iter().any(|r| r.mechanism == m) {
                out.push(ContractDefect::MechanismUncovered { mechanism: m });
            }
        }
        for p in self.never_claimed_profiles {
            if !PROFILES.contains(p) {
                out.push(ContractDefect::UnknownNeverClaimedProfile { profile: p });
            }
        }
        out
    }

    /// Every reason this run cannot count as a native foundation pass. It never returns an accepted
    /// state: an empty list means only that no reason to refuse was found in the recorded data.
    pub fn refusals(&self, run: &FoundationRun) -> Vec<FoundationRefusal> {
        use FoundationRefusal as R;
        let mut out = Vec::new();
        if self.version == 0 {
            out.push(R::ContractIsProposal);
        }
        if run.head.trim().is_empty() {
            out.push(R::MissingHead);
        }
        if run.base.trim().is_empty() {
            out.push(R::MissingBase);
        }
        let kernel = run.subject.host.kernel.trim();
        if kernel.is_empty() || kernel == "unknown" {
            out.push(R::MissingKernel);
        }
        if run.profile.trim().is_empty() {
            out.push(R::MissingProfile);
        } else if run.profile != MATRIX_PROFILE {
            out.push(R::WrongMatrixProfile {
                recorded: run.profile.clone(),
            });
        }
        let s = &run.subject;
        if s.kind != ProviderKind::Native {
            out.push(R::NotNativeProvider { recorded: s.kind });
        }
        if s.evidence > s.kind.ceiling() {
            out.push(R::TierAboveProviderCeiling {
                recorded: s.evidence,
                ceiling: s.kind.ceiling(),
            });
        }
        if s.evidence < EvidenceTier::Grant {
            out.push(R::TierBelowGrant {
                recorded: s.evidence,
            });
        }
        if !s.protected {
            out.push(R::NotProtected);
        }
        if !s.host.host_grant {
            out.push(R::GrantHostAbsent);
        }
        for req in self.requirements {
            let found: Vec<&CaseResult> =
                run.results.iter().filter(|r| r.id == req.case_id).collect();
            let result = match found.as_slice() {
                [] => {
                    out.push(R::MissingCase { case: req.case_id });
                    continue;
                }
                [one] => *one,
                [first, ..] => {
                    out.push(R::DuplicateCase { case: req.case_id });
                    *first
                }
            };
            if let Some(spec) = CATALOG.iter().find(|c| c.id == req.case_id) {
                if spec.kind != result.kind {
                    out.push(R::KindRelabeled {
                        case: req.case_id,
                        catalog: spec.kind,
                        recorded: result.kind,
                    });
                }
                let wrong = matches!(
                    (&result.outcome, spec.kind),
                    (Outcome::Asserted { .. }, CaseKind::Refusal)
                        | (Outcome::RefusalVerified { .. }, CaseKind::Positive)
                );
                if wrong {
                    out.push(R::OutcomeWrongForKind { case: req.case_id });
                }
            }
            match &result.outcome {
                Outcome::Failed { reason } => out.push(R::Failed {
                    case: req.case_id,
                    reason: reason.clone(),
                }),
                o if !o.executed() => out.push(R::NotExecuted {
                    case: req.case_id,
                    outcome: format!("{o:?}"),
                }),
                o if o.assertions() == 0 => out.push(R::NoAssertions { case: req.case_id }),
                _ => {}
            }
        }
        for p in &run.claimed_profiles {
            if self.never_claimed_profiles.contains(&p.as_str()) {
                out.push(R::DownstreamProfileClaimed { profile: p.clone() });
            }
        }
        out
    }

    /// For every profile a foundation pass never claims: each catalog case it requires that this
    /// contract does not, with the open feature that owns closing it. A case with a body but no gap is
    /// listed with the service owner, because only a native provider run can execute it for the profile.
    pub fn downstream_gaps(&self) -> Vec<(&'static str, &'static str, &'static str)> {
        let mut out = Vec::new();
        for profile in self.never_claimed_profiles {
            for c in CATALOG.iter().filter(|c| c.profiles.contains(profile)) {
                if self.requirements.iter().any(|r| r.case_id == c.id) {
                    continue;
                }
                let owner = c.gap.map(|g| g.owner).unwrap_or(SERVICE_OWNER);
                out.push((*profile, c.id, owner));
            }
        }
        out
    }
}
