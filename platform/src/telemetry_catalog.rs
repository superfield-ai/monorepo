//! Telemetry query, catalog and surface publication seams. No collector, catalog route, arbitrary UI
//! code or publication is enabled.
use std::num::NonZeroU64;
use uuid::Uuid;

use crate::customer_work::RequestScope;

// Plan: platform-customer-telemetry
// Intent: authorized trace/log/metric queries with immutable tenant/project/deployment/incarnation
//         attribution and bounded versioned retention; caller tenant attributes are never trusted.
// Approach: the scope comes from the authenticated caller; attribution comes from the enrolled collector.
// Status: proposed scaffold; nothing implements the trait.
#[derive(Debug, Clone)]
pub struct TelemetryQueryIntent {
    pub scope: RequestScope,
    pub deployment: Uuid,
    pub incarnation: String,
    pub retention_version: String,
    pub max_records: NonZeroU64,
}
pub trait ScopedTelemetryQuery {
    type Records;
    type Error;
    fn query(&self, intent: &TelemetryQueryIntent) -> Result<Self::Records, Self::Error>;
}

// Plan: platform-authorized-api-catalog
// Intent: a versioned principal-scoped catalog of permitted data, actions and pinned Chord vocabulary,
//         including organization and browser audience roles.
// Approach: derived from tenant/project policy and server-side action authority; it grants nothing, unknown
//           capabilities or version drift fail closed, and each action rechecks policy on execution.
// Status: proposed scaffold; no catalog route exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Audience {
    Owner,
    Member,
    Browser,
}
#[derive(Debug, Clone)]
pub struct CatalogIntent {
    pub tenant: Uuid,
    pub principal: Uuid,
    pub audience: Audience,
    pub policy_digest: [u8; 32],
    pub chord_version: String,
}
pub trait CatalogAuthority {
    type Catalog;
    type Error;
    fn catalog_for(&self, intent: &CatalogIntent) -> Result<Self::Catalog, Self::Error>;
}

// Plan: platform-surface-publication
// Intent: tenant-scoped immutable surface versions, catalog-bound preview, executed role/action/
//         accessibility/mobile/desktop checks, and authorized publication and revocation.
// Approach: executed-evidence digests are inputs to verification, never proof by themselves.
// Status: proposed scaffold; no preview, journey, check or publication exists.
#[derive(Debug, Clone)]
pub struct SurfaceIntent {
    pub catalog: CatalogIntent,
    pub immutable_spec_digest: [u8; 32],
    pub preview_evidence_digest: [u8; 32],
    pub executed_role_journey_digest: [u8; 32],
    pub executed_accessibility_digest: [u8; 32],
    pub executed_responsive_digest: [u8; 32],
}
pub trait PublicationAuthority {
    type Published;
    type Error;
    fn verify_and_publish(&self, surface: &SurfaceIntent) -> Result<Self::Published, Self::Error>;
    fn revoke(&self, tenant: Uuid, spec_digest: [u8; 32]) -> Result<(), Self::Error>;
}
