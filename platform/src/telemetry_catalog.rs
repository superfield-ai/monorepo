//! Telemetry query seam, and the catalog shape a customer review binds to.
//! The collector, the scoped queries and the retention policy are implemented in the binary (`telemetry.rs`). This
//! library keeps only the intent shapes a customer review binds to.
use std::num::NonZeroU64;
use uuid::Uuid;

use crate::customer_work::RequestScope;

// Plan: platform-customer-telemetry
// Intent: authorized trace/log/metric queries with immutable tenant/project/deployment/incarnation
//         attribution and bounded versioned retention; caller tenant attributes are never trusted.
// Approach: the scope comes from the authenticated caller; attribution comes from the enrolled collector.
// Status: delivered by `platform-customer-telemetry` in the binary (`src/telemetry.rs`, `tests/customer_telemetry.rs`).
//         The library links neither. The trait stays as the shape a review binds a query to; nothing implements it.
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

// Delivered: platform-authorized-api-catalog and platform-surface-publication. The catalog is served by the binary
// (`api_catalog.rs`, `GET /v1/catalog`), and stored surfaces are previewed, published, served and revoked by it
// (`surfaces.rs`, `/v1/surfaces`). The library links neither. `CatalogIntent` stays as the shape a customer review
// binds a catalog to: the tenant, the principal, the audience, the catalog's `policy_digest` and the pinned Chord
// `runtime_version`. Verification is `POST /v1/catalog/check`, and the owner audience has no principal ID (its proof
// is a recovery key).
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
