//! `secret-identity-delivery`: who a secret-holding step runs as, how its
//! secrets reach the container, and which caches it may touch.
//!
//! - **Identity** comes from the execution profile ([`select_identity`]),
//!   never from the owner of the worktree. A workspace that is not owned by
//!   that identity is refused before any secret is written
//!   ([`check_workspace_owner`]).
//! - **Delivery** in [`SecretDelivery::File`] mode is read-only and
//!   ephemeral: one `0400` file per secret in a per-attempt directory,
//!   bind-mounted `:ro` at `/run/secrets`, removed once the runtime's
//!   termination is confirmed ([`remove_dir_for`], called from the attempt's
//!   confirmed-terminal release). [`SecretDelivery::Env`] keeps the delivery
//!   existing deployments already use.
//! - **Network plus secrets** is one explicit profile permission
//!   ([`check_network_secrets`]), checked on the combined request.
//! - **Caches** are partitioned by project and trust profile
//!   ([`partitioned_cache_root`]), so a step with a secret never shares a
//!   cache directory with one without.
//!
//! No function here prints or logs a secret value or a secret source path.

use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use forge_core::SandboxConfig;

use crate::profile_limits::{ExecutionProfile, SecretDelivery};

/// A container user and group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Identity {
    pub uid: u32,
    pub gid: u32,
}

/// The authority process's own effective uid and gid.
pub fn authority_identity() -> Identity {
    // SAFETY: `geteuid` and `getegid` take no arguments and cannot fail.
    unsafe {
        Identity {
            uid: libc::geteuid(),
            gid: libc::getegid(),
        }
    }
}

/// The identity a step runs as: the profile's uid and gid, each falling back
/// to the authority's own. The worktree is never consulted.
pub fn select_identity(profile: &ExecutionProfile, authority: Identity) -> Identity {
    Identity {
        uid: profile.uid.unwrap_or(authority.uid),
        gid: profile.gid.unwrap_or(authority.gid),
    }
}

/// Refuse a workspace not owned by `identity`. Run before any delivery.
pub fn check_workspace_owner(workspace: &Path, identity: Identity) -> Result<(), String> {
    let meta = std::fs::metadata(workspace)
        .map_err(|e| format!("cannot read workspace ownership: {e}"))?;
    if meta.uid() != identity.uid || meta.gid() != identity.gid {
        return Err(format!(
            "workspace is owned by {}:{} but the execution profile runs the step as {}:{}; \
             refusing before any secret is delivered",
            meta.uid(),
            meta.gid(),
            identity.uid,
            identity.gid
        ));
    }
    Ok(())
}

fn network_enabled(network: &str) -> bool {
    !(network.is_empty() || network == "none")
}

/// A step may hold secrets and a network together only when its profile says
/// so. One check on the combined request.
pub fn check_network_secrets(
    profile: &ExecutionProfile,
    network: &str,
    has_secrets: bool,
) -> Result<(), String> {
    if has_secrets && network_enabled(network) && !profile.allow_network_with_secrets {
        return Err(format!(
            "step requests network '{network}' together with secrets, and execution profile {} \
             does not grant allow_network_with_secrets; refusing",
            profile.name
        ));
    }
    Ok(())
}

/// The per-attempt secret directory.
pub fn secret_dir(run_root: &Path, execution_id: impl std::fmt::Display) -> PathBuf {
    run_root.join("secrets").join(execution_id.to_string())
}

/// Remove an attempt's secret directory. Idempotent. Callers invoke it only
/// once termination is confirmed.
pub fn remove_dir_for(run_root: &Path, execution_id: impl std::fmt::Display) {
    let _ = std::fs::remove_dir_all(secret_dir(run_root, execution_id));
}

fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

fn chown(path: &Path, identity: Identity) -> Result<(), String> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| "path is not a valid C string".to_string())?;
    // SAFETY: `c` is a valid NUL-terminated path for the call.
    let rc = unsafe { libc::chown(c.as_ptr(), identity.uid, identity.gid) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error().to_string())
    }
}

/// Write each secret to its own `0400` file owned by `identity`, in a fresh
/// directory that only flowd may list. Fails closed: on any error the
/// directory is removed and nothing is delivered.
pub fn write_secret_files(
    dir: &Path,
    secrets: &[(String, String)],
    identity: Identity,
) -> Result<(), String> {
    let result = (|| {
        std::fs::create_dir_all(dir).map_err(|e| format!("cannot create secret directory: {e}"))?;
        for (name, value) in secrets {
            if !safe_name(name) {
                return Err(format!("secret name '{name}' is not a safe file name"));
            }
            let path = dir.join(name);
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o400)
                .open(&path)
                .map_err(|e| format!("cannot create secret file for '{name}': {e}"))?;
            std::io::Write::write_all(&mut file, value.as_bytes())
                .map_err(|e| format!("cannot write secret file for '{name}': {e}"))?;
            chown(&path, identity)
                .map_err(|e| format!("cannot give secret '{name}' to the container user: {e}"))?;
        }
        // Traversal only for the container user: others cannot list or read.
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o711))
            .map_err(|e| format!("cannot set secret directory mode: {e}"))
    })();
    if result.is_err() {
        let _ = std::fs::remove_dir_all(dir);
    }
    result
}

/// What [`prepare_step`] decided for one step.
#[derive(Debug, Clone, Default)]
pub struct PreparedStep {
    /// The environment to hand the runner: the original secrets in
    /// [`SecretDelivery::Env`] mode, only `NAME_FILE` paths in file mode.
    pub env: Vec<(String, String)>,
    /// Every secret value, for output scrubbing.
    pub secret_values: Vec<String>,
}

/// Check the combined request, pin the container identity, and deliver the
/// secrets. Every check runs before anything is written.
///
/// Identity and ownership apply when the profile names a uid or gid, or the
/// step holds secrets. A step with neither keeps the existing behavior.
pub fn prepare_step(
    profile: &ExecutionProfile,
    run_root: &Path,
    execution_id: impl std::fmt::Display,
    workspace: &Path,
    sandbox: &mut SandboxConfig,
    secrets: Vec<(String, String)>,
    authority: Identity,
) -> Result<PreparedStep, String> {
    let has_secrets = !secrets.is_empty();
    check_network_secrets(profile, &sandbox.network, has_secrets)?;
    if has_secrets || profile.uid.is_some() || profile.gid.is_some() {
        let identity = select_identity(profile, authority);
        check_workspace_owner(workspace, identity)?;
        forge_sandbox::identity::set_container_identity(sandbox, identity.uid, identity.gid);
        if has_secrets && profile.secret_delivery == SecretDelivery::File {
            let dir = secret_dir(run_root, &execution_id);
            write_secret_files(&dir, &secrets, identity)?;
            sandbox
                .docker_args
                .extend(forge_sandbox::identity::secret_mount_args(&dir));
            return Ok(PreparedStep {
                env: secrets
                    .iter()
                    .map(|(n, _)| {
                        (
                            format!("{n}_FILE"),
                            format!("{}/{n}", forge_sandbox::identity::SECRET_MOUNT_POINT),
                        )
                    })
                    .collect(),
                secret_values: secrets.into_iter().map(|(_, v)| v).collect(),
            });
        }
    }
    Ok(PreparedStep {
        secret_values: secrets.iter().map(|(_, v)| v.clone()).collect(),
        env: secrets,
    })
}

/// The trust partition a step's caches live in.
///
/// Secret-holding and secret-free steps never share a cache. Network is not
/// part of the key: a networked and a confined run of one step share their
/// cache by design (the `ci.cache` contract).
pub fn trust_partition(profile_name: &str, has_secrets: bool) -> String {
    format!(
        "{}-{}",
        forge_core::cache::partition_component(profile_name),
        if has_secrets { "secrets" } else { "nosecrets" }
    )
}

/// `root/<project>/<trust partition>`: caches never cross a project or a
/// trust profile (`forge_core::cache::partition_root`).
pub fn partitioned_cache_root(root: &Path, project: &str, trust: &str) -> PathBuf {
    forge_core::cache::partition_root(root, project, trust)
}

/// The `-v` arguments for a manifest step's cache mounts, rooted in the
/// step's trust partition, and the custody guard for the step's holder
/// files. A directory that cannot be created is skipped with a warning; it
/// never fails the step. Dropping the guard removes the holder files, so the
/// caller keeps it alive exactly as long as the step runs
/// (`ci-cache-target-sweep`).
pub fn cache_mount_args(
    cache_root: &Path,
    project: &str,
    profile_name: &str,
    has_secrets: bool,
    step_id: &str,
    mounts: &[forge_flowd_protocol::CacheMount],
    workdir: &Path,
) -> (Vec<String>, Vec<String>, forge_core::cache::EphemeralDirs) {
    let root = partitioned_cache_root(
        cache_root,
        project,
        &trust_partition(profile_name, has_secrets),
    );
    // A registered mount names a cache and the container path it appears at;
    // its key is the default (empty) one.
    let mounts: Vec<forge_core::cache::CacheMount> = mounts
        .iter()
        .map(|m| forge_core::cache::CacheMount {
            name: m.name.clone(),
            key: String::new(),
            paths: vec![m.path.clone()],
            ephemeral: false,
            read_only: false,
        })
        .collect();
    let prepared = forge_core::cache::prepare_mounts_in(
        &root,
        step_id,
        &mounts,
        workdir,
        forge_sandbox::STABLE_WORKDIR,
    )
    .expect("registered mounts carry the empty key, which always resolves");
    // `ci-cache-target-sweep`: the holder files ride in the guard, which
    // removes them however the step ends (return, error, cancel, panic).
    let mut custody = forge_core::cache::EphemeralDirs(prepared.holds);
    custody.0.extend(prepared.ephemeral_dirs);
    (prepared.docker_args, prepared.warnings, custody)
}
