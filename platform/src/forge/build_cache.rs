//! One compile store per organization, borrowed by every job, written only by trunk (forge plan §4.7).

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use melt_runtime::forge_jobs::{
    self, CacheRestore, ForgeJobPlan, ForgeJobRequest, ForgeJobRole, ForgeJobVolumes, ForgeJobs,
    ForgeStanding, ForgeVolumes, PlannedForgeJob, VolumeBudget,
};
use melt_runtime::native_job::{JobSpec, JobStart, NativeJobs, SourceMount};
use uuid::Uuid;

use super::code::Trunk;
use super::members::Command;
use super::queue::QueueEntry;
use super::{Component, ForgeError, Unsupported};

/// Where the store is mounted in a job. The wrapper reads it from there.
pub const STORE_PATH: &str = "/cache/rustc-store";
/// Where the job's own build folder is mounted. A volume, never the tmpfs scratch.
pub const BUILD_PATH: &str = "/work/target";

// Plan: platform-forge-build-store (forge plan §4.7 items 1 to 5 and 8; decision 4); it waits on
//       melt-runtime-forge-jobs, fastenv-ci-parity-with-docker and fastenv-build-cache-volumes
// Intent: Platform puts the wrapper and the store into every CI job, and the customer configures nothing. Ticket
//         code never writes the store.
// Approach: one store volume per tenant, registered shared read-only, plus one build volume per job. Melt plans the
//           mounts (`melt_runtime::forge_jobs::plan`), so Platform names no fastenv type. The wrapper is ctl's
//           `forge-rustc-cache`, run as a program inside the job and never linked.
// Status: `job_mounts` refuses, because it asks for Docker parity and none is recorded. So no ticket's or candidate's
//         CI job has these mounts: flowd runs those. `JobCache` is the advisory path: implemented, compile only,
//         untested. `trunk_build` calls it for the build of trunk that fills the store. A job started by it never
//         makes a check green.
/// The mounts of one forge job for `tenant`.
pub fn job_mounts(
    tenant: Uuid,
    role: ForgeJobRole,
    job_id: &str,
) -> Result<ForgeJobPlan, Vec<ForgeError>> {
    let volumes = cache_volumes("", tenant, job_id);
    forge_jobs::plan(role, &volumes).map_err(|refusals| {
        refusals
            .into_iter()
            .map(|r| {
                Unsupported::new(
                    "forge_job_runtime_unproven",
                    Component::FastEnv,
                    "fastenv-ci-parity-with-docker and fastenv-build-cache-volumes",
                )
                .because(format!("{}: {}", r.code, r.message))
                .into()
            })
            .collect()
    })
}

/// The names of a tenant's store and of one job's build folder. `prefix` is one the operator recorded for
/// Platform's principal. The server refuses any other name.
pub(super) fn cache_volumes(prefix: &str, tenant: Uuid, job_id: &str) -> ForgeJobVolumes {
    ForgeJobVolumes {
        store: SourceMount {
            volume: format!("{prefix}rustc-store-{tenant}"),
            path: STORE_PATH.to_string(),
        },
        build: SourceMount {
            volume: format!("{prefix}build-{job_id}"),
            path: BUILD_PATH.to_string(),
        },
        organizations_on_host: 1,
    }
}

/// The one job id that may write `tenant`'s store. The server binds the store's writer to it.
pub fn warm_job_id(tenant: Uuid) -> String {
    format!("rustc-warm-{tenant}")
}

/// The size limits of the store and of one build folder. The operator's own ceiling still applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheBudgets {
    pub store: VolumeBudget,
    pub build: VolumeBudget,
}

/// The registered cache of one forge job. The order is `register`, grant the job's token, `plan`, `start`, and
/// `release` once the job ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobCache {
    role: ForgeJobRole,
    job_id: String,
    volumes: ForgeJobVolumes,
    /// The host directory of the tenant's store.
    pub store_dir: PathBuf,
    /// The host directory of the build folder.
    pub build_dir: PathBuf,
    /// Whether a cache hit costs no space on this host.
    pub restore: CacheRestore,
}

impl JobCache {
    /// Register the tenant's store and this job's build folder. The warm build must use [`warm_job_id`], and no
    /// other role may, or ticket code would run under the store's writer.
    pub fn register(
        host: &ForgeVolumes<'_>,
        prefix: &str,
        tenant: Uuid,
        role: ForgeJobRole,
        job_id: &str,
        budgets: CacheBudgets,
    ) -> Result<JobCache, ForgeError> {
        let warm = warm_job_id(tenant);
        if role.writes_store() != (job_id == warm) {
            return Err(ForgeError::failed(
                "forge_store_writer_mismatch",
                format!("only the trunk warm build runs as {warm}, and it runs as nothing else"),
            ));
        }
        let volumes = cache_volumes(prefix, tenant, job_id);
        let refused = |e| ForgeError::failed("forge_cache_volume_refused", e);
        let store = host
            .register_store(&volumes.store, &warm, budgets.store)
            .map_err(refused)?;
        let build = host
            .register_build(&volumes.build, job_id, budgets.build)
            .map_err(refused)?;
        Ok(JobCache {
            role,
            job_id: job_id.to_string(),
            volumes,
            store_dir: store.data_dir.clone(),
            build_dir: build.data_dir.clone(),
            restore: forge_jobs::cache_restore(&store, &build),
        })
    }

    /// Check `job` against the live server, as advisory. `Err` lists every reason.
    pub fn plan(
        &self,
        jobs: &NativeJobs,
        job: JobSpec,
    ) -> Result<PlannedForgeJob, Vec<ForgeError>> {
        if job.id != self.job_id {
            return Err(vec![ForgeError::failed(
                "forge_cache_of_another_job",
                format!(
                    "the cache is registered for {}, not {}",
                    self.job_id, job.id
                ),
            )]);
        }
        ForgeJobs::new(jobs)
            .plan(&ForgeJobRequest {
                role: self.role,
                standing: ForgeStanding::Advisory,
                job,
                volumes: self.volumes.clone(),
            })
            .map_err(|refusals| {
                refusals
                    .into_iter()
                    .map(|r| ForgeError::failed(r.code, r.message))
                    .collect()
            })
    }

    /// Delete the build folder of the ended job. The server refuses while the job still holds it.
    pub fn release(self, host: &ForgeVolumes<'_>) -> Result<(), ForgeError> {
        host.release_build(&self.volumes.build)
            .map_err(|e| ForgeError::failed("forge_build_volume_kept", e))
    }
}

/// Start a planned forge job. The run is advisory: only a protected receipt makes a check green.
pub fn start(jobs: &NativeJobs, planned: &PlannedForgeJob) -> Result<JobStart, ForgeError> {
    ForgeJobs::new(jobs)
        .submit(planned)
        .map_err(|e| ForgeError::failed("forge_job_not_started", e))
}

// Plan: platform-forge-build-store (forge plan §4.7 items 7 and 9; §4.10 Cache)
// Intent: the API reports store size, hit rate and the bytes each ticket added, an agent sets the budget, and
//         stored bytes are metered. No build carries a ticket today, so the bytes of each ticket are not known.
// Approach: the figures are the output of `forge-rustc-cache stats`, run as a program, and Platform's own build
//           records (`build_store.rs`). Freeing is by reference: Platform supplies the live commits, and the program
//           decides. Stored bytes are metered in `gb-month` (`src/billing.rs`), and the operator loads the price.
// Status: implemented, compile only, untested. `build_store::StoreSettings` is the one real `BuildStore`, and it needs
//         `build_store` in the forge's configuration. Without it every call gives `unbuilt`. A store stays empty
//         until the configuration has `build_store.jobs` too (`trunk_build`).
/// What the API reports about a tenant's store. A display copy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoreStats {
    pub entries: u64,
    pub bytes: u64,
    pub hits: u64,
    pub misses: u64,
    /// The hits that came from a store mounted read-only. 0 in the report of a store that reads none.
    pub read_only_hits: u64,
    /// What each ticket's warm-ups added, whether or not the entries are still there. `None` when that is not known:
    /// nothing read the build records, or none of them names a ticket.
    pub bytes_added_by_ticket: Option<BTreeMap<String, u64>>,
    /// The size limit of the store, in bytes. `None` when nothing read it.
    pub budget_bytes: Option<u64>,
    /// The newest builds flowd ran with the store, newest first (`build_store.flowd_builds`). Empty without it.
    pub jobs: Vec<JobUse>,
}

/// One build that flowd ran with the store bound read-only: what it borrowed and what it had to compile itself.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct JobUse {
    /// flowd's execution, or Platform's build id for a build of trunk.
    pub id: String,
    pub commit: String,
    /// `trunk` for the build that fills the store, else `job`.
    pub kind: String,
    /// The open ticket whose branch names the commit, or the ticket whose landing made the trunk commit.
    pub ticket: Option<String>,
    /// Crates restored from the organization's store.
    pub borrowed: u64,
    /// Crates restored from the build's own store.
    pub own_hits: u64,
    /// Crates the build compiled itself.
    pub compiled: u64,
    /// The bytes of the build's own store when it ended. They are gone: the store is removed.
    pub own_bytes: u64,
    /// The bytes a build of trunk added to the organization's store. `None` for every other build.
    pub added_bytes: Option<u64>,
    pub at_unix_secs: u64,
}

impl StoreStats {
    /// The hits a job store's report says came from the read-only store. Absent in the report, it is 0.
    pub fn read_only_hits(report: &str) -> u64 {
        report
            .lines()
            .filter_map(|line| line.split_once(' '))
            .find(|(key, _)| *key == "rustc_cache_read_only_hits")
            .and_then(|(_, value)| value.trim().parse().ok())
            .unwrap_or(0)
    }

    /// Read the report of `forge-rustc-cache stats`. A missing or unreadable line is an error, never a zero.
    pub fn parse(report: &str) -> Result<StoreStats, ForgeError> {
        let value = |name: &str| {
            report
                .lines()
                .filter_map(|line| line.split_once(' '))
                .find(|(key, _)| *key == name)
                .and_then(|(_, value)| value.trim().parse::<u64>().ok())
                .ok_or_else(|| ForgeError::failed("forge_store_report_unreadable", name))
        };
        Ok(StoreStats {
            entries: value("rustc_cache_entries")?,
            bytes: value("rustc_cache_store_bytes")?,
            hits: value("rustc_cache_hits")?,
            misses: value("rustc_cache_misses")?,
            read_only_hits: Self::read_only_hits(report),
            bytes_added_by_ticket: None,
            budget_bytes: None,
            jobs: Vec::new(),
        })
    }

    /// Hits per hundred compiles, rounded down. `None` when nothing compiled.
    pub fn hit_percent(&self) -> Option<u64> {
        let compiles = self.hits.checked_add(self.misses)?;
        (compiles > 0).then(|| (u128::from(self.hits) * 100 / u128::from(compiles)) as u64)
    }
}

/// The commits whose entries must stay: trunk, every open ticket's head, and every queued commit. The heads come
/// from the repository and not from the plan, so a push after the ticket was read keeps its new entries too.
pub fn live_commits(
    trunk: &Trunk,
    open_ticket_heads: &[String],
    line: &[QueueEntry],
    candidates: &[String],
) -> BTreeSet<String> {
    let queued = line.iter().map(|e| e.head_oid.clone());
    std::iter::once(trunk.oid.clone())
        .chain(open_ticket_heads.iter().cloned())
        .chain(queued)
        .chain(candidates.iter().cloned())
        .filter(|oid| !oid.is_empty())
        .collect()
}

/// A tenant's compile store.
pub trait BuildStore {
    fn stats(&self, tenant: Uuid) -> Result<StoreStats, ForgeError>;
    /// Set the store's size budget.
    fn set_budget(&self, by: &Command, bytes: u64) -> Result<(), ForgeError>;
}

/// The service and the unit stored bytes are metered in. `gb-month` is the unit `platform/docs/billing.md` names for
/// storage.
pub const STORAGE_SERVICE: &str = "build-store";
pub const STORAGE_UNIT: &str = "gb-month";
/// The unit one passed build of trunk is billed in, under [`STORAGE_SERVICE`]. Source holds no price for it.
pub const TRUNK_BUILD_UNIT: &str = "trunk-build";

/// The price version that prices stored bytes. It holds no amount: only the ledger computes one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoragePrice {
    version: u32,
}

impl StoragePrice {
    pub fn version(&self) -> u32 {
        self.version
    }
}

/// Whether stored bytes can be metered. `in_force` is the price version in force, when it prices stored bytes
/// (`src/billing.rs` reads it from the catalog). Without one the refusal names the missing price, and no code has a
/// price of its own.
pub fn require_storage_price(in_force: Option<u32>) -> Result<StoragePrice, ForgeError> {
    in_force
        .map(|version| StoragePrice { version })
        .ok_or_else(|| {
            Unsupported::new(
                "forge_storage_not_priced",
                Component::Platform,
                "an operator who loads a price version with `superfield-platform prices load`",
            )
            .because(format!(
                "no price for {STORAGE_SERVICE}/{STORAGE_UNIT} is in force"
            ))
            .into()
        })
}

/// The refusal every unbuilt store call gives.
pub(super) fn unbuilt() -> ForgeError {
    Unsupported::new(
        "forge_build_store_unbuilt",
        Component::Platform,
        "an operator who adds build_store to the forge configuration",
    )
    .because("this host is configured to hold no build store")
    .into()
}
