//! The company-domain profile (`docs/contextctl/architecture.md` §11.2).
//!
//! Configuration over the same primitives as every other profile, adding what
//! is specific to company knowledge domains:
//! - [`profile`]: the versioned reference profile. Each domain declares its
//!   authoritative imports, observation leases, owners, challenge routing,
//!   promotion rules, consumer channels and maintenance budget, and overlapping
//!   domains declare who arbitrates between them.
//! - [`overlap`]: records shared by several domains under one ID, governed
//!   relationships between them, overview-to-evidence expansion that never
//!   broadens the reader's rights, and cross-domain conflicts that stay
//!   visible until an authorized resolution applies.
//! - [`lifecycle`]: one domain's import → delivery → observed failure →
//!   evaluated correction → later use journey, with withdrawal, revocation,
//!   stewardship transfer, freshness and maintenance-cost accounting.
//!
//! The company's own systems own decisions, actions and adoption reports.
//! Contextctl supplies versioned knowledge and evidence. It cannot revoke
//! delivered text or certify that a consumer followed it. The evaluation that
//! may back a readiness or improvement claim is `forge_eval::company`.

pub mod lifecycle;
pub mod overlap;
pub mod profile;
