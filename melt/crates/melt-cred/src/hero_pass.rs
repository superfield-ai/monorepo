//! Review-only access to CCSD-owned proposal types, never a credential adapter.
// Plan: melt-runtime-credential-orchestration, ccsd-bind-session-to-container,
//       ccsd-container-log-adapter
// Intent: keep activation and monitor authority in CCSD while Melt composes starts.
// Approach: re-export protocol proposals through the existing allowed dependency.
// Status: no new wire request, signing operation, credential or session is issued.
pub use ccsd_protocol::hero_pass::*;
