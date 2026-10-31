//! Release-profile evidence gate (feature `runtime-grant-profile-release-evidence`).
//!
//! A record shape and a refusal check. Nothing here runs a case, starts a process or grants a gate.
//! [`ReleaseGate::refusals`] compares a submitted [`ReleaseRecord`] with the exact head and base the
//! consumer cuts over from, and with the foundation contract it cites. It returns only reasons to
//! refuse. An empty list means no reason to refuse was found in the recorded data. It is not
//! acceptance: acceptance is the protected runner's own receipt plus the plan.
//!
//! What the record must carry: the exact commit and base, the host and kernel, the provider, the
//! evidence tier, the foundation coverage receipt and, only when it claims protection, the protected
//! runner receipt.
//!
//! Owner decision, 31 October 2026: protected proof is not required. Advisory evidence (developer
//! uid, fixture, local launcher, Docker or host tier) is enough to accept. The gate therefore accepts
//! advisory-or-better evidence and reports the tier the evidence truly has. It refuses a wrong head,
//! a stale base, a skipped prerequisite, a failed or relabeled case, a record labelled with a tier
//! higher than the one that produced it (including advisory evidence labelled protected), a record
//! that grants itself the gate, and any claim of complete worker, agent or CI support. A case the
//! provider did not execute is reported as unsupported, never as passed.
//!
//! The foundation contract is cited by version. A foundation pass is foundation evidence only.
//! Downstream application, CI and credential profiles supply their own workload evidence and are
//! validated at their own consumer cutover head.

// Plan: runtime-grant-profile-release-evidence
// Intent: a release record names its true tier and cannot be labelled higher than the evidence that
//         produced it, nor pass from another commit, a stale base or a skipped prerequisite.
// Approach: wrap `FoundationContract::refusals` and add the release-only checks (exact head, exact
//           base, runner receipt, classification, self-granted gate, complete-support claim).
// Status: the gate and its defeat runs are implemented. Advisory-or-better records are accepted.
//         No protected native run exists (no Native provider serves version 1) and none is claimed.

use super::foundation::{
    FoundationContract, FoundationRefusal, FoundationRun, FOUNDATION_CONTRACT_VERSION,
};
use super::{EvidenceTier, Outcome};

/// The version of the release evidence record. Version 0 is a proposal that refuses every record.
pub const RELEASE_EVIDENCE_VERSION: u32 = 1;

/// How the submitter labels the record. Only `Protected` is a claim that can be false upward.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Classification {
    /// Claims a protected runner produced it through the protected flowd install.
    Protected,
    /// A developer-host or fixture run. Accepted as advisory evidence.
    Advisory,
    /// The Docker backend or the `trusted` behavior it stands in for. Accepted as advisory evidence.
    DockerTrusted,
}

/// What the protected runner reported about itself, copied as unverified data. Optional: required
/// only when the record claims `Classification::Protected`.
#[derive(Debug, Clone)]
pub struct RunnerReceipt {
    /// The flowd install profile that signed the receipt: `protected` or `developer`.
    pub install_profile: String,
    pub flowd_uid: u32,
    pub caller_uid: u32,
    pub kernel: String,
    pub candidate_head: String,
    pub trunk_base: String,
}

/// The coverage the record claims, as unverified data.
#[derive(Debug, Clone)]
pub struct CoverageReceipt {
    pub foundation_contract_version: u32,
    /// Profiles the record says it supports (not the cases it ran).
    pub claimed_support: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ReleaseRecord {
    pub version: u32,
    pub head: String,
    pub base: String,
    pub classification: Classification,
    /// Present for a protected claim, optional otherwise.
    pub runner: Option<RunnerReceipt>,
    pub coverage: CoverageReceipt,
    /// The record asserts that it holds the gate capability. A record can never grant it.
    pub gate_self_granted: bool,
    pub run: FoundationRun,
}

/// The exact commits the consumer cutover requires. They come from the consumer, never the record.
#[derive(Debug, Clone)]
pub struct ReleaseExpectation {
    pub head: String,
    pub base: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReleaseRefusal {
    ContractIsProposal,
    RecordVersionMismatch {
        recorded: u32,
    },
    ExpectedHeadMissing,
    ExpectedBaseMissing,
    WrongHead {
        expected: String,
        recorded: String,
    },
    RunHeadDiffers {
        record: String,
        run: String,
    },
    StaleBase {
        expected: String,
        recorded: String,
    },
    RunBaseDiffers {
        record: String,
        run: String,
    },
    /// The record is labelled protected but the evidence is not protected. `missing` names why.
    FalseProtectedLabel {
        missing: Vec<String>,
    },
    /// The tier label text does not match the evidence tier.
    TierLabelMismatch {
        label: String,
        tier: EvidenceTier,
    },
    MissingProvider,
    /// A protected claim whose runner receipt was signed by a non-protected install profile.
    RunnerProfileNotProtected {
        recorded: String,
    },
    SharedServiceUid {
        uid: u32,
    },
    RunnerKernelDiffers {
        runner: String,
        run: String,
    },
    RunnerHeadDiffers {
        runner: String,
        expected: String,
    },
    RunnerBaseDiffers {
        runner: String,
        expected: String,
    },
    FoundationContractVersionMismatch {
        recorded: u32,
        current: u32,
    },
    SkippedPrerequisite {
        case: String,
        reason: String,
    },
    GateSelfGranted,
    CompleteSupportClaimed {
        profile: String,
    },
    /// A foundation refusal that still applies to advisory evidence (missing, failed, relabeled case).
    Foundation(FoundationRefusal),
}

/// What the gate found. `tier` and `protected` are the evidence's true class, never the label's.
#[derive(Debug, Clone)]
pub struct ReleaseAssessment {
    pub tier: EvidenceTier,
    /// True only when a protected claim is fully backed. Advisory evidence is never protected.
    pub protected: bool,
    /// Required cases the provider did not execute (refused as unsupported, not covered or unknown).
    /// They are unsupported, not passed.
    pub unsupported: Vec<String>,
    pub refusals: Vec<ReleaseRefusal>,
}

impl ReleaseAssessment {
    /// No reason to refuse was found. The record is advisory evidence unless `protected` is true.
    pub fn accepted(&self) -> bool {
        self.refusals.is_empty()
    }
}

pub struct ReleaseGate {
    pub version: u32,
    pub foundation: &'static FoundationContract,
}

/// The release gate, version 1, citing the native foundation contract.
pub const RELEASE_GATE: ReleaseGate = ReleaseGate {
    version: RELEASE_EVIDENCE_VERSION,
    foundation: &super::foundation::NATIVE_FOUNDATION,
};

impl ReleaseGate {
    pub fn refusals(
        &self,
        rec: &ReleaseRecord,
        expect: &ReleaseExpectation,
    ) -> Vec<ReleaseRefusal> {
        self.assess(rec, expect).refusals
    }

    pub fn assess(&self, rec: &ReleaseRecord, expect: &ReleaseExpectation) -> ReleaseAssessment {
        use ReleaseRefusal as R;
        let mut out = Vec::new();
        if self.version == 0 {
            out.push(R::ContractIsProposal);
        }
        if rec.version != self.version {
            out.push(R::RecordVersionMismatch {
                recorded: rec.version,
            });
        }
        if expect.head.trim().is_empty() {
            out.push(R::ExpectedHeadMissing);
        } else {
            if rec.head != expect.head {
                out.push(R::WrongHead {
                    expected: expect.head.clone(),
                    recorded: rec.head.clone(),
                });
            }
            if let Some(r) = &rec.runner {
                if r.candidate_head != expect.head {
                    out.push(R::RunnerHeadDiffers {
                        runner: r.candidate_head.clone(),
                        expected: expect.head.clone(),
                    });
                }
            }
        }
        if expect.base.trim().is_empty() {
            out.push(R::ExpectedBaseMissing);
        } else {
            if rec.base != expect.base {
                out.push(R::StaleBase {
                    expected: expect.base.clone(),
                    recorded: rec.base.clone(),
                });
            }
            if let Some(r) = &rec.runner {
                if r.trunk_base != expect.base {
                    out.push(R::RunnerBaseDiffers {
                        runner: r.trunk_base.clone(),
                        expected: expect.base.clone(),
                    });
                }
            }
        }
        if rec.run.head != rec.head {
            out.push(R::RunHeadDiffers {
                record: rec.head.clone(),
                run: rec.run.head.clone(),
            });
        }
        if rec.run.base != rec.base {
            out.push(R::RunBaseDiffers {
                record: rec.base.clone(),
                run: rec.run.base.clone(),
            });
        }
        let s = &rec.run.subject;
        if s.provider.trim().is_empty() {
            out.push(R::MissingProvider);
        }
        let expected_label = match s.evidence {
            EvidenceTier::Grant => "grant",
            EvidenceTier::Docker => "docker",
            EvidenceTier::LocalLauncher => "local-launcher",
            EvidenceTier::Fixture => "fixture",
        };
        if s.tier_label != expected_label {
            out.push(R::TierLabelMismatch {
                label: s.tier_label.clone(),
                tier: s.evidence,
            });
        }
        // What backs a protected claim. Computed from the evidence, never from the label.
        let mut missing = Vec::new();
        if s.kind != super::ProviderKind::Native {
            missing.push(format!("native provider (recorded {:?})", s.kind));
        }
        if s.evidence != EvidenceTier::Grant {
            missing.push(format!("grant tier (recorded {:?})", s.evidence));
        }
        if !s.protected {
            missing.push("protected runner flag".to_owned());
        }
        if !s.host.host_grant {
            missing.push("grant host".to_owned());
        }
        match &rec.runner {
            None => missing.push("protected runner receipt".to_owned()),
            Some(r) => {
                if r.install_profile != "protected" {
                    missing.push(format!(
                        "protected install profile (recorded {})",
                        r.install_profile
                    ));
                    if rec.classification == Classification::Protected {
                        out.push(R::RunnerProfileNotProtected {
                            recorded: r.install_profile.clone(),
                        });
                    }
                }
                if r.flowd_uid == r.caller_uid {
                    missing.push("caller distinct from flowd uid".to_owned());
                    if rec.classification == Classification::Protected {
                        out.push(R::SharedServiceUid { uid: r.caller_uid });
                    }
                }
                if r.kernel != s.host.kernel {
                    out.push(R::RunnerKernelDiffers {
                        runner: r.kernel.clone(),
                        run: s.host.kernel.clone(),
                    });
                }
            }
        }
        let backed = missing.is_empty();
        if rec.classification == Classification::Protected && !backed {
            out.push(R::FalseProtectedLabel { missing });
        }
        if rec.coverage.foundation_contract_version != self.foundation.version
            || self.foundation.version != FOUNDATION_CONTRACT_VERSION
        {
            out.push(R::FoundationContractVersionMismatch {
                recorded: rec.coverage.foundation_contract_version,
                current: self.foundation.version,
            });
        }
        for r in &rec.run.results {
            if let Outcome::Skipped { reason } = &r.outcome {
                out.push(R::SkippedPrerequisite {
                    case: r.id.clone(),
                    reason: reason.clone(),
                });
            }
        }
        if rec.gate_self_granted {
            out.push(R::GateSelfGranted);
        }
        for p in &rec.coverage.claimed_support {
            if self.foundation.never_claimed_profiles.contains(&p.as_str()) {
                out.push(R::CompleteSupportClaimed { profile: p.clone() });
            }
        }
        // Foundation refusals. The provider, tier, protection and grant-host refusals are the
        // protected requirement, which the owner removed. A tier above the provider's ceiling is a
        // false label and stays. A case that did not execute is reported as unsupported.
        let mut unsupported = Vec::new();
        for f in self.foundation.refusals(&rec.run) {
            match f {
                FoundationRefusal::NotNativeProvider { .. }
                | FoundationRefusal::TierBelowGrant { .. }
                | FoundationRefusal::NotProtected
                | FoundationRefusal::GrantHostAbsent => {}
                FoundationRefusal::NotExecuted { case, outcome } => {
                    // A skip is already refused by name above.
                    if !outcome.starts_with("Skipped") {
                        unsupported.push(case.to_owned());
                    }
                }
                other => out.push(R::Foundation(other)),
            }
        }
        ReleaseAssessment {
            tier: s.evidence.min(s.kind.ceiling()),
            protected: backed && rec.classification == Classification::Protected,
            unsupported,
            refusals: out,
        }
    }
}
