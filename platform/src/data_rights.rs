//! Reviewed dataset seam. Effective rights, withdrawal and dataset admission are implemented on main in
//! `eula.rs` (`effective_rights_conn`, `current_rights_provenance`, `admit_dataset_op`); the earlier
//! proposal types for them were removed in Phase 2. Nothing here admits, trains or retires anything.
use uuid::Uuid;

// Plan: platform-blueprint-audit, platform-consented-audit-dataset
// Intent: audit outputs and dataset rows carry consent lineage, not a permanent training boolean.
// Approach: copy the fields `eula::current_rights_provenance` writes to
//           `service_request_results.rights_provenance`; the recheck itself stays in `eula.rs`.
// Status: lineage copy only; never authority.
#[derive(Debug, Clone)]
pub struct RightsProvenanceRef {
    pub tenant: Uuid,
    pub acceptance_id: Option<Uuid>,
    pub terms_version: Option<String>,
}

// Plan: platform-consented-audit-dataset
// Intent: versioned scenario/source/rule/label/reviewer/split manifests from permitted audit material,
//         with independent held-out families and negative, conflicting and insufficient-context cases.
// Approach: build the reviewed manifest here, then submit every future run through `eula::admit_dataset_op`
//           so withdrawal after collection is rechecked at each admission.
// Status: proposed scaffold; no manifest is built and nothing implements the trait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Split {
    Train,
    Evaluation,
    HeldOut,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaseClass {
    Positive,
    Negative,
    Conflicting,
    InsufficientContext,
}
#[derive(Debug, Clone)]
pub struct ReviewedItem {
    pub request_id: Uuid,
    pub source_manifest_digest: String,
    pub rule_ids: Vec<String>,
    pub label_digest: [u8; 32],
    pub reviewer: String,
    pub family: String,
    pub split: Split,
    pub class: CaseClass,
    pub rights: RightsProvenanceRef,
}
#[derive(Debug, Clone)]
pub struct ReviewedDatasetIntent {
    pub version: String,
    pub items: Vec<ReviewedItem>,
}
pub trait ReviewedDatasetBuilder {
    type AdmittedManifest;
    type Error;
    /// A family appears in one split only; admission goes through `eula::admit_dataset_op`.
    fn admit_future_run(
        &self,
        dataset: &ReviewedDatasetIntent,
    ) -> Result<Self::AdmittedManifest, Self::Error>;
}

// Plan: platform-dataset-admit-tenant-scope
// Intent: dataset admission and dataset reads are limited to the caller's own tenant or an explicitly
//         authorized operator role; one tenant never admits or reads another tenant's audit results.
// Approach: first confirm or refute the 28 October report with a two-tenant test through the public API.
//           If confirmed, `eula::edge_admit_dataset`/`admit_dataset_op` and `edge_get_dataset`/
//           `get_dataset_op` check the caller's scope before reading any result, and per-tenant EULA
//           provenance stays as it is.
// Status: proposed scaffold. The report is unconfirmed here; nothing implements the trait and the
//         dataset handlers are unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CrossTenantReport {
    /// Neither confirmed nor refuted. Recorded in the feature's handoff, never here.
    Unconfirmed,
}
#[derive(Debug, Clone)]
pub enum DatasetCaller {
    OwnTenant {
        tenant: Uuid,
    },
    /// An operator role that platform/docs/architecture.md would have to name. None is named today.
    AuthorizedOperator {
        role: String,
    },
}
pub trait DatasetScope {
    type Authorized;
    type Error;
    /// Refuses unless the caller may see every result tenant the admission or read would touch.
    fn authorize(
        &self,
        caller: &DatasetCaller,
        result_tenants: &[Uuid],
    ) -> Result<Self::Authorized, Self::Error>;
}
