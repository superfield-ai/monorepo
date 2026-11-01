//! Product acceptance evidence contracts. A record shape and a refusal check only: no case runs, no
//! journey is driven and no pass is recorded. No route, worker, test or CI step reads this module; only the
//! compile-only example `examples/customer_work_review.rs` imports it.
//!
//! FastEnv's `conformance::acceptance` holds the same idea for runtime contracts. Platform may link only
//! Melt and Wham (`scripts/product-deps.toml`), and the library links melt-runtime only as a
//! dev-dependency, so this is a smaller product-level copy with Platform's own evidence terms (public
//! API, tenant canary, protected versus advisory). Converging them is a buy-versus-build step 7 decision.

// Plan: platform-hosting-ui-product-acceptance, platform-org-vm-acceptance,
//       platform-runtime-vision-acceptance, platform-tasks-ci-acceptance
// Intent: name, before any run, the cases each product acceptance must record through public APIs and
//         real processes, and the substitutes that must fail it: direct library or queue calls,
//         self-hosting fixtures, caller success strings, stale receipts and developer-profile evidence.
// Approach: one static contract per feature; `AcceptanceContract::refusals` returns only reasons to
//           refuse a recorded run. There is no accepted state, and a contract at `PROPOSED_VERSION`
//           always refuses. Acceptance is the feature's protected run, recorded in the plan.
// Status: proposed scaffold. Case ids are proposals; nothing here is evidence.
pub const PROPOSED_VERSION: u32 = 0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidenceClass {
    /// A developer host or component run. Never product acceptance.
    Advisory,
    /// A protected runner on the admitted profile.
    Protected,
}

/// A shortcut that must make a product acceptance fail if a run used it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Substitute {
    DirectLibraryCall,
    DirectQueueOrRuntimeCall,
    SelfHostingFixture,
    CallerSuccessString,
    StaleOrReplayedReceipt,
    DeveloperProfileEvidence,
    CrossWiredTenantBinding,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaseRole {
    Positive,
    Refusal,
    DefeatRun,
}

#[derive(Debug, Clone, Copy)]
pub struct RequiredCase {
    pub id: &'static str,
    pub role: CaseRole,
    pub claim: &'static str,
    /// The case must enter through public Platform APIs, not a library or queue call.
    pub public_api: bool,
    pub real_processes: &'static [&'static str],
}

/// What tier of evidence a contract accepts. Decided 31 October 2026 (`docs/engineering-strategy.md`,
/// section 4, "Protected proof is not required"): advisory evidence may be accepted, and it is never
/// labelled protected. A contract that has not been moved to `AdvisoryAccepted` keeps refusing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidencePolicy {
    ProtectedRequired,
    AdvisoryAccepted,
}

#[derive(Debug, Clone, Copy)]
pub struct AcceptanceContract {
    pub feature: &'static str,
    pub version: u32,
    pub evidence: EvidencePolicy,
    pub cases: &'static [RequiredCase],
}

/// What a run recorded, copied as unverified data.
#[derive(Debug, Clone)]
pub struct RecordedRun {
    pub feature: String,
    pub head: String,
    pub base: String,
    pub provider: String,
    pub profile: String,
    pub host: String,
    pub class: EvidenceClass,
    pub cases: Vec<RecordedCase>,
}
#[derive(Debug, Clone)]
pub struct RecordedCase {
    pub id: String,
    pub executed_assertions: u32,
    /// Why the case did not run, if it did not. A skip is never a pass.
    pub skipped: Option<String>,
    pub failed: Option<String>,
    pub via_public_api: bool,
    pub observed_processes: Vec<String>,
    pub substitutes_used: Vec<Substitute>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcceptanceRefusal {
    ContractIsProposal {
        feature: &'static str,
    },
    NoRecordedRun {
        feature: &'static str,
    },
    WrongFeature {
        recorded: String,
    },
    MissingField {
        field: &'static str,
    },
    AdvisoryEvidence,
    MissingCase {
        case: &'static str,
    },
    Skipped {
        case: &'static str,
        reason: String,
    },
    Failed {
        case: &'static str,
        reason: String,
    },
    NoAssertions {
        case: &'static str,
    },
    NotThroughPublicApi {
        case: &'static str,
    },
    MissingRealProcess {
        case: &'static str,
        process: &'static str,
    },
    SubstituteUsed {
        case: &'static str,
        substitute: Substitute,
    },
}

impl AcceptanceContract {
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
        for (field, value) in [
            ("head", &run.head),
            ("base", &run.base),
            ("provider", &run.provider),
            ("profile", &run.profile),
            ("host", &run.host),
        ] {
            if value.trim().is_empty() {
                out.push(R::MissingField { field });
            }
        }
        if run.class != EvidenceClass::Protected
            && self.evidence == EvidencePolicy::ProtectedRequired
        {
            out.push(R::AdvisoryEvidence);
        }
        for case in self.cases {
            let Some(recorded) = run.cases.iter().find(|c| c.id == case.id) else {
                out.push(R::MissingCase { case: case.id });
                continue;
            };
            if let Some(reason) = &recorded.skipped {
                out.push(R::Skipped {
                    case: case.id,
                    reason: reason.clone(),
                });
            }
            if let Some(reason) = &recorded.failed {
                out.push(R::Failed {
                    case: case.id,
                    reason: reason.clone(),
                });
            }
            if recorded.executed_assertions == 0 {
                out.push(R::NoAssertions { case: case.id });
            }
            if case.public_api && !recorded.via_public_api {
                out.push(R::NotThroughPublicApi { case: case.id });
            }
            for process in case.real_processes {
                if !recorded.observed_processes.iter().any(|p| p == process) {
                    out.push(R::MissingRealProcess {
                        case: case.id,
                        process,
                    });
                }
            }
            for substitute in &recorded.substitutes_used {
                out.push(R::SubstituteUsed {
                    case: case.id,
                    substitute: *substitute,
                });
            }
        }
        out
    }
}

const EDGE_WORKER_DB: &[&str] = &["platform-server", "postgres"];

// Plan: platform-hosting-ui-product-acceptance
// Intent: the Stage 5 customer journey (deploy, restart, rollback with retained data, tenant-scoped
//         telemetry, generated surface publication and actions in a browser) through public APIs, with
//         authorization, billing, quotas, retention and recovery verified on the same product.
// Approach: `tests/hosting_ui_product_acceptance.rs` runs the merged component journeys and records
//           what each observed. Single-org evidence only: the separate optional multi-org VM gate is
//           `ORG_VM_ACCEPTANCE` and is never claimed here. Advisory evidence is accepted (owner decision
//           31 October 2026). The processes named below are the ones the journeys observe at the fixture
//           tier. The real fastenv container, the real route and a database credential on the native
//           server belong to `platform-task-native-real-run` and `platform-deploy-database-and-volumes`
//           and are recorded as not observed, never as passed.
// Status: version 1. Accepted at the advisory tier only.
pub const HOSTING_UI_ACCEPTED_VERSION: u32 = 1;
const HOSTING_DEPLOY: &[&str] = &[
    "platform-server",
    "postgres",
    "melt-runtime",
    "native-provider-fixture",
    "git",
];
pub const HOSTING_UI_PRODUCT_ACCEPTANCE: AcceptanceContract = AcceptanceContract {
    feature: "platform-hosting-ui-product-acceptance",
    version: HOSTING_UI_ACCEPTED_VERSION,
    evidence: EvidencePolicy::AdvisoryAccepted,
    cases: &[
        RequiredCase { id: "hosting-deploy-restart-rollback-retained-data", role: CaseRole::Positive, public_api: true,
            claim: "deploy, restart and roll back a customer app with its retained project volume", real_processes: HOSTING_DEPLOY },
        RequiredCase { id: "hosting-tenant-scoped-telemetry", role: CaseRole::Positive, public_api: true,
            claim: "telemetry reads return only the caller tenant's data, and retention expires it", real_processes: &["platform-server", "postgres", "collector"] },
        RequiredCase { id: "hosting-surface-publication-journey", role: CaseRole::Positive, public_api: true,
            claim: "a generated surface publishes, its actions complete in a browser, and it is revoked", real_processes: &["platform-server", "postgres", "browser"] },
        RequiredCase { id: "hosting-billing-quota-retention-recovery", role: CaseRole::Positive, public_api: true,
            claim: "billing, quotas, authorization and owner key-loss recovery hold on the deployed product", real_processes: &["platform-server", "postgres", "git"] },
        RequiredCase { id: "hosting-defeat-fixture-or-cross-tenant", role: CaseRole::DefeatRun, public_api: true,
            claim: "a self-hosting or direct-library fixture, or a cross-wired tenant binding, fails acceptance", real_processes: &["platform-server", "postgres"] },
    ],
};

// Plan: platform-org-vm-acceptance
// Intent: two real org workloads with separate VM authority, ingress, queues, volumes and credential
//         sessions, with no cross-org socket, endpoint, layer, volume or secret access through normal
//         operation and host/guest recovery; unsupported hosts stay refused.
// Approach: `tests/org_vm_acceptance.rs` runs the merged two-org Platform journeys (public API, fixture provider)
//           and fastenv's org VM lifecycle and channel tests (a stand-in VMM) at the same time, and judges the
//           record against this contract. Advisory evidence is accepted (owner decision 31 October 2026). Each VM
//           case names one real Firecracker VM per org. None has run: both owner decisions of
//           `crates/fastenv/docs/ext-vm-design.md` (the VMM, KVM access) are open, and no provider lists the
//           profile, so Platform reaches the org VM only by a direct library call against a stand-in.
// Status: version 1. The gate refuses: the real VMs are not observed and the VM layer is not behind a public API.
//         `ORG_VM_GATE_OPEN_REASONS` lists exactly why. Multi-org hosting stays refused (`deploy_executor::ORG_VM_PROFILE`).
pub const ORG_VM_CONTRACT_VERSION: u32 = 1;
/// The real VMM process of each org. A stand-in VMM is not one.
pub const ORG_VM_REAL_VMS: &[&str] = &["firecracker-org-a", "firecracker-org-b"];
const TWO_ORG_VMS: &[&str] = &[
    "platform-server",
    "postgres",
    "fastenv-org-vm-supervisor",
    "firecracker-org-a",
    "firecracker-org-b",
];
pub const ORG_VM_ACCEPTANCE: AcceptanceContract = AcceptanceContract {
    feature: "platform-org-vm-acceptance",
    version: ORG_VM_CONTRACT_VERSION,
    evidence: EvidencePolicy::AdvisoryAccepted,
    cases: &[
        RequiredCase {
            id: "orgvm-two-orgs-deploy-task-git",
            role: CaseRole::Positive,
            public_api: true,
            claim: "two orgs deploy, run a queued task and push Git at the same time",
            real_processes: TWO_ORG_VMS,
        },
        RequiredCase {
            id: "orgvm-no-cross-org-access",
            role: CaseRole::Refusal,
            public_api: true,
            claim: "no control socket, endpoint, layer, volume or secret crosses orgs",
            real_processes: TWO_ORG_VMS,
        },
        RequiredCase {
            id: "orgvm-stop-reboot-adopt-restore",
            role: CaseRole::Positive,
            public_api: true,
            claim: "VM stop, reboot, adoption and data restore keep isolation",
            real_processes: TWO_ORG_VMS,
        },
        RequiredCase {
            id: "orgvm-unsupported-host-refused",
            role: CaseRole::Refusal,
            public_api: true,
            claim: "a host without the approved prerequisites refuses the org VM profile",
            real_processes: &["platform-server", "postgres", "fastenv-org-vm-supervisor"],
        },
        RequiredCase {
            id: "orgvm-defeat-cross-wired-binding",
            role: CaseRole::DefeatRun,
            public_api: false,
            claim: "a cross-wired org endpoint, volume or session binding trips the tenant canary",
            real_processes: TWO_ORG_VMS,
        },
    ],
};

/// Why the org VM gate stays closed on every host this repository has run on. Each names the canon that would
/// change it. The acceptance test asserts the recorded refusals are exactly these, so a new gap fails by name.
pub const ORG_VM_GATE_OPEN_REASONS: &[&str] = &[
    "no real Firecracker VM per org was observed: the VMM and KVM access owner decisions are open (crates/fastenv/docs/ext-vm-design.md, section 3)",
    "the VM layer is reached by a direct library call against a stand-in VMM: no provider lists the org-vm profile, so no public Platform API reaches it",
];

// Plan: platform-runtime-vision-acceptance
// Intent: real Platform edge, worker and database on native profiles; the existing Git round trip
//         preserved; an authenticated queued task from scale zero with one deduplicated effect through
//         the public request, status, cancel and artifact APIs; rollback, exact-incarnation adoption,
//         credential denial and monitoring, cancellation, with no hidden provider fallback.
// Approach: checked against this contract; direct queue or runtime calls alone refuse.
// Status: proposed scaffold. platform/tests/git_roundtrip.sh is unchanged and was not run.
const NATIVE_ONE_ORG: &[&str] = &[
    "platform-edge",
    "platform-worker",
    "postgres",
    "melt-runtime",
    "fastenv",
    "ccsd",
];
pub const RUNTIME_VISION_ACCEPTANCE: AcceptanceContract = AcceptanceContract {
    feature: "platform-runtime-vision-acceptance",
    version: PROPOSED_VERSION,
    evidence: EvidencePolicy::ProtectedRequired,
    cases: &[
        RequiredCase {
            id: "vision-git-roundtrip",
            role: CaseRole::Positive,
            public_api: true,
            claim: "platform/tests/git_roundtrip.sh passes on the native deployment",
            real_processes: NATIVE_ONE_ORG,
        },
        RequiredCase {
            id: "vision-queued-task-from-zero",
            role: CaseRole::Positive,
            public_api: true,
            claim:
                "an authenticated task starts a worker from zero over QUIC and completes one effect",
            real_processes: NATIVE_ONE_ORG,
        },
        RequiredCase {
            id: "vision-rollback-and-adoption",
            role: CaseRole::Positive,
            public_api: true,
            claim: "a bad release rolls back and adoption targets the exact incarnation",
            real_processes: NATIVE_ONE_ORG,
        },
        RequiredCase {
            id: "vision-credential-denial-and-monitoring",
            role: CaseRole::Refusal,
            public_api: true,
            claim: "another principal's endpoint or secret is denied and monitored",
            real_processes: NATIVE_ONE_ORG,
        },
        RequiredCase {
            id: "vision-cancellation-no-fallback",
            role: CaseRole::Positive,
            public_api: true,
            claim: "cancellation completes with no hidden provider fallback",
            real_processes: NATIVE_ONE_ORG,
        },
        RequiredCase {
            id: "vision-defeat-lost-completion",
            role: CaseRole::DefeatRun,
            public_api: true,
            claim: "losing task completion after the effect still yields one business effect",
            real_processes: NATIVE_ONE_ORG,
        },
    ],
};

// Plan: platform-tasks-ci-acceptance
// Intent: the Stage 4 public CI and task journey: a CI request whose flowd receipt binds source SHA,
//         workflow, policy and tenant; an isolated task with retrievable artifacts and logs; quotas, 402
//         admission and idempotent usage under dispatcher failure.
// Approach: `tests/tasks_ci_product_acceptance.rs` runs the merged component tests by exact name and judges
//           the record against this contract. Receipt verification is the binary's `ci_runs::verify`
//           (platform-ci-request-executor); the flowd adapter is proved over a real flowd v2 service by
//           ctl's `forge-ci` test `platform_executor` (platform-ci-protected-flowd-dispatch).
//           Advisory evidence is accepted (owner decision 31 October 2026, `docs/engineering-strategy.md`
//           section 4, "Protected proof is not required"). It is never labelled protected: the receipts in
//           these runs are signed by a test key or by a developer-uid flowd. A real task container, source
//           delivery and output files belong to `platform-task-native-real-run` and are recorded as not
//           observed, never as passed.
// Status: version 1. Accepted at the advisory tier only.
pub const TASKS_CI_ACCEPTED_VERSION: u32 = 1;
const CI_JOURNEY: &[&str] = &[
    "platform-server",
    "postgres",
    "ci-executor-fixture",
    "flowd",
];
const NATIVE_TASK: &[&str] = &[
    "platform-server",
    "postgres",
    "melt-runtime",
    "native-provider-fixture",
    "git",
];
pub const TASKS_CI_ACCEPTANCE: AcceptanceContract = AcceptanceContract {
    feature: "platform-tasks-ci-acceptance",
    version: TASKS_CI_ACCEPTED_VERSION,
    evidence: EvidencePolicy::AdvisoryAccepted,
    cases: &[
        RequiredCase { id: "tasksci-ci-signed-receipt-binding", role: CaseRole::Positive, public_api: true,
            claim: "submit, retry and cancel CI; a flowd receipt binds SHA, workflow, policy and tenant", real_processes: CI_JOURNEY },
        RequiredCase { id: "tasksci-stale-replayed-developer-receipt", role: CaseRole::Refusal, public_api: true,
            claim: "stale, replayed and developer-profile receipts never turn a request green", real_processes: CI_JOURNEY },
        RequiredCase { id: "tasksci-isolated-task-artifacts", role: CaseRole::Positive, public_api: true,
            claim: "a task on the native provider interface returns its artifacts and logs; expiry and cancellation hold", real_processes: NATIVE_TASK },
        RequiredCase { id: "tasksci-cross-project-secret-denied", role: CaseRole::Refusal, public_api: true,
            claim: "cross-project and secret access is denied", real_processes: NATIVE_TASK },
        RequiredCase { id: "tasksci-quota-402-idempotent-usage", role: CaseRole::Positive, public_api: true,
            claim: "pre-work quotas and 402 admission hold and usage stays idempotent across dispatcher failures", real_processes: EDGE_WORKER_DB },
        RequiredCase { id: "tasksci-defeat-substitutes", role: CaseRole::DefeatRun, public_api: true,
            claim: "direct-library execution, a caller success string, a stale receipt or an orphan task fails", real_processes: EDGE_WORKER_DB },
    ],
};

/// The evidence class of a flowd receipt. Protected only when the signer is an installed protected flowd that
/// this run observed. A receipt's own `install_profile` field is a claim by whoever signed it, so a test key
/// that writes `protected` is still advisory. Owner decision 31 October 2026: advisory is accepted, never
/// labelled protected.
pub fn receipt_evidence_class(
    install_profile: &str,
    protected_install_observed: bool,
) -> EvidenceClass {
    if install_profile == "protected" && protected_install_observed {
        EvidenceClass::Protected
    } else {
        EvidenceClass::Advisory
    }
}

/// Throwaway list for the synthesis example.
pub const PRODUCT_ACCEPTANCE: [AcceptanceContract; 4] = [
    HOSTING_UI_PRODUCT_ACCEPTANCE,
    ORG_VM_ACCEPTANCE,
    RUNTIME_VISION_ACCEPTANCE,
    TASKS_CI_ACCEPTANCE,
];
