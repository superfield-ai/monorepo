//! Inventory of the `x-defeat-*` request hooks in Platform's production handlers. A record only: it
//! removes, gates and alters no header read, and no route or worker reads it.

// Plan: platform-defeat-hooks-test-only
// Intent: no shipped Platform build and no default or production configuration reads any x-defeat-*
//         header or other caller-supplied field that disables a gate; a request carrying one behaves as
//         if it were absent. Existing defeat runs reach the broken path through a mechanism a caller
//         cannot reach in a shipped build (a test-only cargo feature or Api constructor).
// Approach: this inventory names each hook, the gate it disables, and where it is read today, so the
//           feature can remove or compile out each one and record the rule in platform/docs/architecture.md.
// Status: inventory only. Every located hook is LIVE AND UNGATED in the shipped binary today: any caller
//         can send it. The removal is the feature's behavior change and is not made here.
//         Not listed: main's dispatcher reads `PLATFORM_DISPATCH_DEFEAT` (`dispatch.rs`). It is operator
//         configuration, not a caller field, so it is outside the nine; whether a shipped build may keep it
//         is the feature's call.
pub const SHIPPED_BUILD_RULE: &str =
    "a defeat hook never exists in a shipped build: no header or caller field may disable a gate";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateToday {
    /// Read from any request in the shipped binary, with no feature, constructor or configuration gate.
    LiveAndUngated,
}

#[derive(Debug, Clone, Copy)]
pub struct DefeatHook {
    pub header: &'static str,
    /// The protection a caller can switch off with it.
    pub gate: &'static str,
    /// `file::function` of each read, as of this branch.
    pub read_sites: &'static [&'static str],
    pub today: GateToday,
}

pub static DEFEAT_HOOKS: [DefeatHook; 9] = [
    DefeatHook {
        header: "x-defeat-trust-body-tenant",
        gate: "tenant comes from the authenticated principal, never the body",
        read_sites: &[
            "platform/src/requests.rs::submit",
            "platform/src/projects.rs::create",
            "platform/src/projects.rs::attach",
            "platform/src/projects.rs::enable",
            "platform/src/projects.rs::disable",
        ],
        today: GateToday::LiveAndUngated,
    },
    DefeatHook {
        header: "x-defeat-skip-payment-gate",
        gate: "402 payment admission before work",
        read_sites: &["platform/src/requests.rs::submit"],
        today: GateToday::LiveAndUngated,
    },
    DefeatHook {
        header: "x-defeat-skip-service-enablement",
        gate: "the project must have the service enabled",
        read_sites: &["platform/src/requests.rs::submit"],
        today: GateToday::LiveAndUngated,
    },
    DefeatHook {
        header: "x-defeat-change-usage-identity",
        gate: "usage posts under the request's pinned usage identity",
        read_sites: &[
            "platform/src/requests.rs::submit",
            "platform/src/requests.rs::usage",
        ],
        today: GateToday::LiveAndUngated,
    },
    DefeatHook {
        header: "x-defeat-publish-metadata-before-bytes",
        gate: "result bytes are stored before their metadata is published",
        read_sites: &["platform/src/requests.rs::publish"],
        today: GateToday::LiveAndUngated,
    },
    DefeatHook {
        header: "x-defeat-authorize-by-digest",
        gate: "a digest alone never authorizes an artifact download",
        read_sites: &["platform/src/requests.rs::download_by_digest"],
        today: GateToday::LiveAndUngated,
    },
    DefeatHook {
        header: "x-defeat-lookup-current-ref",
        gate: "execution uses the pinned source snapshot, not the current ref",
        read_sites: &["platform/src/requests.rs::execute"],
        today: GateToday::LiveAndUngated,
    },
    DefeatHook {
        header: "x-defeat-stale-consent",
        gate: "dataset admission uses current EULA consent",
        read_sites: &["platform/src/eula.rs::edge_admit_dataset"],
        today: GateToday::LiveAndUngated,
    },
    DefeatHook {
        header: "x-defeat-use-permanent-boolean",
        gate: "training rights come from effective rights, not a permanent boolean",
        read_sites: &["platform/src/eula.rs::edge_admit_dataset"],
        today: GateToday::LiveAndUngated,
    },
];

/// Every hook that breaks `SHIPPED_BUILD_RULE` as far as this inventory knows. Today this is all nine.
pub fn shipped_build_violations() -> Vec<&'static DefeatHook> {
    DEFEAT_HOOKS
        .iter()
        .filter(|h| matches!(h.today, GateToday::LiveAndUngated))
        .collect()
}
