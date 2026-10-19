//! `no-root-assumptions`: a confined container gets a private HOME, never
//! the image's HOME and never a scratch directory shared with other
//! processes. It is a tmpfs at `LOGIN_HOME`, owned by the uid the container
//! process runs as, so the operator's uid can write to it and nothing else
//! needs to.

use crate::LOGIN_HOME;

/// The `--tmpfs` spec for a private HOME: empty, private to its owner, owned
/// by the uid the container process runs as, and executable. Docker mounts a
/// tmpfs with explicit options as `noexec` unless `exec` is named, so without
/// it every program the job runs from HOME fails at execve with EACCES. The
/// `nosuid` and `nodev` defaults stay.
pub(crate) fn login_home_tmpfs(uid: u32, gid: u32) -> String {
    format!("{LOGIN_HOME}:rw,exec,mode=0700,uid={uid},gid={gid}")
}

/// The uid and gid the container process runs as, for the owner of its private
/// HOME. An explicit numeric `--user` wins, since docker runs the process as
/// that; otherwise it is the mounted directory's owner, the `--user` this crate
/// supplies by default. Refused by name when neither names a uid.
pub(crate) fn container_identity(
    docker_args: &[String],
    owner: Result<(u32, u32), String>,
) -> Result<(u32, u32), String> {
    let explicit = crate::flag_value(docker_args, &["--user", "-u"]).and_then(|user| {
        let (uid, gid) = match user.split_once(':') {
            Some((uid, gid)) => (uid.parse::<u32>().ok()?, gid.parse::<u32>().ok()),
            None => (user.parse::<u32>().ok()?, None),
        };
        let owner_gid = owner.as_ref().ok().map(|(_, gid)| *gid);
        Some((uid, gid.or(owner_gid)?))
    });
    match explicit {
        Some(identity) => Ok(identity),
        None => {
            owner.map_err(|e| format!("cannot name the uid for the container's private HOME: {e}"))
        }
    }
}

/// The arguments that give a container its private HOME. Empty when the
/// operator names HOME, or forwards it from the caller's environment, since
/// that choice stands. A login profile has already set HOME to `LOGIN_HOME`,
/// and this adds the tmpfs under it. When no uid can be named, no tmpfs is
/// mounted and the caller is told so.
pub(crate) fn private_home_args(
    docker_args: &[String],
    env: &[String],
    owner: Result<(u32, u32), String>,
) -> Vec<String> {
    let login_home_env = format!("HOME={LOGIN_HOME}");
    let operator_home = docker_args
        .iter()
        .any(|a| a == "HOME" || (a.starts_with("HOME=") && *a != login_home_env))
        || env.iter().any(|e| e == "HOME");
    if operator_home {
        return Vec::new();
    }
    let mut args = Vec::new();
    if !docker_args.contains(&login_home_env) {
        args.push("-e".to_string());
        args.push(login_home_env);
    }
    let tmpfs_taken = docker_args.iter().any(|a| {
        a.trim_start_matches("--tmpfs=")
            .starts_with(&format!("{LOGIN_HOME}:"))
    });
    match container_identity(docker_args, owner) {
        Ok((uid, gid)) if !tmpfs_taken => {
            args.push("--tmpfs".to_string());
            args.push(login_home_tmpfs(uid, gid));
        }
        Ok(_) => {}
        Err(e) => eprintln!("Warning: no private HOME for the container: {e}"),
    }
    args
}
