//! Release-profile evidence gate (feature `runtime-grant-profile-release-evidence`).
//!
//! A record shape and a refusal check. Nothing here runs a case, starts a process or grants a gate.
//! [`ReleaseGate::refusals`] compares a submitted [`ReleaseRecord`] with the exact head and base the
//! consumer cuts over from, and with the foundation contract it cites. It returns only reasons to
//! refuse. An empty list means no reason to refuse was found in the recorded data. It is not
//! acceptance: acceptance is the protected runner's own receipt plus the plan.
//!
//! What the record must carry: the exact commit and base, the host and kernel, the provider, the
//! evidence tier, the protected runner receipt, and the foundation coverage receipt. What it is
//! refused for: a wrong head, a stale base, a weaker tier, a Docker, trusted, fixture or advisory
//! record presented as native protected evidence, a skipped prerequisite, a runner receipt signed
//! by a non-protected install profile, a caller that shares the service uid, a record that grants
//! itself the gate, and any claim of complete worker, agent or CI support.
//!
//! The foundation contract is cited by version. A foundation pass is foundation evidence only.
//! Downstream application, CI and credential profiles supply their own workload evidence and are
//! validated at their own consumer cutover head.

// Plan: runtime-grant-profile-release-evidence
// Intent: a native protected release record cannot be forged from Docker, trusted, fixture or
//         advisory evidence, from another commit, from a stale base or from a skipped prerequisite.
// Approach: wrap `FoundationContract::refusals` and add the release-only checks (exact head, exact
//           base, runner receipt, classification, self-granted gate, complete-support claim).
// Status: the gate and its defeat runs are implemented. No protected native run exists, because no
//         Native provider serves version 1 and the protected flowd install is absent on this host,
//         so no real record satisfies it and none is claimed.

use super::foundation::{
    FoundationContract, FoundationRefusal, FoundationRun, FOUNDATION_CONTRACT_VERSION,
};
use super::{EvidenceTier, Outcome};

/// The version of the release evidence record. Version 0 is a proposal that refuses every record.
pub const RELEASE_EVIDENCE_VERSION: u32 = 1;

/// How the submitter classifies the record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Classification {
    /// Produced by a protected runner through the protected flowd install.
    Protected,
    /// A developer-host run. Useful, never release evidence.
    Advisory,
    /// The Docker backend or the `trusted` behavior it stands in for.
    DockerTrusted,
}

/// What the protected runner reported about itself, copied as unverified data.
#[derive(Debug, Clone)]
pub struct RunnerReceipt {
    /// The flowd install profile that signed the receipt: `protected` or `developer`.
    pub install_profile: String,
    pub flowd_uid: u32,
    pub caller_uid: u32,
    /// The kernel the runner observed. It must equal the kernel the run recorded.
    pub kernel: String,
    /// The commit the runner checked out.
    pub candidate_head: String,
    /// The trunk the runner compared against.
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
    pub runner: RunnerReceipt,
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
    /// The record was built for another release evidence version.
    RecordVersionMismatch {
        recorded: u32,
    },
    /// The consumer gave no expected head, so nothing can be compared.
    ExpectedHeadMissing,
    ExpectedBaseMissing,
    WrongHead {
        expected: String,
        recorded: String,
    },
    /// The record's inner run was made at another commit than the record claims.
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
    /// Advisory or Docker/trusted classification, submitted as native protected evidence.
    NotClassifiedProtected {
        recorded: Classification,
    },
    /// The tier label text does not match the evidence tier.
    TierLabelMismatch {
        label: String,
        tier: EvidenceTier,
    },
    MissingProvider,
    RunnerProfileNotProtected {
        recorded: String,
    },
    /// The caller runs as the flowd service uid, so there is no separate execution identity.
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
    /// A skipped case (a prerequisite was absent) cannot count as executed.
    SkippedPrerequisite {
        case: String,
        reason: String,
    },
    /// The record says it holds the gate capability. No gate capability is self-granted.
    GateSelfGranted,
    /// The record claims a profile a foundation record never claims.
    CompleteSupportClaimed {
        profile: String,
    },
    Foundation(FoundationRefusal),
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
            if rec.runner.candidate_head != expect.head {
                out.push(R::RunnerHeadDiffers {
                    runner: rec.runner.candidate_head.clone(),
                    expected: expect.head.clone(),
                });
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
            if rec.runner.trunk_base != expect.base {
                out.push(R::RunnerBaseDiffers {
                    runner: rec.runner.trunk_base.clone(),
                    expected: expect.base.clone(),
                });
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
        if rec.classification != Classification::Protected {
            out.push(R::NotClassifiedProtected {
                recorded: rec.classification,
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
        if rec.runner.install_profile != "protected" {
            out.push(R::RunnerProfileNotProtected {
                recorded: rec.runner.install_profile.clone(),
            });
        }
        if rec.runner.flowd_uid == rec.runner.caller_uid {
            out.push(R::SharedServiceUid {
                uid: rec.runner.caller_uid,
            });
        }
        if rec.runner.kernel != s.host.kernel {
            out.push(R::RunnerKernelDiffers {
                runner: rec.runner.kernel.clone(),
                run: s.host.kernel.clone(),
            });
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
        out.extend(
            self.foundation
                .refusals(&rec.run)
                .into_iter()
                .map(R::Foundation),
        );
        out
    }
}
