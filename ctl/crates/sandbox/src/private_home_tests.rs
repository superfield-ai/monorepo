//! `no-root-assumptions`: every confined container gets a private HOME, a
//! tmpfs at the login path owned by the uid the process runs as, and never
//! `HOME=/tmp`. Container argv is built with `docker_argv`; the identity test
//! runs a real container and reads `id -u` from inside it.

use super::*;
use crate::private_home::container_identity;
use std::path::{Path, PathBuf};

fn config(image: &str) -> SandboxConfig {
    SandboxConfig {
        image: image.to_string(),
        ..SandboxConfig::default()
    }
}

/// A scratch directory this process owns, so the private HOME's expected
/// owner is the test's own uid rather than whoever owns a system path.
fn owned_scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("forge-home-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// `no-root-assumptions`: a container with no HOME of its own gets a
/// private tmpfs HOME at the login path, owned by the uid it runs as, and
/// never the `HOME=/tmp` shared scratch directory.
#[test]
fn a_plain_container_gets_a_private_uid_owned_home_and_never_home_tmp() {
    let dir = owned_scratch("plain");
    let (uid, gid) = owner_of_path(&dir).unwrap();
    let argv = docker_argv(&config("agent:1"), &dir, &[]).unwrap();
    assert!(!argv.iter().any(|a| a == "HOME=/tmp"), "{:?}", argv);
    assert!(argv.contains(&format!("HOME={LOGIN_HOME}")), "{:?}", argv);
    let want = format!("{LOGIN_HOME}:rw,exec,mode=0700,uid={uid},gid={gid}");
    let pair = argv.windows(2).any(|w| w[0] == "--tmpfs" && w[1] == want);
    assert!(pair, "no private HOME tmpfs {want} in {:?}", argv);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The retained lifecycle (`run_label` set) builds its argv through the
/// same path, so it carries the same private HOME and no `HOME=/tmp`.
#[test]
fn a_retained_container_gets_the_same_private_home() {
    let dir = owned_scratch("retained");
    let argv = docker_argv_retained(&config("agent:1"), &dir, &[], "run-label").unwrap();
    assert!(!argv.iter().any(|a| a == "HOME=/tmp"), "{:?}", argv);
    assert!(
        argv.iter()
            .any(|a| a.starts_with(&format!("{LOGIN_HOME}:rw,exec,mode=0700,uid="))),
        "{:?}",
        argv
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// An operator who names HOME keeps it, and no private HOME tmpfs is added
/// on top of their choice.
#[test]
fn an_operator_named_home_is_kept_and_no_private_home_is_added() {
    let dir = owned_scratch("operator");
    let mut cfg = config("agent:1");
    cfg.docker_args = vec!["-e".into(), "HOME=/work/home".into()];
    let argv = docker_argv(&cfg, &dir, &[]).unwrap();
    assert!(argv.contains(&"HOME=/work/home".to_string()), "{:?}", argv);
    assert!(
        !argv
            .iter()
            .any(|a| a.starts_with(&format!("{LOGIN_HOME}:"))),
        "{:?}",
        argv
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `container_identity` names the uid the process runs as: an explicit
/// numeric `--user` wins, and a non-numeric one with no owner is refused.
#[test]
fn container_identity_prefers_an_explicit_numeric_user_and_refuses_neither() {
    let user = vec!["--user".to_string(), "4242:4343".to_string()];
    assert_eq!(
        container_identity(&user, Err("no owner".into())).unwrap(),
        (4242, 4343)
    );
    let named = vec!["--user".to_string(), "alice".to_string()];
    assert!(container_identity(&named, Err("no owner".into())).is_err());
    assert_eq!(
        container_identity(&named, Ok((7, 8))).unwrap(),
        (7, 8),
        "a name falls back to the owner"
    );
}

/// `docker-api-lane-blocks-unprivileged-exec`: a confined job runs a program
/// it wrote itself, as an unprivileged uid, from its private HOME and from
/// the workspace. Docker mounts a tmpfs with explicit options as `noexec`
/// unless `exec` is named, so the HOME run fails at execve with EACCES
/// without it. Skipped where docker is unavailable.
#[test]
fn a_confined_job_execs_a_user_owned_program_from_home_and_the_workspace() {
    let docker = std::process::Command::new("docker")
        .args(["version", "--format", "{{.Server.Version}}"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !docker {
        forge_test_skip::record(env!("CARGO_CRATE_NAME"), "docker is not available");
        return;
    }
    let dir = owned_scratch("exec");
    if owner_of_path(&dir).unwrap().0 == 0 {
        std::os::unix::fs::chown(&dir, Some(65534), Some(65534)).unwrap();
    }
    let cfg = config("busybox:1.36");
    let mount = format!("{}:/workspace", dir.display());
    let argv = docker_argv_with_lifecycle_in(
        &cfg,
        &dir,
        Path::new("/workspace"),
        std::slice::from_ref(&mount),
        None,
    )
    .unwrap();
    let script = format!(
        "mkdir -p /workspace/.forge-tmp && for p in {LOGIN_HOME}/probe \
         /workspace/.forge-tmp/probe; do printf '#!/bin/sh\\necho exec-ok\\n' > $p \
         && chmod 755 $p && $p; done"
    );
    let (program, args) = apply_sandbox(&argv, "sh", &["-c".to_string(), script]).unwrap();
    let out = std::process::Command::new(&program)
        .args(&args)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout)
            .matches("exec-ok")
            .count(),
        2,
        "the job did not exec both programs: {stderr}"
    );
}

/// `no-root-assumptions`: a confined job reads `id -u` from inside its
/// container, and that is the uid that owns the workspace, never 0 unless
/// `nested_containers` was granted. Skipped where docker is unavailable.
#[test]
fn a_confined_job_runs_as_the_workspace_owner_never_as_root() {
    let docker = std::process::Command::new("docker")
        .args(["version", "--format", "{{.Server.Version}}"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !docker {
        forge_test_skip::record(env!("CARGO_CRATE_NAME"), "docker is not available");
        return;
    }
    let dir = owned_scratch("identity");
    // As root the scratch dir is root-owned, and a root-owned workspace maps
    // the job to uid 0 by design. Hand it to `nobody` so the test checks the
    // never-root rule rather than the workspace owner's uid.
    if owner_of_path(&dir).unwrap().0 == 0 {
        std::os::unix::fs::chown(&dir, Some(65534), Some(65534)).unwrap();
    }
    let (owner, _) = owner_of_path(&dir).unwrap();
    let cfg = SandboxConfig {
        image: "busybox:1.36".into(),
        ..SandboxConfig::default()
    };
    let (program, args) = confine(
        &cfg,
        &dir,
        &[],
        "sh",
        &["-c".to_string(), "id -u".to_string()],
    )
    .unwrap();
    let out = std::process::Command::new(&program)
        .args(&args)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let seen: u32 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
    assert_ne!(
        seen, 0,
        "the confined job ran as root without nested_containers"
    );
    assert_eq!(seen, owner, "the confined job runs as the workspace owner");
}
