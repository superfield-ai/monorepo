//! Plan section 4.7: one compile store per organization, borrowed by every job, written only by trunk.

use std::collections::BTreeMap;

use melt_runtime::forge_jobs::{self, ForgeJobPlan, ForgeJobRole, ForgeJobVolumes};
use melt_runtime::native_job::SourceMount;
use uuid::Uuid;

use super::members::Member;
use super::{Component, Unsupported};

/// Where the store is mounted in a job. The wrapper reads it from there.
pub const STORE_PATH: &str = "/cache/rustc-store";
/// Where the job's own build folder is mounted. A volume, never the tmpfs scratch.
pub const BUILD_PATH: &str = "/work/target";

// Plan: docs/prototypes/forge-prototype-plan.md §4.7 items 1 to 5 and 8, and "Limits to state"; §5 FastEnv
//       row 2; decision 4
// Intent: Platform puts the wrapper and the store into every CI job, and the customer configures nothing.
//         Ticket code never writes the store.
// Approach: one store volume per tenant, registered shared read-only, plus one build volume per job. Melt
//           plans the mounts (`melt_runtime::forge_jobs::plan`), so Platform names no fastenv type. The
//           wrapper is ctl's `forge-rustc-cache`, run as a program inside the job and never linked.
// Status: proposed scaffold; not yet implemented. `job_mounts` always refuses, because CI on FastEnv is not
//         at parity with Docker. The volume names are a proposal: a real id needs one of the principal's
//         recorded prefixes. No volume is registered and no job is started.
/// The mounts of one forge job for `tenant`.
pub fn job_mounts(
    tenant: Uuid,
    role: ForgeJobRole,
    job_id: &str,
) -> Result<ForgeJobPlan, Vec<Unsupported>> {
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
                    "§5 FastEnv: CI jobs at parity with Docker; a shared read-only volume and a writable volume in one job",
                )
                .because(format!("{}: {}", r.code, r.message))
            })
            .collect()
    })
}

// Plan: docs/prototypes/forge-prototype-plan.md §4.7 items 7 and 9; §4.10 Cache; §5 ctl row 8 and Platform's
//       own work (a storage price)
// Intent: the API reports store size, hit rate and the bytes each ticket added, an agent sets the budget, and
//         stored bytes are metered.
// Approach: the figures come from the wrapper's own counters (`forge_rustc_cache::stats`), read as a program's
//           output. Freeing is by reference: Platform supplies the live commits (trunk, open tickets, queued
//           candidates) to `forge_rustc_cache::live_refs`. A unit such as `gb-month` would join `billing.rs`.
// Status: proposed scaffold; not yet implemented. Nothing implements `BuildStore` but `flow::Unbuilt`, and
//         `require_storage_price` always refuses: billing has no storage price.
/// What the API reports about a tenant's store. A display copy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoreStats {
    pub bytes: u64,
    pub hits: u64,
    pub misses: u64,
    pub bytes_added_by_ticket: BTreeMap<String, u64>,
}

/// A tenant's compile store.
pub trait BuildStore {
    fn stats(&self, tenant: Uuid) -> Result<StoreStats, Unsupported>;
    /// Set the store's size budget. The caller must be an agent.
    fn set_budget(&self, by: &Member, bytes: u64) -> Result<(), Unsupported>;
}

/// Whether stored bytes can be metered. Always refused.
pub fn require_storage_price() -> Result<(), Unsupported> {
    Err(Unsupported::new(
        "forge_storage_price_unbuilt",
        Component::Platform,
        "§5 Platform: a storage price",
    ))
}

/// The refusal every unbuilt store call gives.
pub(super) fn unbuilt() -> Unsupported {
    Unsupported::new(
        "forge_build_store_unbuilt",
        Component::Ctl,
        "§5 ctl: the rustc store freed by reference, and warmed from a landed candidate's build",
    )
}
