//! The capability gaps between a CI job on the native server and one in ctl's Docker sandbox, read from the code.
//!
//! [`KNOWN_GAPS`] is the list. [`gaps_for`] asks which of them one job meets on one live server. No gap found is not
//! parity: the list holds what the code shows, and only a recorded run on the grant host can show the rest
//! ([`super::require_ci_parity`] refuses until then).

use crate::backend::{Capabilities, DiskBound, NetworkAdmission};

/// One thing a CI job can have in Docker and cannot always have on the native server, or the reverse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KnownGap {
    /// Stable name of the refusal.
    pub code: &'static str,
    pub docker: &'static str,
    pub native: &'static str,
    /// The code that shows the native side.
    pub shown_by: &'static str,
}

macro_rules! gap {
    ($code:literal, $docker:literal, $native:literal, $shown_by:literal) => {
        KnownGap {
            code: $code,
            docker: $docker,
            native: $native,
            shown_by: $shown_by,
        }
    };
}

pub const PROFILE: KnownGap = gap!(
    "ci-profile-not-provable",
    "runs a CI job with no profile proof",
    "the profile gate proves `native-service` only, and ctl asks for `native-worker`",
    "native_foundation.rs: PROVABLE_PROFILES"
);
pub const CREDENTIALS: KnownGap = gap!(
    "ci-credential-mode-not-served",
    "mounts secrets as files under /run/secrets",
    "serves `none`, and `ccsd-proxy` with an enrolled issuer. It places no secret file",
    "wire_server.rs: SERVED_CREDENTIAL_MODES"
);
pub const EGRESS: KnownGap = gap!(
    "ci-egress-not-declared",
    "reaches the hosts an egress proxy allows, by host name",
    "reaches an endpoint the operator declared in the relay table, and nothing else",
    "backend.rs: Capabilities::admit_spec, network.egress"
);
pub const NESTED: KnownGap = gap!(
    "ci-nested-containers-not-served",
    "starts containers through a filtered Docker API",
    "starts prepared nest scopes on a server configured for them. There is no Docker API",
    "nest_wire.rs: NEST_OPERATIONS"
);
pub const EXEC_PROBE: KnownGap = gap!(
    "ci-exec-probe-not-served",
    "runs a readiness command inside the container",
    "serves a TCP or HTTP probe through a declared health endpoint",
    "backend.rs: Capabilities::admit_relay_readiness"
);
pub const IMAGE_USER: KnownGap = gap!(
    "ci-image-user-not-mapped",
    "runs as the numeric identity it is given",
    "runs one non-root numeric identity, on a launcher that maps users. Root is always refused",
    "backend.rs: Capabilities::admit_spec, image_user"
);
pub const MOUNT_POINT: KnownGap = gap!(
    "ci-mount-point-not-in-image",
    "makes a missing mount point",
    "refuses a mount whose directory is not in the pinned image",
    "wire_server.rs: check_mount_point"
);
pub const HARD_DISK: KnownGap = gap!(
    "ci-disk-not-bounded",
    "bounds no disk",
    "bounds disk hard only on project quota storage, and only observes it elsewhere",
    "wire_server.rs: Capabilities.disk"
);
pub const ATTESTATION: KnownGap = gap!(
    "ci-run-not-attested",
    "attests nothing",
    "attests a run only on a server with activation. ctl labels any other run advisory",
    "attest_wire.rs: ATTEST_QUERIES"
);
pub const DEADLINE: KnownGap = gap!(
    "ci-deadline-not-stated",
    "FastEnv's Docker backend refuses a wall clock limit",
    "ends a job at its wall clock limit",
    "docker/mod.rs: limits.wall_clock_secs"
);

/// Every gap the code shows today.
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
            format!("{provider} has not proven profile {:?}", needs.profile),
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
        add(EXEC_PROBE, format!("{provider} runs no probe command"));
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
    if native {
        for path in &needs.missing_mount_points {
            add(
                MOUNT_POINT,
                format!("{path} is not a directory of the image"),
            );
        }
    }
    if needs.hard_disk_bound && caps.disk != Some(DiskBound::Hard) {
        add(
            HARD_DISK,
            format!("{provider} declares no hard disk bound"),
        );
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
