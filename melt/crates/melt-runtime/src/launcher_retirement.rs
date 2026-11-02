//! Launcher retirement inventory. A record only: nothing is deprecated, gated, moved or removed, and no
//! build, lint or regression guard reads it. `LocalProvider`, `Runtime` and every launcher module are
//! unchanged and remain the working default.

use crate::provider_migration::{ConsumerCutoverEvidence, Observed};

// Plan: melt-runtime-delete-launcher
// Intent: after the final native consumer cutover, remove `LocalProvider` and the superseded
//         launcher, image and sampler code so Melt holds one launcher authority, keeping the helper
//         APIs as provider clients and a regression guard against a direct launch or fallback.
// Approach: an inventory of the launcher surface with what each item becomes, and a blocker check
//           that only ever names reasons removal cannot start. The removal itself, the dependency and
//           ownership doc updates and the guard belong to the feature.
// Status: proposed scaffold. fastenv-launcher-from-melt moved the rows marked MovedToFastenv and checked
//         those rows against the code; the rest is still a proposal. The inventory was read from `lib.rs` and is unverified and
//         not exhaustive (plain.rs, translate.rs, users.rs and the rest are unclassified); it lists modules,
//         not call sites, and each disposition is a proposal the feature confirms. Consumers outside the
//         crate include melt-cli (`deploy.rs`, `image.rs`) and Platform's tests. sf-db's `testdb.rs` was a consumer until the sf-* appliance crates were removed.
//         No code is removed or marked deprecated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    /// Superseded by the FastEnv provider; removed only after every consumer has cut over.
    RemoveAfterCutover,
    /// Kept, rewritten as a client of the provider seam.
    RetainAsProviderClient,
    /// Kept: deploy, health, rollback and service records stay in Melt (melt/docs/decisions.md).
    RetainInMelt,
    /// Moved into `fastenv::launcher` by `fastenv-launcher-from-melt`. What is left here is a re-export or a thin
    /// call into fastenv for the legacy launcher, removed with it.
    MovedToFastenv,
}
#[derive(Debug, Clone, Copy)]
pub struct LauncherItem {
    pub path: &'static str,
    pub disposition: Disposition,
}
pub const LAUNCHER_INVENTORY: &[LauncherItem] = &[
    LauncherItem {
        path: "melt/crates/melt-runtime/src/provider.rs (LocalProvider)",
        disposition: Disposition::RemoveAfterCutover,
    },
    LauncherItem {
        path: "melt/crates/melt-runtime/src/launch.rs",
        disposition: Disposition::RemoveAfterCutover,
    },
    LauncherItem {
        path: "melt/crates/melt-runtime/src/rootless.rs",
        disposition: Disposition::RemoveAfterCutover,
    },
    LauncherItem {
        path: "melt/crates/melt-runtime/src/unpriv.rs",
        disposition: Disposition::RemoveAfterCutover,
    },
    LauncherItem {
        path: "melt/crates/melt-runtime/src/seccomp.rs (now crates/fastenv/src/launcher/seccomp.rs and seccomp_profile.rs)",
        disposition: Disposition::MovedToFastenv,
    },
    LauncherItem {
        path: "melt/crates/melt-runtime/src/landlock.rs (now crates/fastenv/src/launcher/landlock.rs)",
        disposition: Disposition::MovedToFastenv,
    },
    LauncherItem {
        path: "melt/crates/melt-runtime/src/cgroup.rs",
        disposition: Disposition::RemoveAfterCutover,
    },
    LauncherItem {
        path: "melt/crates/melt-runtime/src/net.rs",
        disposition: Disposition::RemoveAfterCutover,
    },
    LauncherItem {
        path: "melt/crates/melt-runtime/src/store.rs and unpack.rs (image store)",
        disposition: Disposition::RemoveAfterCutover,
    },
    LauncherItem {
        path: "melt/crates/melt-runtime/src/usage.rs and the sink seam of telemetry.rs (now crates/fastenv/src/launcher/sampler.rs)",
        disposition: Disposition::MovedToFastenv,
    },
    LauncherItem {
        path: "melt/crates/melt-runtime/src/telemetry.rs (lifecycle spans)",
        disposition: Disposition::RemoveAfterCutover,
    },
    LauncherItem {
        path: "melt/crates/melt-runtime/src/health.rs probe contract and dispatch (now crates/fastenv/src/launcher/health.rs)",
        disposition: Disposition::MovedToFastenv,
    },
    LauncherItem {
        path: "melt/crates/melt-runtime/src/testpg.rs, testmail.rs and testrt.rs",
        disposition: Disposition::RetainAsProviderClient,
    },
    LauncherItem {
        path: "melt/crates/melt-runtime/src/service.rs (deploy, health policy, rollback)",
        disposition: Disposition::RetainInMelt,
    },
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemovalBlocker {
    /// melt-runtime-native-default has not switched the default; this record cannot see that it has.
    NativeDefaultNotRecorded,
    NoConsumerEvidence,
    ConsumerEvidenceNotKnown {
        consumer: String,
    },
}
/// Every reason removal cannot start. It never answers that removal may proceed: the native-default
/// switch is recorded in canon and the plan, which this function cannot read.
pub fn removal_blockers(cutover: &[ConsumerCutoverEvidence]) -> Vec<RemovalBlocker> {
    let mut out = vec![RemovalBlocker::NativeDefaultNotRecorded];
    if cutover.is_empty() {
        out.push(RemovalBlocker::NoConsumerEvidence);
    }
    for row in cutover {
        if !matches!(row.evidence_digest, Observed::Known(_)) {
            out.push(RemovalBlocker::ConsumerEvidenceNotKnown {
                consumer: row.consumer.clone(),
            });
        }
    }
    out
}
