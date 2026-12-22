//! One compile store per organization, borrowed by every job, written only by trunk (forge plan §4.7).

use std::collections::{BTreeMap, BTreeSet};

use melt_runtime::forge_jobs::{self, ForgeJobPlan, ForgeJobRole, ForgeJobVolumes};
use melt_runtime::native_job::SourceMount;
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
// Status: refuses. CI on FastEnv is not at parity with Docker. The volume names are a proposal: a real id needs one
//         of the principal's recorded prefixes. No volume is registered and no job is started.
/// The mounts of one forge job for `tenant`.
pub fn job_mounts(
    tenant: Uuid,
    role: ForgeJobRole,
    job_id: &str,
) -> Result<ForgeJobPlan, Vec<ForgeError>> {
    let volumes = ForgeJobVolumes {
        store: SourceMount {
            volume: format!("rustc-store-{tenant}"),
            path: STORE_PATH.to_string(),
        },
        build: SourceMount {
            volume: format!("build-{job_id}"),
            path: BUILD_PATH.to_string(),
        },
        organizations_on_host: 1,
    };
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

// Plan: platform-forge-build-store (forge plan §4.7 items 7 and 9; §4.10 Cache); it waits on
//       rustc-cache-free-by-reference and rustc-cache-warm-from-landed-candidate
// Intent: the API reports store size, hit rate and the bytes each ticket added, an agent sets the budget, and
//         stored bytes are metered.
// Approach: the figures are the output of `forge-rustc-cache stats`, run as a program. Freeing is by reference:
//           Platform supplies the live commits, and the wrapper's store decides. A unit such as `gb-month` would
//           join `billing.rs`.
// Status: `StoreStats::parse` and `live_commits` are implemented in the isolated library, untested, not wired.
//         `BuildStore` and `require_storage_price` refuse: no store exists on a host, and billing has no storage
//         price. The wrapper records no ticket, so bytes per ticket have no source.
/// What the API reports about a tenant's store. A display copy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoreStats {
    pub entries: u64,
    pub bytes: u64,
    pub hits: u64,
    pub misses: u64,
    /// `None` until a build records which ticket it was for.
    pub bytes_added_by_ticket: Option<BTreeMap<String, u64>>,
}

impl StoreStats {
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
            bytes_added_by_ticket: None,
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

/// Whether stored bytes can be metered. Always refused.
pub fn require_storage_price() -> Result<(), ForgeError> {
    Err(Unsupported::new(
        "forge_storage_price_unbuilt",
        Component::Platform,
        "platform-forge-build-store",
    )
    .into())
}

/// The refusal every unbuilt store call gives.
pub(super) fn unbuilt() -> ForgeError {
    Unsupported::new(
        "forge_build_store_unbuilt",
        Component::Platform,
        "platform-forge-build-store",
    )
    .because("no host holds a store for a tenant")
    .into()
}
