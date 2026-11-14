// ci_gate.rs — the manifest VALIDATION/GATE decoupling seam (issue #824).
//
// Canonical docs:
//   - docs/adr-ci-execution-manifest.md
//   - crates/fastenv/docs/architecture.md, "The redesign-pending feature"
//
// Behind the `redesign-pending` feature. The real static gate moved to the default module
// `crate::manifest_lint`, because the fast gate runs `fastenv lint-manifest` in the default build.
// This module re-exports it for the seam's callers and keeps the compile-safe stub that
// manifest.rs's `seams_are_wired_and_compile_safe` test boxes as a `dyn ManifestGate`.

pub use crate::manifest_lint::*;

use crate::manifest::CiManifest;

/// Compile-safe no-op gate. Exists only so the seam is referenceable as a trait
/// object by `manifest::tests::seams_are_wired_and_compile_safe`; it performs no
/// real validation. The real gate is [`StaticManifestGate`].
#[derive(Debug, Clone, Copy, Default)]
pub struct UnimplementedManifestGate;

impl ManifestGate for UnimplementedManifestGate {
    fn validate(&self, _manifest: &CiManifest) -> Result<(), Vec<GateViolation>> {
        // Panics (rather than returning a fake-pass `Ok(())`) so a premature
        // call fails loudly, never a false green. The REAL gate is
        // `StaticManifestGate`.
        unimplemented!(
            "use StaticManifestGate; UnimplementedManifestGate is the compile-safe seam stub"
        )
    }
}
