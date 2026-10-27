//! Telemetry and catalog publication proposal. Scoped and executed only.
//! No collector, catalog route, arbitrary UI code or publication is enabled.
use std::num::NonZeroU64;
use uuid::Uuid;

use crate::customer_work::RequestScope;

// Plan: platform-customer-telemetry, platform-authorized-api-catalog,
//       platform-surface-publication
// Intent: observations and generated UI keep tenant scope and current server authority.
// Approach: immutable attribution, catalog versions and executed publication evidence.
// Status: no collector, catalog route, arbitrary UI code or publication is enabled.
#[derive(Debug, Clone)]
pub struct TelemetryQueryIntent {
    pub scope: RequestScope,
    pub deployment: Uuid,
    pub incarnation: String,
    pub retention_version: String,
    pub max_records: NonZeroU64,
}
#[derive(Debug, Clone)]
pub struct CatalogIntent { pub tenant: Uuid, pub audience: Uuid, pub policy_digest: [u8; 32], pub chord_version: String }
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
