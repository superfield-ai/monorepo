//! The default-change gate in front of the native provider (feature `melt-runtime-native-default`).
//!
//! This module is the gate, not the switch. It changes no default, selects no provider and starts nothing. The
//! legacy launcher stays the default. Whether the production default ever moves to the native provider is an open
//! owner decision (`docs/decisions.md`, `docs/design/deploy.md` "Provider and profile selection"), and the gate
//! reports that decision as a refusal until a caller says it was recorded.
//!
//! The gate reads a matrix: one row per existing Melt consumer, with its real profile (user, image, mounts, network,
//! credentials), the native capabilities that profile needs and the native provider does not have, and the proofs
//! that exist. A change is accepted only when every consumer has, on the native provider, a proof of each required
//! kind at an acceptable tier and on the cutover base. Proofs of the legacy launcher are a baseline for comparison
//! and never count. A refusal of a required capability is a gap, never a passed workload.
//!
//! The matrix of [`today`] is built from the evidence that exists in the tree. The helper rows take their gaps from
//! `testrt::native_refusals`, so the matrix moves when the recorded observation moves. The delivery gaps
//! (`env-delivery`, `file-delivery`, `incarnation-env`) come from what the native provider declares
//! ([`DeliveryDeclared`]), so a gap closes only where a capability declares it. Run it with
//! `melt native-default-gate`. See `docs/design/deploy.md`, "Native default gate".

use std::collections::BTreeSet;
use std::fmt;

use fastenv::backend::Capabilities;

use crate::testrt::{native_refusals, NATIVE_OBSERVED};

/// How much a proof shows, weakest first. The owner decision of 31 October 2026 (`docs/engineering-strategy.md`,
/// "Protected proof is not required") makes advisory evidence enough to accept, so [`MIN_TIER`] is
/// [`Tier::RealAdvisory`]. A test double or a refusal judgement is never enough: the claim is about real consumers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    /// Nothing ran the consumer: a type check or a refusal judgement.
    Unit,
    /// A stateful double or a fixture served the provider side. No real fastenv server ran.
    Fixture,
    /// A real process on the real provider, advisory.
    RealAdvisory,
    /// A protected run (sandbox, recorded commit). Never claimed by this record.
    Protected,
}

/// The lowest tier a proof may have.
pub const MIN_TIER: Tier = Tier::RealAdvisory;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ProofKind {
    UsefulWork,
    Failure,
    Rollback,
    /// The applicable native assurance: the confinement or profile claim the consumer depends on.
    Assurance,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Legacy,
    Native,
}

#[derive(Debug, Clone)]
pub struct Proof {
    pub provider: Provider,
    pub kind: ProofKind,
    pub tier: Tier,
    /// The commit the proof was taken on. Fresh only when it equals the cutover base.
    pub base: String,
    /// The test or run that holds it.
    pub evidence: String,
}

/// A capability the consumer's profile needs and the native provider does not have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gap {
    pub field: String,
    pub capability: String,
}

#[derive(Debug, Clone)]
pub struct Consumer {
    pub id: String,
    pub what: String,
    pub user: String,
    pub image: String,
    pub mounts: String,
    pub network: String,
    pub credentials: String,
    /// `Some(reason)` when the consumer never runs on the native provider (a ramp, for example). It then needs
    /// no native proof, and the reason is printed.
    pub not_native: Option<String>,
    pub gaps: Vec<Gap>,
    pub required: Vec<ProofKind>,
    pub proofs: Vec<Proof>,
    /// Tests that show the refusal is named and falls back to nothing. Informational: a refusal is not a proof.
    pub refusal_evidence: Vec<String>,
}

/// Every consumer the matrix must hold. A matrix without one of these is refused, so a row cannot be dropped.
pub const REQUIRED_CONSUMERS: &[&str] = &[
    "testpg",
    "testpg-pgvector",
    "testmail",
    "melt-deploy-apps",
    "compose-ramp",
    "scheduler-agent-flow",
    "platform-task-executor",
    "platform-deploy-executor",
    "examples",
    "melt-typical-app-profile",
];

/// One recorded run of the typical app profile against the real fastenv server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RealRun {
    /// The day it ran, `YYYY-MM-DD`.
    pub date: &'static str,
    /// The commit it ran at. The proof's base is this commit, never [`EVIDENCE_BASE`], so a run on another
    /// commit than the cutover base is refused as stale.
    pub commit: &'static str,
    /// The evidence line `melt-cli/tests/native_typical_real.rs` printed.
    pub evidence: &'static str,
}

/// The run of the typical app profile against the real fastenv server, when one was recorded. Only a recorded
/// run adds a `RealAdvisory` proof to the row. Recorded on the developer host, advisory: all eight steps of
/// `native_typical_real.rs` ran, with the installed `/usr/local/libexec/fastenv/fastenv-ns` on the throwaway
/// rootless server (feature `melt-native-typical-real-run-on-host`, `docs/design/deploy.md`).
pub const TYPICAL_REAL_RUN: Option<RealRun> = Some(RealRun {
    date: "2026-11-06",
    commit: "ecd01508",
    evidence: "RealAdvisory on ecd01508: melt deploy of the typical profile on fastenv-native (throwaway server, fastenv-ns /usr/local/libexec/fastenv/fastenv-ns)",
});

/// The commit the recorded test files exist at. The gate does not rerun them.
pub const EVIDENCE_BASE: &str = "5bf421f1";

/// What a native provider declares about handing a job what its spec carries besides the command: the spec's
/// `env`, its `files`, and the incarnation under `incarnation_env`. A delivery gap closes only where this says
/// the provider declares it. Feature `melt-native-gaps-after-fastenv-delivery`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeliveryDeclared {
    /// The spec's `env` reaches the job (`env-delivery`).
    pub env: bool,
    /// The spec's `files` reach the job at their paths (`file-delivery`).
    pub files: bool,
    /// The provider hands the job its incarnation in the variable `incarnation_env` names (`incarnation-env`).
    pub incarnation_env: bool,
}

impl DeliveryDeclared {
    /// A provider that declares no delivery. Every delivery gap stays.
    pub const NONE: DeliveryDeclared = DeliveryDeclared {
        env: false,
        files: false,
        incarnation_env: false,
    };

    /// Read the declaration off a provider's version 1 `Capabilities`. Only `incarnation_env` is a field there.
    /// The version 1 server sets it to its launcher's `delivers_env()` (`crates/fastenv/src/wire_server.rs`)
    /// and refuses a spec's `env` by name (`env-delivery`) exactly where it is false, so it declares the
    /// environment as well. No field declares file delivery, so `files` is never read as declared here, even
    /// though the server's `NsHold` launcher delivers files: a gap is not closed by a launcher fact the
    /// provider's capabilities do not state.
    pub fn from_capabilities(caps: &Capabilities) -> DeliveryDeclared {
        DeliveryDeclared {
            env: caps.incarnation_env,
            files: false,
            incarnation_env: caps.incarnation_env,
        }
    }
}

/// What the real version 1 server declares, as [`DeliveryDeclared::from_capabilities`] reads it. `fastenv serve`
/// always launches through `NsHold` (`wire_serve::launcher_for`), whose `delivers_env()` is true on every
/// installed fastenv-ns, so the server declares `incarnation_env` (merge of
/// `fastenv-server-delivers-job-env-and-files`). File delivery is declared by no capability field, so
/// `file-delivery` stays. The declaration is read from the code. The real-server run of the typical profile
/// ([`TYPICAL_REAL_RUN`]) saw the server declare it.
pub const NATIVE_DELIVERY: DeliveryDeclared = DeliveryDeclared {
    env: true,
    files: false,
    incarnation_env: true,
};

/// One kind of delivery a consumer's profile needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// The spec's `env` (field `env`, capability `env-delivery`).
    Env,
    /// Secrets as spec `files` (field `secrets`, capability `file-delivery`).
    Files,
    /// `MELT_INCARNATION_ID` through `incarnation_env` (capability `incarnation-env`).
    Incarnation,
}

/// The gaps of `needs` that `declared` does not cover, in the order of `needs`.
pub fn delivery_gaps(needs: &[Delivery], declared: &DeliveryDeclared) -> Vec<Gap> {
    needs
        .iter()
        .filter_map(|n| match n {
            Delivery::Env if !declared.env => Some(gap("env", "env-delivery")),
            Delivery::Files if !declared.files => Some(gap("secrets", "file-delivery")),
            Delivery::Incarnation if !declared.incarnation_env => {
                Some(gap("env.MELT_INCARNATION_ID", "incarnation-env"))
            }
            _ => None,
        })
        .collect()
}

pub struct GateInput {
    pub consumers: Vec<Consumer>,
    /// The commit the default would change on. Evidence on another commit is stale.
    pub cutover_base: String,
    pub min_tier: Tier,
    /// True only when the owner decision to move the default is recorded in canon. Today it is not.
    pub owner_decision_recorded: bool,
    /// What the native provider declares about delivery, which the matrix's delivery gaps were built from.
    pub delivery: DeliveryDeclared,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    OwnerDecisionOpen,
    MissingConsumer(String),
    ProfileUnsupported {
        consumer: String,
        gaps: Vec<Gap>,
    },
    MissingProof {
        consumer: String,
        kind: ProofKind,
    },
    WeakerTier {
        consumer: String,
        kind: ProofKind,
        best: Tier,
        need: Tier,
    },
    StaleBase {
        consumer: String,
        kind: ProofKind,
        proof_base: String,
        cutover_base: String,
    },
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::OwnerDecisionOpen => write!(
                f,
                "owner decision: moving the default to the native provider is not recorded"
            ),
            Refusal::MissingConsumer(c) => write!(f, "{c}: consumer is missing from the matrix"),
            Refusal::ProfileUnsupported { consumer, gaps } => {
                let g: Vec<String> = gaps
                    .iter()
                    .map(|g| format!("{} (missing {})", g.field, g.capability))
                    .collect();
                write!(f, "{consumer}: profile unsupported: {}", g.join(", "))
            }
            Refusal::MissingProof { consumer, kind } => {
                write!(f, "{consumer}: no native {kind:?} proof")
            }
            Refusal::WeakerTier {
                consumer,
                kind,
                best,
                need,
            } => write!(
                f,
                "{consumer}: native {kind:?} proof is {best:?}, need at least {need:?}"
            ),
            Refusal::StaleBase {
                consumer,
                kind,
                proof_base,
                cutover_base,
            } => write!(
                f,
                "{consumer}: native {kind:?} proof is on {proof_base}, cutover base is {cutover_base}"
            ),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Verdict {
    pub refusals: Vec<Refusal>,
}

impl Verdict {
    /// True only when nothing refuses. Even then the gate changes nothing: the caller makes the switch.
    pub fn accepted(&self) -> bool {
        self.refusals.is_empty()
    }
}

/// Judge the matrix. Every reason is returned, not only the first.
pub fn evaluate(input: &GateInput) -> Verdict {
    let mut out = Vec::new();
    if !input.owner_decision_recorded {
        out.push(Refusal::OwnerDecisionOpen);
    }
    let have: BTreeSet<&str> = input.consumers.iter().map(|c| c.id.as_str()).collect();
    for want in REQUIRED_CONSUMERS {
        if !have.contains(want) {
            out.push(Refusal::MissingConsumer((*want).to_string()));
        }
    }
    for c in &input.consumers {
        if c.not_native.is_some() {
            continue;
        }
        if !c.gaps.is_empty() {
            out.push(Refusal::ProfileUnsupported {
                consumer: c.id.clone(),
                gaps: c.gaps.clone(),
            });
        }
        for &kind in &c.required {
            let native: Vec<&Proof> = c
                .proofs
                .iter()
                .filter(|p| p.provider == Provider::Native && p.kind == kind)
                .collect();
            let Some(best) = native.iter().map(|p| p.tier).max() else {
                out.push(Refusal::MissingProof {
                    consumer: c.id.clone(),
                    kind,
                });
                continue;
            };
            let strong: Vec<&&Proof> = native.iter().filter(|p| p.tier >= input.min_tier).collect();
            if strong.is_empty() {
                out.push(Refusal::WeakerTier {
                    consumer: c.id.clone(),
                    kind,
                    best,
                    need: input.min_tier,
                });
                continue;
            }
            if !strong.iter().any(|p| p.base == input.cutover_base) {
                out.push(Refusal::StaleBase {
                    consumer: c.id.clone(),
                    kind,
                    proof_base: strong[0].base.clone(),
                    cutover_base: input.cutover_base.clone(),
                });
            }
        }
    }
    Verdict { refusals: out }
}

fn gap(field: &str, capability: &str) -> Gap {
    Gap {
        field: field.into(),
        capability: capability.into(),
    }
}

fn proof(provider: Provider, kind: ProofKind, tier: Tier, evidence: &str) -> Proof {
    Proof {
        provider,
        kind,
        tier,
        base: EVIDENCE_BASE.into(),
        evidence: evidence.into(),
    }
}

fn helper_gaps(profile: &crate::testrt::HelperProfile) -> Vec<Gap> {
    native_refusals(profile, &NATIVE_OBSERVED)
        .into_iter()
        .map(|r| Gap {
            field: r.field.to_string(),
            capability: r.capability.to_string(),
        })
        .collect()
}

fn helper(id: &str, profile: &crate::testrt::HelperProfile, user: &str, mounts: &str) -> Consumer {
    use ProofKind::*;
    Consumer {
        id: id.into(),
        what: format!("test helper `{}`; its dependents are nexum's testdb, melt-data, melt-runbook and Platform test suites", profile.helper),
        user: user.into(),
        image: profile.image.clone(),
        mounts: mounts.into(),
        network: format!("loopback publication of {:?}; readiness {}", profile.loopback_ports, profile.readiness),
        credentials: "a generated password held in the test process; no external credential".into(),
        not_native: None,
        gaps: helper_gaps(profile),
        required: vec![UsefulWork, Failure, Assurance],
        proofs: vec![
            proof(Provider::Legacy, UsefulWork, Tier::RealAdvisory, "melt-runtime/tests/testpg.rs, testpg_images.rs, testpg_shared.rs (legacy launcher)"),
        ],
        refusal_evidence: vec![
            "melt-runtime/tests/testhelpers_native.rs: the native request is refused by field and never falls back".into(),
        ],
    }
}

/// The matrix built from the evidence in the tree at [`EVIDENCE_BASE`], with the real server's declared
/// delivery ([`NATIVE_DELIVERY`]). Nothing in it is claimed beyond that.
pub fn inventory() -> Vec<Consumer> {
    inventory_for(&NATIVE_DELIVERY)
}

/// The matrix with its delivery gaps taken from `declared`. Every other gap and proof is as [`inventory`].
#[allow(clippy::vec_init_then_push)]
pub fn inventory_for(declared: &DeliveryDeclared) -> Vec<Consumer> {
    use ProofKind::*;
    let image_and_volume = || {
        vec![
            gap("image", "image-tree-mount"),
            gap("volumes", "volume-mount"),
        ]
    };
    // What the native provider does not declare it delivers into a job, though the spec carries it. A gap
    // closes only where `declared` says the provider declares it.
    let delivery = || delivery_gaps(&[Delivery::Env, Delivery::Files], declared);
    let app_gaps = || {
        let mut g = image_and_volume();
        g.extend(delivery());
        g.extend([
            gap("user", "startup-user"),
            gap("ports", "port-publication"),
            gap("network", "host-or-bridge-network"),
            gap("credentials.ccsd-proxy", "ccsd_proxy_activation"),
        ]);
        g
    };
    let mut v = Vec::new();
    v.push(helper(
        "testpg",
        &crate::testpg::TestPg::profile(crate::testpg::IMAGE),
        "image starts as root and drops to `postgres`",
        "image file tree as the root; a writable data volume",
    ));
    v.push(helper(
        "testpg-pgvector",
        &crate::testpg::TestPg::profile(crate::testpg::PGVECTOR_IMAGE),
        "image starts as root and drops to `postgres`",
        "image file tree as the root; a writable data volume",
    ));
    v.push(helper(
        "testmail",
        &crate::testmail::TestMail::profile(),
        "the image's own user",
        "image file tree as the root; no volume",
    ));
    v.push(Consumer {
        id: "melt-deploy-apps".into(),
        what: "`melt deploy` specs (Platform itself, Postgres, edge): jobs and services".into(),
        user: "numeric user, 65532:65532 by default; root refused".into(),
        image: "digest-pinned, from an OCI layout or a registry".into(),
        mounts: "image root, read-only secrets under /run/secrets, writable volumes".into(),
        network: "private, host or bridge; declared TCP ports".into(),
        credentials: "secret files; ccsd-proxy only on the native path".into(),
        not_native: None,
        gaps: app_gaps(),
        required: vec![UsefulWork, Failure, Rollback, Assurance],
        proofs: vec![
            proof(Provider::Legacy, UsefulWork, Tier::RealAdvisory, "melt-cli/tests/deploy.rs, platform/tests/deploy.rs (legacy launcher; needs a launched container)"),
            proof(Provider::Native, UsefulWork, Tier::Fixture, "melt-runtime/tests/native_provider.rs: a_new_deploy_runs_records_desired_and_observed_and_a_second_run_adopts (stateful double)"),
            proof(Provider::Native, Failure, Tier::Fixture, "native_provider.rs: an_unhealthy_service_is_replaced_by_stopping_the_exact_observed_incarnation (double)"),
            proof(Provider::Native, Rollback, Tier::Fixture, "native_provider.rs: a_failed_gate_rolls_the_code_back_and_the_old_process_keeps_running (double)"),
            proof(Provider::Native, Assurance, Tier::Unit, "native_provider.rs: preflight_refuses_unsupported_credential_egress_and_trusted_tier_by_name"),
        ],
        refusal_evidence: vec![
            "native_provider.rs: selection_is_explicit_and_the_legacy_default_stays".into(),
            "native_provider.rs: provider_and_tier_drift_against_the_record_are_refused".into(),
            "native_provider.rs: a_data_rollback_claim_is_refused (data volumes are never rolled back)".into(),
        ],
    });
    v.push(Consumer {
        id: "compose-ramp".into(),
        what: "`melt deploy import-compose` and `export-compose`, the on-ramp and off-ramp".into(),
        user: "per the Compose file".into(),
        image: "per the Compose file, digest-pinned on import".into(),
        mounts: "named volumes, read-only root".into(),
        network: "private; host is not expressible".into(),
        credentials: "none".into(),
        not_native: Some("the ramp's output names no provider and runs on the legacy launcher or the optional container-engine adapter; it never selects the native provider".into()),
        gaps: vec![],
        required: vec![],
        proofs: vec![proof(Provider::Legacy, UsefulWork, Tier::Fixture, "melt-runtime/tests/compose_ramp.rs, melt-cli/tests/compose.rs (in-memory engine)")],
        refusal_evidence: vec![],
    });
    v.push(Consumer {
        id: "scheduler-agent-flow".into(),
        what: "the scheduler's worker launcher and the agent flow it starts".into(),
        user: "the provider chooses the job identity".into(),
        image: "digest-pinned worker image".into(),
        mounts: "none requested".into(),
        network: "declared egress only".into(),
        credentials: "none, file or ccsd-proxy per worker".into(),
        not_native: None,
        gaps: {
            let mut g = delivery_gaps(&[Delivery::Incarnation], declared);
            g.extend([
                gap("credentials.ccsd-proxy", "ccsd_proxy_activation"),
                gap("image", "image-tree-mount"),
            ]);
            g
        },
        required: vec![UsefulWork, Failure, Assurance],
        proofs: vec![
            proof(Provider::Native, UsefulWork, Tier::Fixture, "melt-runtime/tests/scheduler_launcher.rs: start_binds_the_reservation_and_every_later_call_names_the_incarnation (double)"),
            proof(Provider::Native, Failure, Tier::Fixture, "scheduler_launcher.rs: a_failed_prepare_is_failed_and_a_lost_activate_is_unknown_and_never_started_twice (double)"),
            proof(Provider::Native, Assurance, Tier::Fixture, "scheduler_launcher.rs: a_stale_epoch_starts_nothing_and_the_defeat_run_shows_it_would (double)"),
        ],
        refusal_evidence: vec!["scheduler_launcher.rs: the_launcher_owns_its_environment_and_refuses_an_incarnation_it_cannot_deliver".into()],
    });
    v.push(Consumer {
        id: "platform-task-executor".into(),
        what: "Platform's bounded task executor over `NativeJobs` (`platform/src/task_executor.rs`)".into(),
        user: "the provider chooses the job identity".into(),
        image: "catalog image, digest-pinned".into(),
        mounts: "optional source_mount (refused today); no output volume".into(),
        network: "declared egress endpoints".into(),
        credentials: "credentials_mode none only; file and ccsd-proxy refused".into(),
        not_native: None,
        gaps: vec![
            gap("source_mount", "job-root-and-volume-mounts"),
            gap("credentials_mode", "credentials.activation"),
            gap("output_files", "output-volume"),
        ],
        required: vec![UsefulWork, Failure, Assurance],
        proofs: vec![
            proof(Provider::Native, UsefulWork, Tier::Fixture, "platform/tests/task_requests.rs: two_projects_run_tasks_through_the_public_api_and_cannot_read_each_other (FixtureProvider)"),
            proof(Provider::Native, Failure, Tier::Fixture, "task_requests.rs: expiry_cancel_and_unsupported_requests_leave_no_child (FixtureProvider)"),
            proof(Provider::Native, Assurance, Tier::Fixture, "task_requests.rs: defeat_run_a_weakened_task_profile_reaches_the_provider (FixtureProvider)"),
        ],
        refusal_evidence: vec!["melt-runtime/tests/native_job.rs: an_unproven_request_is_unsupported_and_nothing_is_started".into()],
    });
    v.push(Consumer {
        id: "platform-deploy-executor".into(),
        what: "Platform's customer deploy executor over `AppHost` (`platform/src/deploy_executor.rs`)".into(),
        user: "the provider chooses the service identity".into(),
        image: "customer artifact, digest-pinned".into(),
        mounts: "image root and writable volumes with one writer".into(),
        network: "ingress through a relay, declared egress".into(),
        credentials: "none; project-postgres needs activation and is refused".into(),
        not_native: None,
        gaps: vec![
            gap("image", "image-tree-mount"),
            gap("volumes", "volume-mount"),
            gap("database.project-postgres", "credentials.activation"),
        ],
        required: vec![UsefulWork, Failure, Rollback, Assurance],
        proofs: vec![
            proof(Provider::Native, UsefulWork, Tier::Fixture, "melt-runtime/tests/native_app.rs: a_service_starts_once_reports_health_and_stops_by_its_exact_incarnation (FixtureProvider)"),
            proof(Provider::Native, Failure, Tier::Fixture, "native_app.rs: health_follows_the_provider (FixtureProvider)"),
            proof(Provider::Native, Rollback, Tier::Fixture, "native_app.rs: a_writable_volume_has_one_writer_at_a_time (FixtureProvider)"),
            proof(Provider::Native, Assurance, Tier::Fixture, "native_app.rs: what_the_provider_has_not_proven_is_unsupported_and_names_the_field"),
        ],
        refusal_evidence: vec!["platform/tests/deploy_requests.rs: deploy_unsupported_by_provider naming the field".into()],
    });
    v.push(typical_app_profile(&image_and_volume, &delivery, declared));
    v.push(Consumer {
        id: "examples".into(),
        what:
            "`melt/examples/wham-demo`: a library example, it does not deploy through the launcher"
                .into(),
        user: "none".into(),
        image: "none".into(),
        mounts: "none".into(),
        network: "none".into(),
        credentials: "none".into(),
        not_native: Some("the example depends on no launcher crate and starts no container".into()),
        gaps: vec![],
        required: vec![],
        proofs: vec![],
        refusal_evidence: vec![],
    });
    v
}

/// The typical app profile: a server, a scheduled worker, Postgres with a durable volume, secrets and one seed job
/// (`melt-cli/tests/fixtures/native/typical-app.yaml`). Its Melt mapping gaps are closed: jobs, secrets and the
/// worker's incarnation map. What stays is what the provider does not declare it delivers, and the mounts.
fn typical_app_profile(
    image_and_volume: &dyn Fn() -> Vec<Gap>,
    delivery: &dyn Fn() -> Vec<Gap>,
    declared: &DeliveryDeclared,
) -> Consumer {
    use ProofKind::*;
    let mut gaps = image_and_volume();
    gaps.extend(delivery());
    gaps.extend(delivery_gaps(&[Delivery::Incarnation], declared));
    let mut proofs = vec![
        proof(Provider::Native, UsefulWork, Tier::Fixture, "melt-runtime/tests/native_provider.rs: the_typical_profile_runs_the_seed_job_to_completion_before_the_api_is_ready (stateful double)"),
        proof(Provider::Native, Failure, Tier::Fixture, "native_provider.rs: a_failing_seed_job_fails_the_deploy_by_name_and_the_api_never_starts; native_job.rs: a_failing_seed_job_fails_the_deploy_by_name_and_starts_nothing_after_it (doubles)"),
        proof(Provider::Native, Rollback, Tier::Fixture, "native_provider.rs: a_failing_seed_job_fails_the_deploy_by_name_and_the_api_never_starts rolls the new Postgres back (double)"),
        proof(Provider::Native, Assurance, Tier::Unit, "native_provider.rs: every_unsupported_field_of_the_typical_profile_is_refused_at_once_with_no_mutation"),
    ];
    if let Some(run) = TYPICAL_REAL_RUN {
        proofs.push(Proof {
            provider: Provider::Native,
            kind: UsefulWork,
            tier: Tier::RealAdvisory,
            base: run.commit.into(),
            evidence: format!("{} ({})", run.evidence, run.date),
        });
    }
    Consumer {
        id: "melt-typical-app-profile".into(),
        what: "a backend-only Melt app on `provider: fastenv`: api, scheduled worker, Postgres, secrets, seed job".into(),
        user: "the provider's host identity, shown in the job as the image user a spec names".into(),
        image: "digest-pinned, pulled by the provider".into(),
        mounts: "image root, a writable Postgres volume, secrets as files under /run/secrets".into(),
        network: "private; declared egress, ingress and health endpoints".into(),
        credentials: "none; secrets are files".into(),
        not_native: None,
        gaps,
        required: vec![UsefulWork, Failure, Rollback, Assurance],
        proofs,
        refusal_evidence: vec![
            "melt-cli native_deploy::tests::every_field_still_unsupported_in_the_typical_profile_is_refused_by_name_at_once".into(),
            "melt-cli/tests/native_typical_real.rs: the real-server run prints each step it did not run".into(),
        ],
    }
}

/// Today's matrix against the base it was recorded on, with the owner decision open.
pub fn today() -> GateInput {
    today_for(&NATIVE_DELIVERY)
}

/// As [`today`], with the delivery gaps taken from `declared`.
pub fn today_for(declared: &DeliveryDeclared) -> GateInput {
    GateInput {
        consumers: inventory_for(declared),
        cutover_base: EVIDENCE_BASE.into(),
        min_tier: MIN_TIER,
        owner_decision_recorded: false,
        delivery: *declared,
    }
}

/// A plain-text report of the matrix and the verdict.
pub fn report(input: &GateInput, verdict: &Verdict) -> String {
    let mut s = String::new();
    s.push_str(&format!(
        "native default gate: cutover base {}, minimum tier {:?}\n",
        input.cutover_base, input.min_tier
    ));
    s.push_str(&format!(
        "native delivery declared: env {}, files {}, incarnation_env {}\n",
        input.delivery.env, input.delivery.files, input.delivery.incarnation_env
    ));
    for c in &input.consumers {
        s.push_str(&format!("\n{}: {}\n", c.id, c.what));
        s.push_str(&format!(
            "  user: {}\n  image: {}\n  mounts: {}\n  network: {}\n  credentials: {}\n",
            c.user, c.image, c.mounts, c.network, c.credentials
        ));
        if let Some(r) = &c.not_native {
            s.push_str(&format!("  not a native consumer: {r}\n"));
        }
        for g in &c.gaps {
            s.push_str(&format!("  gap: {} (missing {})\n", g.field, g.capability));
        }
        for p in &c.proofs {
            s.push_str(&format!(
                "  proof [{:?}] {:?} {:?} on {}: {}\n",
                p.provider, p.kind, p.tier, p.base, p.evidence
            ));
        }
    }
    s.push('\n');
    if verdict.accepted() {
        s.push_str("verdict: matrix accepted. The gate changes no default.\n");
    } else {
        s.push_str("verdict: REFUSED. The default stays on the legacy launcher.\n");
        for r in &verdict.refusals {
            s.push_str(&format!("  refused: {r}\n"));
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A matrix in which every native consumer has every required proof at the minimum tier on the base.
    fn passing() -> GateInput {
        let mut input = today();
        for c in &mut input.consumers {
            if c.not_native.is_some() {
                continue;
            }
            c.gaps.clear();
            c.proofs.retain(|p| p.provider == Provider::Legacy);
            for &k in &c.required.clone() {
                c.proofs.push(Proof {
                    provider: Provider::Native,
                    kind: k,
                    tier: Tier::RealAdvisory,
                    base: input.cutover_base.clone(),
                    evidence: "synthetic".into(),
                });
            }
        }
        input.owner_decision_recorded = true;
        input
    }

    fn row<'a>(i: &'a mut GateInput, id: &str) -> &'a mut Consumer {
        i.consumers.iter_mut().find(|c| c.id == id).unwrap()
    }

    #[test]
    fn today_the_gate_refuses_and_names_every_known_gap() {
        let input = today();
        let v = evaluate(&input);
        assert!(!v.accepted());
        let text = report(&input, &v);
        assert!(text.contains("REFUSED"), "{text}");
        assert!(v.refusals.contains(&Refusal::OwnerDecisionOpen));
        for id in [
            "testpg",
            "testpg-pgvector",
            "testmail",
            "melt-deploy-apps",
            "scheduler-agent-flow",
            "platform-task-executor",
            "platform-deploy-executor",
        ] {
            assert!(
                v.refusals.iter().any(
                    |r| matches!(r, Refusal::ProfileUnsupported { consumer, .. } if consumer == id)
                ),
                "{id} not refused: {text}"
            );
        }
        for r in &v.refusals {
            if let Refusal::ProfileUnsupported { consumer, gaps } = r {
                if consumer == "melt-deploy-apps" {
                    let f: Vec<&str> = gaps.iter().map(|g| g.field.as_str()).collect();
                    for want in [
                        "image",
                        "volumes",
                        "ports",
                        "secrets",
                        "network",
                        "credentials.ccsd-proxy",
                    ] {
                        assert!(f.contains(&want), "missing {want}: {f:?}");
                    }
                    // Jobs map now (feature melt-native-provider-typical-app-profile).
                    assert!(!f.contains(&"jobs"), "{f:?}");
                    // The real server declares env delivery (melt-native-gaps-after-fastenv-delivery).
                    assert!(!f.contains(&"env"), "{f:?}");
                }
            }
        }
        // No fixture or unit proof is promoted: the best native tier below the minimum is named.
        assert!(v.refusals.iter().any(|r| matches!(
            r,
            Refusal::WeakerTier {
                best: Tier::Fixture,
                ..
            }
        )));
        assert!(v
            .refusals
            .iter()
            .any(|r| matches!(r, Refusal::MissingProof { .. })));
    }

    fn caps(incarnation_env: bool) -> Capabilities {
        Capabilities {
            incarnation_root_pid: false,
            launch_env: false,
            map_user: false,
            makes_mount_points: false,
            provider: "test".into(),
            backend_version: 1,
            protocol_versions: vec![fastenv::backend::PROTOCOL_VERSION],
            tiers: vec![],
            profiles: vec![],
            credential_modes: vec![],
            operations: vec![],
            egress_endpoints: vec![],
            network_admission: Default::default(),
            ingress_endpoints: vec![],
            health_endpoints: vec![],
            job_endpoints: vec![],
            disk: None,
            durable_operations: false,
            generations: false,
            events: false,
            logs: false,
            bounds: Default::default(),
            incarnation_env,
        }
    }

    fn capabilities_of(rows: &[Consumer], id: &str) -> Vec<String> {
        rows.iter()
            .find(|c| c.id == id)
            .unwrap()
            .gaps
            .iter()
            .map(|g| g.capability.clone())
            .collect()
    }

    const DELIVERY: [&str; 3] = ["env-delivery", "file-delivery", "incarnation-env"];

    #[test]
    fn native_default_gate_closes_the_delivery_gaps_a_provider_declares() {
        let all = DeliveryDeclared {
            env: true,
            files: true,
            incarnation_env: true,
        };
        let rows = inventory_for(&all);
        for id in [
            "melt-typical-app-profile",
            "melt-deploy-apps",
            "scheduler-agent-flow",
        ] {
            let c = capabilities_of(&rows, id);
            for d in DELIVERY {
                assert!(!c.contains(&d.to_string()), "{id} still lists {d}: {c:?}");
            }
            // Gaps no declaration covers stay.
            assert!(c.contains(&"image-tree-mount".to_string()), "{id}: {c:?}");
        }
    }

    #[test]
    fn defeat_run_native_default_gate_a_provider_without_delivery_keeps_the_three_gaps() {
        let rows = inventory_for(&DeliveryDeclared::NONE);
        let typical = capabilities_of(&rows, "melt-typical-app-profile");
        for d in DELIVERY {
            assert!(typical.contains(&d.to_string()), "{d}: {typical:?}");
        }
        let apps = capabilities_of(&rows, "melt-deploy-apps");
        assert!(apps.contains(&"env-delivery".to_string()), "{apps:?}");
        assert!(apps.contains(&"file-delivery".to_string()), "{apps:?}");
        let sched = capabilities_of(&rows, "scheduler-agent-flow");
        assert!(sched.contains(&"incarnation-env".to_string()), "{sched:?}");
        // The same through the capabilities a provider reports: one that does not declare incarnation_env.
        let from = DeliveryDeclared::from_capabilities(&caps(false));
        assert_eq!(from, DeliveryDeclared::NONE);
        let typical = capabilities_of(&inventory_for(&from), "melt-typical-app-profile");
        for d in DELIVERY {
            assert!(typical.contains(&d.to_string()), "{d}: {typical:?}");
        }
    }

    #[test]
    fn native_default_gate_reads_delivery_only_from_what_the_capabilities_declare() {
        let d = DeliveryDeclared::from_capabilities(&caps(true));
        assert!(d.env && d.incarnation_env);
        // No capability field declares file delivery, so it is never read as declared.
        assert!(!d.files);
        let typical = capabilities_of(&inventory_for(&d), "melt-typical-app-profile");
        assert!(
            typical.contains(&"file-delivery".to_string()),
            "{typical:?}"
        );
        assert!(
            !typical.contains(&"env-delivery".to_string()),
            "{typical:?}"
        );
        assert!(
            !typical.contains(&"incarnation-env".to_string()),
            "{typical:?}"
        );
    }

    #[test]
    fn native_default_gate_records_what_the_real_servers_launcher_declares() {
        use fastenv::launcher::barrier::HoldLauncher;
        // `fastenv serve` launches through NsHold; the server declares incarnation_env as its delivers_env().
        let ns = fastenv::launcher::ns_hold::NsHold::with_features(
            "/nonexistent/fastenv-ns",
            std::path::PathBuf::new(),
            std::path::PathBuf::new(),
            "",
        );
        assert_eq!(
            NATIVE_DELIVERY,
            DeliveryDeclared::from_capabilities(&caps(ns.delivers_env()))
        );
        assert_eq!(today().delivery, NATIVE_DELIVERY);
        assert!(report(&today(), &evaluate(&today()))
            .contains("native delivery declared: env true, files false, incarnation_env true"));
    }

    #[test]
    fn native_default_gate_a_declared_delivery_still_refuses_fixture_and_unit_proofs() {
        let all = DeliveryDeclared {
            env: true,
            files: true,
            incarnation_env: true,
        };
        let mut i = today_for(&all);
        i.owner_decision_recorded = true;
        // No delivery gap is left. Every typical proof but the real run's useful work is still Fixture or Unit,
        // and the real run's proof is on its own commit, not the cutover base.
        let v = evaluate(&i);
        let typical: Vec<&Refusal> = v
            .refusals
            .iter()
            .filter(|r| matches!(r, Refusal::WeakerTier { consumer, .. } if consumer == "melt-typical-app-profile"))
            .collect();
        assert_eq!(typical.len(), 3, "{:?}", v.refusals);
        assert!(!typical.iter().any(|r| matches!(
            r,
            Refusal::WeakerTier {
                kind: ProofKind::UsefulWork,
                ..
            }
        )));
        let run = TYPICAL_REAL_RUN.expect("the real run is recorded");
        assert!(v.refusals.contains(&Refusal::StaleBase {
            consumer: "melt-typical-app-profile".into(),
            kind: ProofKind::UsefulWork,
            proof_base: run.commit.into(),
            cutover_base: EVIDENCE_BASE.into(),
        }));
        assert!(typical.iter().any(|r| matches!(
            r,
            Refusal::WeakerTier {
                best: Tier::Unit,
                ..
            }
        )));
        assert!(typical.iter().any(|r| matches!(
            r,
            Refusal::WeakerTier {
                best: Tier::Fixture,
                ..
            }
        )));
        assert!(!v.accepted());
    }

    #[test]
    fn the_helper_rows_follow_the_recorded_observation() {
        let v = inventory();
        let pg = v.iter().find(|c| c.id == "testpg").unwrap();
        let f: Vec<&str> = pg.gaps.iter().map(|g| g.field.as_str()).collect();
        for want in ["user", "image", "volumes", "ingress", "health"] {
            assert!(f.contains(&want), "{f:?}");
        }
        let mail = v.iter().find(|c| c.id == "testmail").unwrap();
        assert!(mail.gaps.iter().any(|g| g.field == "ingress"));
    }

    #[test]
    fn a_complete_matrix_with_the_owner_decision_recorded_is_accepted() {
        let v = evaluate(&passing());
        assert!(v.accepted(), "{:?}", v.refusals);
    }

    #[test]
    fn a_complete_matrix_still_refuses_while_the_owner_decision_is_open() {
        let mut i = passing();
        i.owner_decision_recorded = false;
        assert_eq!(evaluate(&i).refusals, vec![Refusal::OwnerDecisionOpen]);
    }

    #[test]
    fn defeat_run_removing_one_consumer_profile_proof_is_refused() {
        let mut i = passing();
        row(&mut i, "platform-deploy-executor")
            .proofs
            .retain(|p| !(p.provider == Provider::Native && p.kind == ProofKind::Rollback));
        let v = evaluate(&i);
        assert_eq!(
            v.refusals,
            vec![Refusal::MissingProof {
                consumer: "platform-deploy-executor".into(),
                kind: ProofKind::Rollback
            }]
        );
    }

    #[test]
    fn defeat_run_a_weaker_tier_proof_is_refused() {
        let mut i = passing();
        for p in &mut row(&mut i, "testmail").proofs {
            if p.provider == Provider::Native && p.kind == ProofKind::UsefulWork {
                p.tier = Tier::Fixture;
            }
        }
        let v = evaluate(&i);
        assert_eq!(
            v.refusals,
            vec![Refusal::WeakerTier {
                consumer: "testmail".into(),
                kind: ProofKind::UsefulWork,
                best: Tier::Fixture,
                need: MIN_TIER
            }]
        );
    }

    #[test]
    fn defeat_run_a_stale_base_proof_is_refused() {
        let mut i = passing();
        for p in &mut row(&mut i, "testpg").proofs {
            if p.provider == Provider::Native && p.kind == ProofKind::Failure {
                p.base = "deadbeef".into();
            }
        }
        let v = evaluate(&i);
        assert!(matches!(
            v.refusals.as_slice(),
            [Refusal::StaleBase { consumer, kind: ProofKind::Failure, .. }] if consumer == "testpg"
        ));
        // A moved cutover base makes every proof stale, not only one.
        let mut j = passing();
        j.cutover_base = "feedface".into();
        let stale = evaluate(&j)
            .refusals
            .iter()
            .filter(|r| matches!(r, Refusal::StaleBase { .. }))
            .count();
        assert!(stale > 5, "{stale}");
    }

    #[test]
    fn defeat_run_legacy_launcher_proofs_never_stand_in_for_native_ones() {
        let mut i = passing();
        let base = i.cutover_base.clone();
        let c = row(&mut i, "testpg");
        c.proofs.retain(|p| p.kind != ProofKind::UsefulWork);
        c.proofs.push(Proof {
            provider: Provider::Legacy,
            kind: ProofKind::UsefulWork,
            tier: Tier::Protected,
            base,
            evidence: "legacy".into(),
        });
        assert!(evaluate(&i).refusals.iter().any(|r| matches!(
            r,
            Refusal::MissingProof { consumer, kind: ProofKind::UsefulWork } if consumer == "testpg"
        )));
    }

    #[test]
    fn defeat_run_an_unsupported_profile_is_refused_even_with_every_proof() {
        let mut i = passing();
        row(&mut i, "testpg")
            .gaps
            .push(gap("volumes", "volume-mount"));
        assert!(matches!(
            evaluate(&i).refusals.as_slice(),
            [Refusal::ProfileUnsupported { consumer, .. }] if consumer == "testpg"
        ));
    }

    #[test]
    fn defeat_run_a_dropped_consumer_row_is_refused() {
        let mut i = passing();
        i.consumers.retain(|c| c.id != "scheduler-agent-flow");
        assert_eq!(
            evaluate(&i).refusals,
            vec![Refusal::MissingConsumer("scheduler-agent-flow".into())]
        );
        let mut empty = passing();
        empty.consumers.clear();
        assert_eq!(
            evaluate(&empty).refusals.len(),
            REQUIRED_CONSUMERS.len(),
            "an empty matrix is never accepted"
        );
    }
}
