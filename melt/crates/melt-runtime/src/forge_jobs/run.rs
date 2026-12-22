//! Plan and submit one forge job through [`NativeJobs`]. No type here names fastenv.
//!
//! Order for a caller: register the volumes ([`ForgeVolumes`]), grant the job's token with their names
//! (`JobGrantClient::grant_with_volumes`), plan, submit, then observe, read the log and stop through
//! [`crate::native_job::JobHost`]. Release the build volume after the job ended.

use std::path::{Path, PathBuf};

use fastenv::backend::VolumeMount;
use fastenv::forge_ci::{self, CiJobNeeds, Reflink};

use super::{refusal, ForgeJobRefusal, ForgeJobRole, ForgeJobVolumes};
use crate::native_job::{
    GrantError, JobError, JobGrantClient, JobSpec, JobStart, NativeJobs, SourceMount,
};

/// What the caller accepts as evidence. There is no default: the caller states one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForgeStanding {
    /// The run must count as CI does in Docker. Refused until parity is recorded.
    Parity,
    /// The run is advisory. It never makes a required check green by itself.
    Advisory,
}

/// One forge job to run.
#[derive(Debug, Clone)]
pub struct ForgeJobRequest {
    pub role: ForgeJobRole,
    pub standing: ForgeStanding,
    /// The job itself, with no cache mount in it.
    pub job: JobSpec,
    pub volumes: ForgeJobVolumes,
}

/// A job that passed every check of [`ForgeJobs::plan`]. Only that call makes one.
#[derive(Debug, Clone)]
pub struct PlannedForgeJob {
    role: ForgeJobRole,
    job: JobSpec,
    mounts: Vec<VolumeMount>,
}

impl PlannedForgeJob {
    pub fn role(&self) -> ForgeJobRole {
        self.role
    }

    pub fn job(&self) -> &JobSpec {
        &self.job
    }

    /// The volumes the job's token must be granted, by exact name.
    pub fn volumes(&self) -> Vec<String> {
        let own = [
            &self.job.source_mount,
            &self.job.output_mount,
            &self.job.broker_mount,
        ];
        own.into_iter()
            .flatten()
            .map(|m| m.volume.clone())
            .chain(self.mounts.iter().map(|m| m.name.clone()))
            .collect()
    }

    /// Always true today: no run on this runtime is at parity with Docker.
    pub fn is_advisory(&self) -> bool {
        true
    }
}

/// Forge jobs over one connected native job host.
pub struct ForgeJobs<'a> {
    jobs: &'a NativeJobs,
}

impl<'a> ForgeJobs<'a> {
    pub fn new(jobs: &'a NativeJobs) -> Self {
        Self { jobs }
    }

    /// Check the whole job against the live server, and start nothing. `Err` lists every reason, never empty.
    pub fn plan(&self, request: &ForgeJobRequest) -> Result<PlannedForgeJob, Vec<ForgeJobRefusal>> {
        let ForgeJobRequest {
            role,
            standing,
            job,
            volumes,
        } = request;
        let mut refusals = Vec::new();
        if *standing == ForgeStanding::Parity {
            if let Err(e) = forge_ci::require_ci_parity() {
                refusals.push(refusal("ci-parity-not-proven", e));
            }
        }
        if let Err(e) = forge_ci::require_single_organization(volumes.organizations_on_host) {
            refusals.push(refusal("org-vm-tier-required", e));
        }
        let shape = if role.writes_store() {
            forge_ci::warm_build_mounts
        } else {
            forge_ci::build_cache_mounts
        };
        let mounts = match shape(
            &volumes.store.volume,
            &volumes.store.path,
            &volumes.build.volume,
            &volumes.build.path,
        ) {
            Ok(m) => vec![m.store, m.build],
            Err(e) => {
                refusals.push(refusal("build-cache-mounts", e));
                Vec::new()
            }
        };
        refusals.extend(overlaps(job, &mounts));
        match self.gaps(job) {
            Ok(gaps) => refusals.extend(gaps),
            Err(e) => refusals.push(ForgeJobRefusal {
                code: "forge-host-not-read",
                message: e.to_string(),
            }),
        }
        if !refusals.is_empty() {
            return Err(refusals);
        }
        Ok(PlannedForgeJob {
            role: *role,
            job: job.clone(),
            mounts,
        })
    }

    /// Start a planned job. A repeat of the same plan in one session starts nothing new, as `JobHost::start` says.
    /// The server admits the job again and may still refuse it by field.
    pub fn submit(&self, planned: &PlannedForgeJob) -> Result<JobStart, JobError> {
        self.jobs.start_with_mounts(&planned.job, &planned.mounts)
    }

    /// The Docker gaps this job meets on the live server.
    fn gaps(&self, job: &JobSpec) -> Result<Vec<ForgeJobRefusal>, JobError> {
        let caps = self.jobs.provider_capabilities()?;
        let needs = CiJobNeeds {
            profile: job.profile.clone(),
            credentials_mode: job.credentials_mode.clone(),
            egress: job.egress.clone(),
            image_user: job.image_user.map(|u| (u.uid, u.gid)),
            wall_clock_bound: true,
            ..CiJobNeeds::default()
        };
        Ok(forge_ci::gaps_for(&caps, &needs)
            .into_iter()
            .map(|g| ForgeJobRefusal {
                code: g.gap.code,
                message: g.detail,
            })
            .collect())
    }
}

/// A cache mount never shares a volume with the job's own mounts, and never covers one or sits in one.
fn overlaps(job: &JobSpec, mounts: &[VolumeMount]) -> Vec<ForgeJobRefusal> {
    let inside = |a: &str, b: &str| Path::new(a).starts_with(b) || Path::new(b).starts_with(a);
    let own = [
        ("source", &job.source_mount),
        ("output", &job.output_mount),
        ("broker", &job.broker_mount),
    ];
    let mut found = Vec::new();
    for (what, own) in own {
        let Some(own) = own else { continue };
        for m in mounts {
            if own.volume == m.name || inside(&own.path, &m.path) {
                found.push(ForgeJobRefusal {
                    code: "forge-mount-overlap",
                    message: format!(
                        "{} at {} meets the {what} mount {} at {}",
                        m.name, m.path, own.volume, own.path
                    ),
                });
            }
        }
    }
    found
}

/// The size limits of one volume. The server refuses a zero and anything over the principal's ceiling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VolumeBudget {
    pub bytes: u64,
    pub inodes: u64,
}

/// A registered volume and its directory on the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgeVolume {
    pub volume: String,
    pub data_dir: PathBuf,
    /// False when an identical shared store was registered before.
    pub created: bool,
}

/// Registers the volumes of forge jobs for one deployment, over the operator socket.
pub struct ForgeVolumes<'a> {
    client: &'a JobGrantClient,
    deployment: String,
}

impl<'a> ForgeVolumes<'a> {
    pub fn new(client: &'a JobGrantClient, deployment: &str) -> Self {
        Self {
            client,
            deployment: deployment.to_string(),
        }
    }

    fn register(
        &self,
        volume: &str,
        job: &str,
        shared_readonly: bool,
        budget: VolumeBudget,
    ) -> Result<ForgeVolume, GrantError> {
        let scope = format!("{}/{job}", self.deployment);
        self.client
            .register_volume(volume, &scope, shared_readonly, budget.bytes, budget.inodes)
            .map(|v| ForgeVolume {
                volume: v.id,
                data_dir: v.data_dir,
                created: v.created,
            })
    }

    /// The organization's compile store. Every job may read it, and only the job named `warm_job` may write it. So
    /// every warm build of the organization uses that one job id. A repeat with the same values changes nothing.
    pub fn register_store(
        &self,
        store: &SourceMount,
        warm_job: &str,
        budget: VolumeBudget,
    ) -> Result<ForgeVolume, GrantError> {
        self.register(&store.volume, warm_job, true, budget)
    }

    /// The build folder of the one job named `job`. No other job mounts it.
    pub fn register_build(
        &self,
        build: &SourceMount,
        job: &str,
        budget: VolumeBudget,
    ) -> Result<ForgeVolume, GrantError> {
        self.register(&build.volume, job, false, budget)
    }

    /// Delete an ended job's build folder and its data. The server refuses while the job still holds it.
    pub fn release_build(&self, build: &SourceMount) -> Result<(), GrantError> {
        self.client.unregister_volume(&build.volume)
    }
}

/// Whether a cache hit costs no space, asked of the host's filesystem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheRestore {
    Reflink,
    /// The filesystem cannot share blocks, so each hit is a copy at full size.
    Copy(String),
    /// Not known. Count each hit as a copy at full size.
    Unknown(String),
}

/// Ask with one real clone. The directories are those of [`ForgeVolume::data_dir`]. An empty store is `Unknown`.
pub fn cache_restore(store: &ForgeVolume, build: &ForgeVolume) -> CacheRestore {
    match forge_ci::reflink::probe(&store.data_dir, &build.data_dir) {
        Reflink::Yes => CacheRestore::Reflink,
        Reflink::No(why) => CacheRestore::Copy(why),
        Reflink::Unknown(why) => CacheRestore::Unknown(why),
    }
}
