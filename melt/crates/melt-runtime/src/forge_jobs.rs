//! Forge jobs in Melt's words, so that Platform reaches FastEnv through Melt and names no fastenv type.
//!
//! Hero Pass scaffold (`docs/prototypes/forge-hero-pass/README.md`). It plans nothing a provider runs: no
//! `Runtime`, `LocalProvider`, `JobHost` or `melt deploy` path calls it, and [`plan`] starts no job. It only
//! asks `fastenv::forge_ci` whether each piece is proven and returns every refusal by name.
//!
//! `scripts/product-deps.toml` lets Platform link Melt and not FastEnv, so this module is the one way from
//! the forge to the runtime, as `native_job::JobHost` is for tasks.

use fastenv::forge_ci;

use crate::native_job::SourceMount;

// Plan: docs/prototypes/forge-prototype-plan.md §4.2 (workflows run as jobs in FastEnv), §4.7 (the build
//       cache mounts), decision 4; §5 FastEnv rows 1 to 4
// Intent: Platform names a job's role and its volumes, and Melt answers with the mounts and with what the
//         runtime has not proven.
// Approach: a forge job is a `native_job::JobSpec` with two more mounts. The store is read-only for every
//           role but the trunk warm build (plan §4.7, item 4: only trunk writes it). A real plan would be
//           started through `native_job::JobHost`.
// Status: proposed scaffold; not yet implemented. `plan` always returns at least one refusal, because CI
//         parity is not proven. `JobSpec` has no field for a second pair of mounts yet.
/// What a forge job is for. The role decides who may write the compile store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForgeJobRole {
    /// A registered workflow that is not bound to a commit.
    Workflow,
    /// A CI run an agent filed for a ticket's commit.
    TicketCi,
    /// A CI run the queue filed for a candidate.
    QueueCandidate,
    /// The separate warm build of a clean tree at trunk's commit. The one writer of the store.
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
    let mounts = match forge_ci::build_cache_mounts(
        &volumes.store.volume,
        &volumes.store.path,
        &volumes.build.volume,
        &volumes.build.path,
    ) {
        Ok(mounts) => Some(mounts),
        Err(e) => {
            refusals.push(refusal("build-cache-mounts", e));
            None
        }
    };
    let restore_is_reflink = mounts
        .as_ref()
        .is_some_and(|m| forge_ci::require_reflink(m).is_ok());
    if !refusals.is_empty() {
        return Err(refusals);
    }
    Ok(ForgeJobPlan {
        role,
        store: volumes.store.clone(),
        store_read_only: !role.writes_store(),
        build: volumes.build.clone(),
        restore_is_reflink,
    })
}

/// The files one step of a job read, for CI memory of a check that is not a Rust test. `Ok` only with a
/// complete record. Always refused today.
pub fn complete_step_reads(incarnation: &str, step_id: &str) -> Result<Vec<String>, ForgeJobRefusal> {
    let reads = forge_ci::step_reads(incarnation, step_id)
        .map_err(|e| refusal("step-reads-not-recorded", e))?;
    if !reads.complete {
        return Err(ForgeJobRefusal {
            code: "step-reads-incomplete",
            message: format!("the read record of step {step_id} is partial, so it proves nothing"),
        });
    }
    Ok(reads.paths)
}
