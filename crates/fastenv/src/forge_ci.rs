//! What a hosted forge asks of FastEnv for CI jobs. Hero Pass code
//! (`docs/prototypes/forge-hero-pass/README.md`): compile only, untested.
//!
//! Nothing in this module is registered with the service, the journal, the wire server or any backend, and `fastenv
//! serve` calls none of it. What a server itself must do for CI is in `launcher::mount_points` and `quota::projects`,
//! behind the operator's `ci` section. No job is created, no volume is registered and no mount is made. A consumer that starts jobs
//! calls it (`melt_runtime::forge_jobs`). Each block names its feature of
//! `docs/prototypes/forge-prototype-plan.md` section 6. Those ids are not filed in the plan store.

use std::path::Path;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::backend::{Capabilities, DiskBound, VolumeMount};

pub mod parity;
pub mod reflink;
pub mod source_tree;
pub mod step_reads;

pub use parity::{gaps_for, CiGap, CiJobNeeds, GapStanding, KnownGap, KNOWN_GAPS};
pub use reflink::Reflink;
pub use step_reads::{ReadGap, StepEnd, StepInputs, StepReadRecorder};

/// Why FastEnv cannot serve a forge CI request today.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ForgeCiUnsupported {
    #[error("native fastenv CI is not at parity with docker, and no grant-tier run proves it")]
    CiParityNotProven,
    #[error(
        "no reflink between the store and the build folder, so a restore may be a full copy: {0}"
    )]
    ReflinkNotProven(String),
    #[error("build cache mounts refused: {0}")]
    MountShape(&'static str),
    #[error("the files the step reads are not recorded: {0}")]
    StepReadsNotStarted(String),
    #[error("the record of the files the step reads is partial: {0:?}")]
    StepReadsPartial(Vec<ReadGap>),
    #[error("fastenv keeps no record of the files a step reads")]
    StepReadsNotRecorded,
    #[error("{organizations} organizations on one host need the org VM tier, which no real guest has booted")]
    TwoOrganizationsNeedOrgVm { organizations: usize },
}

// Plan: fastenv-ci-parity-with-docker (forge plan §5 FastEnv; decision 4; §7: canon keeps Docker selected)
// Intent: a consumer learns whether a CI job may run on the rootless runtime before it plans one.
// Approach: the parity proof is a recorded grant-tier run of the CI job contract
//           (`docs/ci-job-manifest-schema.md`) against both sandboxes. The standing below is read from that
//           record once it exists.
// Status: the gap list is implemented, compile only, untested. `parity::gaps_for` names the gaps one job meets on one
//         live server, and `parity::KnownGap::standing` says which are closed. No run is recorded, so `require_ci_parity` always refuses.
//         ctl's `forge_sandbox::backend::backend_available` is the host probe, and is unchanged.
/// Whether a CI job on FastEnv is proven at parity with Docker. Always refused.
pub fn require_ci_parity() -> Result<(), ForgeCiUnsupported> {
    Err(ForgeCiUnsupported::CiParityNotProven)
}

// Plan: fastenv-build-cache-volumes (forge plan §5 FastEnv, §4.7)
// Intent: one compile store per organization, bound read-only into every job, beside the job's own writable
//         build folder, so a cache hit links an entry and copies nothing.
// Approach: both mounts are the existing `backend::VolumeMount`. The store is registered `--shared-readonly`
//           (`service-seam.md`, "Read-only attach of a shared volume"), so another scope of the same principal
//           attaches it read-only. The build folder is a volume and not the bounded tmpfs scratch, which
//           would cost memory.
// Status: implemented, compile only, untested. The mount functions only shape two mounts: the consumer registers the
//         volumes and starts the job. `reflink::probe` asks the host filesystem with one real clone. No job has run
//         with these mounts, so no restore inside a job has been observed.
/// The two mounts of a build cache job, as the existing mount type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildCacheMounts {
    /// The organization's compile store. Read-only, except in [`warm_build_mounts`].
    pub store: VolumeMount,
    /// The job's own build folder. Writable, and gone with the job.
    pub build: VolumeMount,
}

/// Shape the two mounts. The store mount is read-only whatever the caller asks, and the two never share a
/// volume or a path.
pub fn build_cache_mounts(
    store_volume: &str,
    store_path: &str,
    build_volume: &str,
    build_path: &str,
) -> Result<BuildCacheMounts, ForgeCiUnsupported> {
    if store_volume.is_empty() || build_volume.is_empty() {
        return Err(ForgeCiUnsupported::MountShape("a volume has no name"));
    }
    if store_volume == build_volume {
        return Err(ForgeCiUnsupported::MountShape(
            "the store and the build folder name one volume, so the job could write the store",
        ));
    }
    if !store_path.starts_with('/') || !build_path.starts_with('/') {
        return Err(ForgeCiUnsupported::MountShape(
            "a mount path is not absolute",
        ));
    }
    if store_path == build_path
        || store_path.starts_with(&format!("{build_path}/"))
        || build_path.starts_with(&format!("{store_path}/"))
    {
        return Err(ForgeCiUnsupported::MountShape(
            "the store and the build folder share a path",
        ));
    }
    Ok(BuildCacheMounts {
        store: VolumeMount {
            name: store_volume.to_string(),
            path: store_path.to_string(),
            read_only: true,
            before_service: None,
        },
        build: VolumeMount {
            name: build_volume.to_string(),
            path: build_path.to_string(),
            read_only: false,
            before_service: None,
        },
    })
}

/// The mounts of the one job that writes the store: the warm build of a clean tree at trunk's commit. The same shape
/// rules hold. The server still decides: it grants a writable mount only to a job of the volume's own scope, and
/// only while no other writer is attached (`service-seam.md`, "Read-only attach of a shared volume").
pub fn warm_build_mounts(
    store_volume: &str,
    store_path: &str,
    build_volume: &str,
    build_path: &str,
) -> Result<BuildCacheMounts, ForgeCiUnsupported> {
    let mut mounts = build_cache_mounts(store_volume, store_path, build_volume, build_path)?;
    mounts.store.read_only = false;
    Ok(mounts)
}

/// Whether a cache hit costs no space. Refused unless the probe's answer is [`Reflink::Yes`]. A consumer must then
/// count every hit as a copy at full size.
pub fn require_reflink(answer: &Reflink) -> Result<(), ForgeCiUnsupported> {
    match answer {
        Reflink::Yes => Ok(()),
        Reflink::No(why) | Reflink::Unknown(why) => {
            Err(ForgeCiUnsupported::ReflinkNotProven(why.clone()))
        }
    }
}

// Plan: fastenv-step-read-record (forge plan §5 FastEnv, §4.6 "Checks that are not Rust tests")
// Intent: a check that is not a Rust test can be remembered only when every file it read is known.
// Approach: `StepReadRecorder` watches the source volume's data directory with inotify from the caller's process. The
//           launcher, the server and the wire format are unchanged. What inotify cannot see is pinned by digest: the
//           tree's names and metadata, and what the caller states about the image and the other mounts.
// Status: implemented, compile only, untested. A record is complete only for a step with a pinned image, no network,
//         no compile store in use and a person's word that it needs no clock. Every other record names its gaps, and
//         the check runs again. A caller starts a record. No server does. FastEnv keeps none, and `step_reads` refuses.
/// The files one step read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepReadSet {
    pub step_id: String,
    /// Paths relative to the source mount. A listed directory ends in a slash.
    pub paths: Vec<String>,
    /// False when any read could not be observed. A partial trace proves nothing. True only with no `gaps`.
    pub complete: bool,
    /// What was not observed. Required on the wire, so a record that names no gap states that.
    pub gaps: Vec<ReadGap>,
    /// The digest of the source folder's names and metadata ([`source_tree`]). A changed name, size or mode anywhere in
    /// the folder may change what the step saw, whatever `paths` holds.
    pub shape: Option<String>,
    /// The digest of the contents of `paths`.
    pub contents: Option<String>,
    /// The caller's digest of everything else the step could see.
    pub outside: Option<String>,
    /// A person declared that the step needs no clock and no other ambient input. Required on the wire.
    pub declared_deterministic: bool,
}

impl StepReadSet {
    /// Whether a step with these inputs would see the same in the folder `source`, with `outside` as the digest of
    /// everything else. Refused for a record that is not complete. The caller keeps `source` still meanwhile.
    pub fn same_inputs(&self, source: &Path, outside: &str) -> Result<bool, ForgeCiUnsupported> {
        let (true, true, Some(shape), Some(contents), Some(pinned)) = (
            self.complete && self.gaps.is_empty(),
            self.declared_deterministic,
            &self.shape,
            &self.contents,
            &self.outside,
        ) else {
            return Err(ForgeCiUnsupported::StepReadsPartial(self.gaps.clone()));
        };
        if pinned != outside {
            return Ok(false);
        }
        let unread = |e: std::io::Error| ForgeCiUnsupported::StepReadsNotStarted(e.to_string());
        // The shape first: with the same shape, every path of the record is a plain file there too.
        if source_tree::read(source).map_err(unread)?.shape != *shape {
            return Ok(false);
        }
        Ok(source_tree::contents(source, &self.paths).map_err(unread)? == *contents)
    }
}

/// Whether the server in `caps` starts every job in a pinned image tree. A server states no such capability by itself.
/// These two exist only on a server with image admission (`wire_serve::OperatorConfig::check`), so another server is
/// not known to pin anything.
pub fn pins_image_root(caps: &Capabilities) -> bool {
    caps.makes_mount_points || caps.disk == Some(DiskBound::Hard)
}

/// The read set of one step of one incarnation, from FastEnv's own records. Always refused: it keeps none.
pub fn step_reads(_incarnation: &str, _step_id: &str) -> Result<StepReadSet, ForgeCiUnsupported> {
    Err(ForgeCiUnsupported::StepReadsNotRecorded)
}

// Plan: no feature. Section 6 of the forge plan leaves the org VM tier out of the prototype (§5 FastEnv; PRD P22)
// Intent: the prototype admits one organization per host, and names the tier a second one needs.
// Approach: the tier is `org_vm` and `placement::OrgVmDesignQuestion`. This check only counts organizations.
// Status: a guard for the omission. One organization passes and decides nothing else. Two or more are refused
//         by name.
/// Whether `organizations` may share one host without the org VM tier.
pub fn require_single_organization(organizations: usize) -> Result<(), ForgeCiUnsupported> {
    if organizations <= 1 {
        Ok(())
    } else {
        Err(ForgeCiUnsupported::TwoOrganizationsNeedOrgVm { organizations })
    }
}
