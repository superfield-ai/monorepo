//! Placement seams. Proposal only.
use std::num::NonZeroU64;

use crate::backend::IncarnationId;

// Plan: fastenv-docker-app-profile-completion, fastenv-ext-vm-per-org, fastenv-seam-services
// Intent: distinct placement modes carry distinct obligations and evidence.
// Approach: placement is explicit; local defaults never imply org privilege.
// Status: shared vocabulary; no orchestrator call and no VM provisioning occurs. The native
//         placement variant is deliberately absent while the sibling-versus-nested owner decision is
//         open (see `SiblingPlacementDecision` below, runtime-sibling-placement-decision).
#[derive(Debug, Clone)]
pub enum PlacementIntent {
    DockerLocal {
        image_digest: [u8; 32],
    },
    DockerLocalApp {
        app_id: String,
        image_digest: [u8; 32],
    },
    OrgVm {
        org: String,
        image_digest: [u8; 32],
        approved_endpoint_names: Vec<String>,
    },
    Unspecified,
}
#[derive(Debug, Clone)]
pub enum Obligation {
    PreparedIdentityRequired,
    SenderBindingRequired,
    HardStorageBound,
    DeadlineAndCancellation,
    ApprovedImageMapping,
    GrantedNetwork,
    RecursiveContainment,
    IndependentParentAuthority,
    PolicyTighteningFence,
    DescendantCleanup,
    VendorLoginCompatibility,
    MonitoredProxySecrecy,
}
/// Throwaway review list for the synthesis example; not consulted by any admission path.
pub fn lifecycle_obligations() -> Vec<Obligation> {
    vec![
        Obligation::PreparedIdentityRequired,
        Obligation::SenderBindingRequired,
        Obligation::HardStorageBound,
        Obligation::DeadlineAndCancellation,
        Obligation::ApprovedImageMapping,
        Obligation::GrantedNetwork,
    ]
}

// Plan: fastenv-docker-app-profile-completion
// Intent: the local-app subset supported Compose workloads need, each case on a real engine.
// Approach: the optional `docker` module keeps refusing a requirement until its conformance case passes;
//           this list names the cases, it never marks one supported.
// Status: delivered in `crates/fastenv/src/docker` (feature `docker`) and the `local-app` conformance
//         cases in `conformance/cases.rs`. This enum is vocabulary only and no admission path reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalAppRequirement {
    RetainedSingleWriterVolume,
    ReadOnlyFile,
    LocalNetworking,
    DeclaredIngress,
    Readiness,
    BoundedLogs,
    ImageAuthorization,
    PersistentAdapterRecovery,
}

// Plan: fastenv-ext-vm-per-org
// Intent: an org-keyed VM lifecycle with a guest fastenv service and authenticated bounded host/guest
//         transport; hosts without approved optional prerequisites refuse the VM profile.
// Approach: explicit boot/start/stop/adopt/reboot/cleanup on one org's VM; no cross-org mount or reuse.
//           The design is `crates/fastenv/docs/ext-vm-design.md` (fastenv-ext-vm-design); its record is `OrgVmDesignQuestion`.
// Status: `org_vm::OrgVmSupervisor` implements the trait (explicit boot, adopt, stop and cleanup, generation
//         fenced, refusing before any side effect). It is proven only against a stand-in VMM: no guest has
//         booted, no provider lists the profile, and `Capabilities::admit` does not admit it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OrgVmPrerequisite {
    Kvm,
    ApprovedKernel,
    ApprovedGuestImage,
    HostGuestTransport,
    OperatorConfiguration,
}
pub trait OrgVmLifecycle {
    type VmHandle;
    type Error;
    /// Refuses, naming each missing prerequisite, before any side effect.
    fn preflight(&self, intent: &PlacementIntent) -> Result<(), Vec<OrgVmPrerequisite>>;
    fn boot(
        &self,
        intent: &PlacementIntent,
        generation: NonZeroU64,
    ) -> Result<Self::VmHandle, Self::Error>;
    fn adopt(&self, org: &str) -> Result<Option<Self::VmHandle>, Self::Error>;
    fn stop_and_clean(&self, vm: Self::VmHandle) -> Result<(), Self::Error>;
}

// Plan: fastenv-ext-vm-design
// Intent: the design of the optional org-keyed VM, recorded in canon before `fastenv-ext-vm-per-org`
//         implements it: image and kernel trust, boot/stop/adopt, limits, host/guest authentication,
//         ingress, durable data and recovery, and the VMM and KVM host prerequisites with the
//         authority each needs.
// Approach: one record per design question, naming the section of
//           `crates/fastenv/docs/ext-vm-design.md` that answers it. A question the scout could answer
//           from canon is `Designed`. A question only the owner can answer is `OwnerDecisionOpen`, and
//           it stays open here until canon records the owner's answer and this table is updated with
//           it. `require_org_vm_design` refuses while any record is not `Designed`, so a lifecycle
//           cannot cite this table as a finished design while an owner decision is open.
// Status: design recorded for seven questions. Two are owner decisions (`VmmAdoption`,
//         `KvmHostProvisioning`). The bounded prototype is `crate::org_vm`. `Designed` means written
//         down, never implemented or proven: no provider lists the org VM profile, and no guest boot
//         has run. `host_control_plane.rs` and `guest_harness.rs` (the per-project Firecracker smoke
//         path) are unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrgVmDesignQuestion {
    ImageAndKernelTrust,
    BootStopAdopt,
    ResourceLimits,
    HostGuestAuthentication,
    Ingress,
    DurableDataAndRecovery,
    /// Whether Firecracker, pinned, is an accepted external system, and whether the jailer (root) is required.
    VmmAdoption,
    /// How the invoking user is given `/dev/kvm`, and on which hosts.
    KvmHostProvisioning,
    HostGuestTransport,
}
pub const ORG_VM_DESIGN_QUESTIONS: [OrgVmDesignQuestion; 9] = [
    OrgVmDesignQuestion::ImageAndKernelTrust,
    OrgVmDesignQuestion::BootStopAdopt,
    OrgVmDesignQuestion::ResourceLimits,
    OrgVmDesignQuestion::HostGuestAuthentication,
    OrgVmDesignQuestion::Ingress,
    OrgVmDesignQuestion::DurableDataAndRecovery,
    OrgVmDesignQuestion::VmmAdoption,
    OrgVmDesignQuestion::KvmHostProvisioning,
    OrgVmDesignQuestion::HostGuestTransport,
];
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OrgVmDesignAnswer {
    /// Nothing is recorded for the question.
    Unrecorded,
    /// The design is written in canon at `section` (a heading of `crates/fastenv/docs/ext-vm-design.md`).
    Designed { section: &'static str },
    /// Only the owner can decide. `section` states the options, the recommendation and what stays refused meanwhile.
    OwnerDecisionOpen { section: &'static str },
}
#[derive(Debug, Clone)]
pub struct OrgVmDesignRecord {
    pub question: OrgVmDesignQuestion,
    pub answer: OrgVmDesignAnswer,
    /// The `OrgVmLifecycle` preflight prerequisites this question gates.
    pub gates: &'static [OrgVmPrerequisite],
}
impl OrgVmDesignQuestion {
    pub fn gates(self) -> &'static [OrgVmPrerequisite] {
        match self {
            OrgVmDesignQuestion::ImageAndKernelTrust => &[
                OrgVmPrerequisite::ApprovedKernel,
                OrgVmPrerequisite::ApprovedGuestImage,
            ],
            OrgVmDesignQuestion::VmmAdoption => &[OrgVmPrerequisite::OperatorConfiguration],
            OrgVmDesignQuestion::KvmHostProvisioning => &[OrgVmPrerequisite::Kvm],
            OrgVmDesignQuestion::HostGuestTransport
            | OrgVmDesignQuestion::HostGuestAuthentication => {
                &[OrgVmPrerequisite::HostGuestTransport]
            }
            _ => &[],
        }
    }
    /// The heading of `ext-vm-design.md` that answers this question.
    pub fn section(self) -> &'static str {
        match self {
            OrgVmDesignQuestion::ImageAndKernelTrust => "Image and kernel trust",
            OrgVmDesignQuestion::BootStopAdopt => "Boot, stop and adopt",
            OrgVmDesignQuestion::ResourceLimits => "Resource limits",
            OrgVmDesignQuestion::HostGuestAuthentication => "Host and guest authentication",
            OrgVmDesignQuestion::Ingress => "Ingress",
            OrgVmDesignQuestion::DurableDataAndRecovery => "Durable data and recovery",
            OrgVmDesignQuestion::VmmAdoption => "Owner decision: the VMM",
            OrgVmDesignQuestion::KvmHostProvisioning => "Owner decision: KVM access",
            OrgVmDesignQuestion::HostGuestTransport => "Host and guest transport",
        }
    }
}
/// Today's record, as `ext-vm-design.md` states it.
pub fn org_vm_design_record() -> Vec<OrgVmDesignRecord> {
    ORG_VM_DESIGN_QUESTIONS
        .iter()
        .map(|&question| {
            let section = question.section();
            let answer = match question {
                OrgVmDesignQuestion::VmmAdoption | OrgVmDesignQuestion::KvmHostProvisioning => {
                    OrgVmDesignAnswer::OwnerDecisionOpen { section }
                }
                _ => OrgVmDesignAnswer::Designed { section },
            };
            OrgVmDesignRecord {
                question,
                answer,
                gates: question.gates(),
            }
        })
        .collect()
}
/// Refuses, naming every question that is missing, unrecorded or an open owner decision. An empty
/// input refuses every question.
pub fn require_org_vm_design(
    records: &[OrgVmDesignRecord],
) -> Result<(), Vec<OrgVmDesignQuestion>> {
    let open: Vec<OrgVmDesignQuestion> = ORG_VM_DESIGN_QUESTIONS
        .iter()
        .copied()
        .filter(|q| {
            !records
                .iter()
                .any(|r| r.question == *q && matches!(r.answer, OrgVmDesignAnswer::Designed { .. }))
        })
        .collect();
    if open.is_empty() {
        Ok(())
    } else {
        Err(open)
    }
}

// Plan: runtime-sibling-placement-decision
// Intent: canon keeps sibling services explicitly distinct from native nesting. A sibling with a parent
//         label never counts as native recursive-containment acceptance (FastEnv PRD, owner
//         clarification of 23 October 2026; docs/technical/fastenv-nesting.md).
// Approach: the relation is explicit. `SiblingPlacementDecision` holds the decision the FastEnv PRD
//           calls open ("sibling placement versus native nested scopes") with the single state
//           `Unrecorded`, and `require_recorded` refuses until canon records it. `native_nesting_standing`
//           restates the confirmed rule only: a sibling never qualifies, and a recursive relation still
//           needs the scout's protected evidence (`conformance::acceptance::NATIVE_CONTAINMENT_PROTOTYPE`).
// Status: proposed scaffold. No decision is recorded, no placement is made, and canon is not edited.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NestingRelation {
    /// Started beside the named "parent" by the host service; the label is only a name.
    Sibling { parent_label: Option<String> },
    /// Proposed to start inside the parent's PID namespace, resource subtree and lifetime.
    Recursive { parent: IncarnationId },
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NestingStanding {
    NeverNativeNesting {
        reason: &'static str,
    },
    /// Not accepted: acceptance is the named contract's protected run, recorded in the plan.
    RequiresProtectedEvidence {
        contract_feature: &'static str,
    },
}
pub fn native_nesting_standing(relation: &NestingRelation) -> NestingStanding {
    match relation {
        NestingRelation::Sibling { .. } => NestingStanding::NeverNativeNesting {
            reason: "a sibling with a parent label is not recursive containment or parent-owned lifetime",
        },
        NestingRelation::Recursive { .. } => NestingStanding::RequiresProtectedEvidence {
            contract_feature: crate::conformance::acceptance::NATIVE_CONTAINMENT_PROTOTYPE.feature,
        },
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SiblingPlacementDecision {
    /// The owner has not decided. Recorded only in crates/fastenv/docs/prd.md and melt/docs/decisions.md.
    Unrecorded,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionUnrecorded {
    pub decision: &'static str,
    pub canonical_docs: &'static [&'static str],
}
impl SiblingPlacementDecision {
    pub fn require_recorded(&self) -> Result<(), DecisionUnrecorded> {
        match self {
            SiblingPlacementDecision::Unrecorded => Err(DecisionUnrecorded {
                decision: "sibling placement versus native nested scopes",
                canonical_docs: &["crates/fastenv/docs/prd.md", "melt/docs/decisions.md"],
            }),
        }
    }
}
