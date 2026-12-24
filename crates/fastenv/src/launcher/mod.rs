//! The container launcher fastenv owns (feature `fastenv-launcher-from-melt`).
//!
//! Canonical docs:
//!   - crates/fastenv/docs/service-seam.md, "Launcher moved from Melt, as implemented"
//!   - docs/technical/runtime-architecture/03-architecture.md (host and image mapping)
//!   - docs/technical/runtime-architecture/04-fastenv-service.md ("Migration boundary", prepare and activate)
//!   - docs/technical/runtime-architecture/07-credentials-ccsd.md (the trusted static entry barrier)
//!
//! The owner decision of 23 October 2026 makes fastenv the one container launcher. This module holds the parts of
//! `melt-runtime`'s launcher that apply to a rootless native core, moved with their tests, and the two native
//! pieces the move needs:
//!
//! - [`seccomp`] and its generated `seccomp_profile`: moby's default allow list compiled by `seccompiler`. Moved.
//! - [`landlock`]: the path and TCP-port policy builder. Moved.
//! - [`health`]: the probe contract and the dispatch of one attempt. Moved. Reaching a container's network
//!   namespace stays with each launcher ([`health::ProbeTarget`]).
//! - [`sampler`]: the cgroup v2 usage reader, the periodic sampler and the sink seam. Moved.
//! - [`mapping`]: the explicit, non-zero image-to-host identity mapping, refused by field when an image needs
//!   initial root, several users, or a privileged port. New.
//! - [`barrier`]: the trusted static prepare barrier, released only by an activation the journal authorized.
//!   New. fastenv-ns holds the job at this barrier after its sandbox is installed (`crate::ns`).
//!
//! What did not move, by name, and why. Each stays in `melt-runtime` as the legacy `LocalProvider` path, working
//! and unchanged, until a consumer cutover (`melt-runtime-fastenv-provider`) and its deletion
//! (`melt-runtime-delete-launcher`) replace it. None is reachable from fastenv's native core.
//!
//! - The root tier (`launch.rs` run as uid 0). Native core has no root tier and no root fallback (RL-1).
//! - The rootless tier's `newuidmap` and `newgidmap` user mapping with subordinate ranges (`rootless.rs`).
//!   RL-6 forbids setuid helpers and subordinate ranges. fastenv-ns maps one identity under the host grant.
//! - The bridge, veth and published-port network (`net.rs`). RL-4 forbids network configuration, and native core
//!   has no ambient network: a job's network namespace holds loopback only.
//! - The unprivileged tier (`unpriv.rs`): Landlock, seccomp and a ptrace supervisor with no namespaces. OD-5
//!   rejects a confinement-only tier and the 25 October 2026 decision rejects a `trusted` tier.
//! - The OCI image store, unpack and named-user resolution (`store.rs`, `unpack.rs`, `users.rs`). Image
//!   admission belongs to the authorized layer cache (`crate::layer_cache`, `fastenv-registry-authorized-cache`).
//! - The cgroup creation that writes limits (`cgroup.rs`). fastenv's cgroup is `crate::run_cgroup` under the
//!   delegated subtree (RL-5).

pub mod barrier;
pub mod health;
pub mod landlock;
pub mod mapping;
pub mod mount_points;
pub mod ns_hold;
pub mod sampler;
pub mod seccomp;
mod seccomp_profile;
