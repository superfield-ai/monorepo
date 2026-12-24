//! The capability gaps between a CI job on the native server and one in ctl's Docker sandbox, read from the code.
//!
//! [`KNOWN_GAPS`] is the list. [`gaps_for`] asks which of them one job meets on one live server. No gap found is not
//! parity: the list holds what the code shows, and only a recorded run on the grant host can show the rest
//! ([`super::require_ci_parity`] refuses until then).

use crate::backend::{Capabilities, DiskBound, NetworkAdmission};

// Plan: fastenv-ci-parity-with-docker (forge plan §5 FastEnv; decision 4)
// Intent: a consumer sees which differences are closed, which an operator can close, and which stay refused.
// Approach: each gap states its standing. `gaps_for` reads the live server's capabilities, so a server whose operator
//           did not turn a part on still shows the gap.
// Status: implemented, compile only, untested. Built here: made mount points (`launcher::mount_points`) and a hard
//         disk bound (`quota::projects`), both off until the operator writes them. Three gaps stay refused, each with
//         its reason. Parity itself stays refused.

/// Where a gap stands in the code today.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GapStanding {
    /// Every native server closes it, or every one whose installed launcher lists the feature.
    Closed,
    /// The code closes it on a server whose operator turned the part on.
    ClosedByOperator,
    /// It stays refused.
    Refused,
}

/// One thing a CI job can have in Docker and cannot always have on the native server, or the reverse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KnownGap {
    /// Stable name of the refusal.
    pub code: &'static str,
    pub standing: GapStanding,
    pub docker: &'static str,
    pub native: &'static str,
    /// What closes it, or why it stays refused.
    pub because: &'static str,
    /// The code that shows the native side.
    pub shown_by: &'static str,
}

macro_rules! gap {
    ($standing:ident, $code:literal, $docker:literal, $native:literal, $because:literal, $shown_by:literal) => {
        KnownGap {
            code: $code,
            standing: GapStanding::$standing,
            docker: $docker,
            native: $native,
            because: $because,
            shown_by: $shown_by,
        }
    };
}

pub const PROFILE: KnownGap = gap!(
    Closed,
    "ci-profile-not-served",
    "runs a CI job with no profile proof",
    "serves `native-worker` by default, the profile ctl asks for, and serves it unproven",
    "a job is not refused for it. It is not evidence either: `native_foundation::profile_standing` says so",
    "wire_server.rs: Config::new, profiles"
);
pub const CREDENTIALS: KnownGap = gap!(
    Refused,
    "ci-credential-mode-not-served",
    "mounts secrets as files in the container",
    "serves `none`, and `ccsd-proxy` with an enrolled issuer. It serves no secret file mode",
    "canon keeps a secret out of the job: docs/prd.md section 4.6. A broker acts for it",
    "wire_server.rs: SERVED_CREDENTIAL_MODES"
);
pub const EGRESS: KnownGap = gap!(
    ClosedByOperator,
    "ci-egress-not-declared",
    "reaches the hosts an egress proxy allows, by host name",
    "reaches an endpoint the operator declared, an outside host by DNS name included, and nothing else",
    "the operator writes the `relay` table. A job never names a host the table lacks",
    "relay.rs: Class::Outside; backend.rs: Capabilities::admit_spec, network.egress"
);
pub const NESTED: KnownGap = gap!(
    Refused,
    "ci-nested-containers-not-served",
    "starts containers through a filtered Docker API",
    "starts prepared nest scopes on a server configured for them. There is no Docker API",
    "docs/prd.md N-5 bans a container API in the job. A check that calls Docker needs nest scopes instead",
    "nest_wire.rs: NEST_OPERATIONS"
);
pub const EXEC_PROBE: KnownGap = gap!(
    Refused,
    "ci-exec-probe-not-served",
    "runs a readiness command inside the container",
    "serves a TCP or HTTP probe through a declared health endpoint",
    "fastenv-ns cannot join a running job. A mode that does needs a new launcher and a new host grant",
    "backend.rs: Capabilities::admit_relay_readiness"
);
pub const IMAGE_USER: KnownGap = gap!(
    Closed,
    "ci-image-user-not-mapped",
    "runs as the numeric identity it is given",
    "runs one non-root numeric identity, on a launcher that maps users. Root is always refused",
    "an installed launcher that lists `map-user` closes it. Root stays refused: docs/prd.md RL-1",
    "backend.rs: Capabilities::admit_spec, image_user"
);
pub const MOUNT_POINT: KnownGap = gap!(
    ClosedByOperator,
    "ci-mount-point-not-in-image",
    "makes a missing mount point",
    "makes one outside the pinned tree where the operator turned it on, and refuses it elsewhere",
    "the operator writes `ci.make_mount_points`",
    "launcher/mount_points.rs"
);
pub const HARD_DISK: KnownGap = gap!(
    ClosedByOperator,
    "ci-disk-not-bounded",
    "bounds no disk",
    "bounds disk hard on project quota storage the operator set, and only observes it elsewhere",
    "the operator writes `ci.hard_disk`, and the server runs into each limit before it declares one",
    "quota/projects.rs"
);
pub const ATTESTATION: KnownGap = gap!(
    ClosedByOperator,
    "ci-run-not-attested",
    "attests nothing",
    "attests a run only on a server with activation. ctl labels any other run advisory",
    "the operator writes `ccsd`",
    "attest_wire.rs: ATTEST_QUERIES"
);
pub const DEADLINE: KnownGap = gap!(
    Closed,
    "ci-deadline-not-stated",
    "FastEnv's Docker backend refuses a wall clock limit",
    "ends a job at its wall clock limit",
    "the native server and its watchdog keep it. Only FastEnv's own Docker backend lacks it",
    "wire_server.rs: enroll_deadline; docker/mod.rs: limits.wall_clock_secs"
);

// Plan: forge prototype checklist, "Next, in order" item 4 (docs/prototypes/forge-build-checklist.md).
// Intent: say where each gap stands for the forge's CI as it runs today, which is not the server this list is about.
// Approach: the forge demo's flowd runs each step as `fastenv exec --profile ci-step` (`crate::exec::exec_profiled`).
//           The list below stays about the version 1 server. For the `exec` path, in the list's order:
//           1. profile: `ci-step` is one named set of bounds, and `exec` refuses it when a bound is missing.
//              `native-worker` still has no recorded proof.
//           2. credentials: refused. flowd refuses a step that declares `secrets:` by name
//              (`ci_step_secret_refused`). Deduced from docs/prd.md section 4.6, not decided by the owner.
//           3. egress: none. `exec` grants no relay, so a job has loopback only and a step that asks for a network
//              is refused by name (`ci_step_network_refused`). The operator's relay table is the version 1 server's.
//           4. nested containers: refused. A step that asks for a Docker API is refused by name
//              (`ci_step_docker_api_refused`). Deduced from docs/prd.md N-5, not decided by the owner.
//           5. exec probe: refused, unchanged. It needs a new launcher and a new host grant, which is root's.
//           6. image user: a step runs as the caller's own non-root identity.
//           7. mount point: unchanged.
//           8. hard disk: an OBSERVED bound only (`--disk-bytes`). The host's volume has no project quotas, and
//              the installed launcher sizes no tmpfs. `exec` refuses the hostile-writer profiles by `disk:hard`.
//           9. attestation: FastEnv signs nothing about such a step. flowd's receipt signs the attempt. The usage
//              record (`fastenv.exec-usage.v1`) is an account and is in no receipt.
//           10. deadline: `exec` ends a step at its wall clock and its CPU time limit.
// Status: the `exec` path ran on the forge demo on 23 December 2026, no test. Parity stays refused.
/// Every difference the code shows, with where it stands.
pub const KNOWN_GAPS: [KnownGap; 10] = [
    PROFILE,
    CREDENTIALS,
    EGRESS,
    NESTED,
    EXEC_PROBE,
    IMAGE_USER,
    MOUNT_POINT,
    HARD_DISK,
    ATTESTATION,
    DEADLINE,
];

/// The provider name the native server reports.
const NATIVE: &str = "fastenv-native";

/// What one CI job needs from its runtime.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CiJobNeeds {
    pub profile: String,
    pub credentials_mode: String,
    /// Endpoint names, as the operator declares them.
    pub egress: Vec<String>,
    pub nested_containers: bool,
    pub exec_probe: bool,
    /// `(uid, gid)` when the image must run as one identity.
    pub image_user: Option<(u32, u32)>,
    /// Mount paths the image does not hold as plain directories.
    pub missing_mount_points: Vec<String>,
    pub hard_disk_bound: bool,
    pub attested: bool,
    pub wall_clock_bound: bool,
}

/// A gap this job meets on this server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CiGap {
    pub gap: KnownGap,
    pub detail: String,
}

/// The gaps between `needs` and what the server in `caps` serves. An empty list is not parity.
pub fn gaps_for(caps: &Capabilities, needs: &CiJobNeeds) -> Vec<CiGap> {
    let provider = &caps.provider;
    let native = provider == NATIVE;
    let mut found = Vec::new();
    let mut add = |gap: KnownGap, detail: String| found.push(CiGap { gap, detail });

    if !caps.profiles.contains(&needs.profile) {
        add(
            PROFILE,
            format!("{provider} does not serve profile {:?}", needs.profile),
        );
    }
    if !caps.credential_modes.contains(&needs.credentials_mode) {
        add(
            CREDENTIALS,
            format!(
                "{provider} does not serve mode {:?}",
                needs.credentials_mode
            ),
        );
    }
    for name in &needs.egress {
        if !caps.egress_endpoints.contains(name) {
            add(
                EGRESS,
                format!("endpoint {name:?} is not declared on {provider}"),
            );
        }
    }
    let serves = |op: &str| caps.operations.iter().any(|o| o == op);
    if needs.nested_containers && !serves("nest_prepare") {
        add(NESTED, format!("{provider} serves no nest scope"));
    }
    if needs.exec_probe && caps.network_admission != NetworkAdmission::Provider {
        add(
            EXEC_PROBE,
            format!("{provider} runs no probe command inside a job"),
        );
    }
    match needs.image_user {
        Some((uid, gid)) if uid == 0 || gid == 0 => add(
            IMAGE_USER,
            format!("{uid}:{gid} names root, and no job runs as root"),
        ),
        Some((uid, gid)) if !caps.map_user => {
            add(IMAGE_USER, format!("{provider} cannot map {uid}:{gid}"))
        }
        _ => {}
    }
    if native && !caps.makes_mount_points {
        for path in &needs.missing_mount_points {
            add(
                MOUNT_POINT,
                format!("{path} is not a directory of the image"),
            );
        }
    }
    if needs.hard_disk_bound && caps.disk != Some(DiskBound::Hard) {
        add(HARD_DISK, format!("{provider} declares no hard disk bound"));
    }
    if needs.attested && !serves("attest") {
        add(ATTESTATION, format!("{provider} attests no run"));
    }
    // No capability field states a deadline, so only the server that is known to keep one passes.
    if needs.wall_clock_bound && !native {
        add(
            DEADLINE,
            format!("{provider} does not state that it ends a job on time"),
        );
    }
    found
}
