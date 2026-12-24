//! Forge jobs in Melt's words, so that Platform reaches FastEnv through Melt and names no fastenv type.
//!
//! Hero Pass code (`docs/prototypes/forge-hero-pass/README.md`): compile only, untested. No `Runtime`,
//! `LocalProvider` or `melt deploy` path calls it. [`plan`] starts no job and asks only whether each piece is
//! proven. [`ForgeJobs`] plans a job against a live server and submits it, and every refusal has a name.
//!
//! `scripts/product-deps.toml` lets Platform link Melt and not FastEnv, so this module is the one way from
//! the forge to the runtime, as `native_job::JobHost` is for tasks.

use fastenv::forge_ci;

use crate::native_job::SourceMount;

mod reads;
mod run;

pub use reads::{MountDirs, StepReadRecord, StepReadRecords, StepReads};
pub use run::{
    cache_restore, CacheRestore, ForgeJobRequest, ForgeJobs, ForgeStanding, ForgeVolume,
    ForgeVolumes, PlannedForgeJob, VolumeBudget,
};

// Plan: melt-runtime-forge-jobs (forge plan §4.2, §4.7; decision 4)
// Intent: Platform names a job's role and its volumes, and Melt answers with the mounts and with what the
//         runtime has not proven.
// Approach: a forge job is a `native_job::JobSpec` with two more mounts. The store is read-only for every
//           role but the trunk warm build (plan §4.7, item 4: only trunk writes it). `ForgeJobs` starts it through
//           `native_job::NativeJobs`, with the two mounts beside the ones `JobSpec` names.
// Status: implemented, compile only, untested. `plan` still always refuses, because CI parity is not proven.
//         `ForgeJobs::plan` accepts a job only as advisory. The live server must serve the job's profile. It serves
//         `native-worker` by default and unproven, which `PlannedForgeJob::profile_is_proven` says. No job has been
//         submitted.
/// What a forge job is for. The role decides who may write the compile store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForgeJobRole {
    /// A registered workflow that is not bound to a commit.
    Workflow,
    /// A CI run an agent filed for a ticket's commit.
    TicketCi,
    /// A CI run the queue filed for a candidate.
    QueueCandidate,
    /// The build of a clean tree at trunk's commit, in the job's own store. It reads the organization's store like any
    /// other job. A program outside every job copies the entries over once the build passed.
    TrunkBuild,
    /// The separate warm build of a clean tree at trunk's commit, which writes the store itself. The one job that may.
    TrunkWarm,
}

impl ForgeJobRole {
    /// Whether this role may write the organization's compile store. Ticket code never does: a build script in
    /// a ticket could forge an entry for any key.
    pub fn writes_store(self) -> bool {
        matches!(self, ForgeJobRole::TrunkWarm)
    }
}

/// The volumes a forge job asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgeJobVolumes {
    /// The organization's compile store.
    pub store: SourceMount,
    /// The job's own build folder.
    pub build: SourceMount,
    /// How many organizations the host serves. The prototype admits one (PRD P22).
    pub organizations_on_host: usize,
}

/// One thing the runtime has not proven, by its stable code and its message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgeJobRefusal {
    pub code: &'static str,
    pub message: String,
}

/// The mounts of a forge job, and how a cache hit would be restored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgeJobPlan {
    pub role: ForgeJobRole,
    pub store: SourceMount,
    /// Whether the store is mounted read-only. False only for [`ForgeJobRole::TrunkWarm`].
    pub store_read_only: bool,
    pub build: SourceMount,
    /// True only when a reflink between the two volumes is proven. Otherwise every hit is a full copy.
    pub restore_is_reflink: bool,
}

fn refusal(code: &'static str, e: forge_ci::ForgeCiUnsupported) -> ForgeJobRefusal {
    ForgeJobRefusal {
        code,
        message: e.to_string(),
    }
}

/// Plan the mounts of one forge job. `Err` lists every reason no such job may start. It is never empty,
/// and today it always holds `ci-parity-not-proven`.
pub fn plan(
    role: ForgeJobRole,
    volumes: &ForgeJobVolumes,
) -> Result<ForgeJobPlan, Vec<ForgeJobRefusal>> {
    let mut refusals = Vec::new();
    if let Err(e) = forge_ci::require_ci_parity() {
        refusals.push(refusal("ci-parity-not-proven", e));
    }
    if let Err(e) = forge_ci::require_single_organization(volumes.organizations_on_host) {
        refusals.push(refusal("org-vm-tier-required", e));
    }
    if let Err(e) = forge_ci::build_cache_mounts(
        &volumes.store.volume,
        &volumes.store.path,
        &volumes.build.volume,
        &volumes.build.path,
    ) {
        refusals.push(refusal("build-cache-mounts", e));
    }
    if !refusals.is_empty() {
        return Err(refusals);
    }
    Ok(ForgeJobPlan {
        role,
        store: volumes.store.clone(),
        store_read_only: !role.writes_store(),
        build: volumes.build.clone(),
        // Nothing was probed here.
        restore_is_reflink: false,
    })
}

/// The files one step of a job read, for CI memory of a check that is not a Rust test. `Ok` only with a
/// complete record. Always refused: the runtime keeps no record of its own. A caller that started a record and kept it
/// asks [`StepReadRecords`] instead, and
/// [`StepReadRecords::same_inputs`] is the question a consumer must ask: the paths alone are not enough, because a step
/// also sees names and sizes.
pub fn complete_step_reads(
    incarnation: &str,
    step_id: &str,
) -> Result<Vec<String>, ForgeJobRefusal> {
    let reads = forge_ci::step_reads(incarnation, step_id)
        .map_err(|e| refusal("step-reads-not-recorded", e))?;
    complete_paths(reads)
}

fn complete_paths(reads: forge_ci::StepReadSet) -> Result<Vec<String>, ForgeJobRefusal> {
    if !reads.complete || !reads.gaps.is_empty() {
        return Err(ForgeJobRefusal {
            code: "step-reads-incomplete",
            message: format!(
                "the read record of step {} is partial, so it proves nothing: {:?}",
                reads.step_id, reads.gaps
            ),
        });
    }
    Ok(reads.paths)
}
