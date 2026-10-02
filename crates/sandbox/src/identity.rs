//! `secret-identity-delivery`: container identity chosen by the authority,
//! the read-only secret mount, and the "no docker socket, no credentials"
//! check for builders.
//!
//! [`docker_argv`](crate::docker_argv) defaults `--user` to the owner of the
//! mounted working directory. That follows whoever owns the worktree, which
//! is the wrong authority for a step that is handed a secret: the identity
//! must come from the execution profile. [`set_container_identity`] writes
//! the profile's uid and gid into the sandbox arguments, so the worktree
//! default is suppressed (`flag_supplied`) and never consulted.

use forge_core::SandboxConfig;
use std::path::Path;

/// Where delivered secrets appear inside the container.
pub const SECRET_MOUNT_POINT: &str = "/run/secrets";

/// Pin the container to `uid:gid`, replacing any `--user`/`-u` already in
/// the arguments. The result carries exactly one user flag.
pub fn set_container_identity(config: &mut SandboxConfig, uid: u32, gid: u32) {
    let mut kept = Vec::with_capacity(config.docker_args.len() + 2);
    let mut skip_next = false;
    for arg in config.docker_args.drain(..) {
        if skip_next {
            skip_next = false;
            continue;
        }
        if arg == "--user" || arg == "-u" {
            skip_next = true;
            continue;
        }
        if arg.starts_with("--user=") {
            continue;
        }
        kept.push(arg);
    }
    kept.push("--user".to_string());
    kept.push(format!("{uid}:{gid}"));
    config.docker_args = kept;
}

/// The `docker run` arguments that bind `host_dir` read-only at
/// [`SECRET_MOUNT_POINT`].
pub fn secret_mount_args(host_dir: &Path) -> Vec<String> {
    vec![
        "-v".to_string(),
        format!("{}:{}:ro", host_dir.display(), SECRET_MOUNT_POINT),
    ]
}

/// Whether any argument hands the container the docker control socket.
pub fn docker_socket_mounted(docker_args: &[String]) -> bool {
    docker_args.iter().any(|a| a.contains("docker.sock"))
}

/// A builder runs untrusted recipes: it must hold no credential and no
/// docker control socket. Returns the first violation, by name.
pub fn builder_credential_violation(config: &SandboxConfig, env: &[(String, String)]) -> Option<String> {
    if docker_socket_mounted(&config.docker_args) {
        return Some("the builder was given the docker socket".to_string());
    }
    if !env.is_empty() {
        return Some("the builder was given environment credentials".to_string());
    }
    if !config.env.is_empty() {
        return Some("the builder was told to forward host environment variables".to_string());
    }
    let mut args = config.docker_args.iter();
    while let Some(arg) = args.next() {
        let flag = arg.as_str();
        if flag == "-e" || flag == "--env" || flag == "--env-file" {
            return Some(format!("the builder was given an environment flag ({flag})"));
        }
        if flag.starts_with("--env=") || flag.starts_with("--env-file=") {
            return Some("the builder was given an environment flag".to_string());
        }
        if flag.contains(SECRET_MOUNT_POINT) {
            return Some("the builder was given a secret mount".to_string());
        }
    }
    None
}
