//! Native foundation evidence contract seam. A record shape only: no case, report or profile is added,
//! and `PROFILES`, `CATALOG` and `Report::validate` are unchanged.

// Plan: fastenv-native-foundation-conformance
// Intent: an explicit versioned foundation evidence contract that names every required case, the
//         mechanism it proves and its active owning feature; a foundational pass never advertises the
//         native-worker, native-agent-proxy, native-service or ci-isolated profiles.
// Approach: a contract value checked against a `Report`; runtime-grant-profile-release-evidence later
//           cites its version (ctl `protected_runner`). Owners must be open plan features: today some
//           `cases.rs` gap owners name archived features (fastenv-runtime-storage-quota,
//           fastenv-registry-authorized-cache), which this feature must reassign.
// Status: proposed scaffold. Version 0 marks a proposal; no requirement rows are filled in and no run
//         uses this type. The release evidence feature consumes it only after it is versioned for real.
pub const PROPOSED_CONTRACT_VERSION: u32 = 0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mechanism {
    Authority,
    Image,
    Lifecycle,
    Resource,
    Network,
    Volume,
    Recovery,
}

#[derive(Debug, Clone)]
pub struct FoundationRequirement {
    pub case_id: &'static str,
    pub mechanism: Mechanism,
    pub owner_feature: &'static str,
}

#[derive(Debug, Clone)]
pub struct FoundationContract {
    pub version: u32,
    pub requirements: Vec<FoundationRequirement>,
    /// Profiles a foundation report must never claim, whatever it executed.
    pub never_claimed_profiles: Vec<&'static str>,
}
