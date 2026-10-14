//! CI isolation backends (`flowd-ci-sandbox-without-docker`,
//! `docs/technical/ci-sandbox-backends.md`).
//!
//! A CI run has exactly one backend, `docker` or `fastenv`, chosen from the
//! committed `ci.sandbox`/`ci.require` keys and never from what the host
//! happens to have. The job runs as an unprivileged uid with every
//! capability dropped and `no-new-privileges`. Privileged and nested
//! containers are refused, by name, before anything spawns.

use std::path::Path;

use forge_core::SandboxConfig;

/// The design note every refusal here points at.
pub const DESIGN_DOC: &str = "docs/technical/ci-sandbox-backends.md";

/// One CI isolation backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CiBackend {
    Docker,
    Fastenv,
}

impl CiBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            CiBackend::Docker => "docker",
            CiBackend::Fastenv => "fastenv",
        }
    }

    pub fn parse(name: &str) -> Result<CiBackend, String> {
        match name {
            "docker" => Ok(CiBackend::Docker),
            "fastenv" => Ok(CiBackend::Fastenv),
            other => Err(format!(
                "ci.sandbox names '{other}', which is not a CI backend. Known: docker, fastenv."
            )),
        }
    }

    /// The refusal for a backend whose probe failed: names the backend, what
    /// is missing, and the one-time admin setup it needs.
    pub fn missing_message(self) -> String {
        match self {
            CiBackend::Docker => {
                "CI sandbox 'docker' is required by ci.sandbox in .forgectl.yaml, \
                 and 'docker version' did not answer on this host. An admin sets this up once: \
                 install Docker Engine, start the daemon, and add the flowd user to the 'docker' \
                 group. There is no fallback to another backend or to the host."
                    .to_string()
            }
            CiBackend::Fastenv => "CI sandbox 'fastenv' is required by ci.sandbox in \
                 .forgectl.yaml, and no fastenv service answered. fastenv forks need \
                 CAP_SYS_ADMIN for the overlay mount (monorepo crates/fastenv/src/fork.rs:69), \
                 so an admin must install the fastenv host service once. That service does not \
                 exist yet. There is no fallback to another backend or to the host."
                .to_string(),
        }
    }
}

/// The backend a project's committed declaration requires.
///
/// `require` wins; otherwise the first entry. An empty `sandbox` means
/// `[docker]`, today's behaviour. Later entries are validated but never used
/// as a fallback.
pub fn declared_backend(sandbox: &[String], require: Option<&str>) -> Result<CiBackend, String> {
    let mut listed = Vec::new();
    for name in sandbox {
        let backend = CiBackend::parse(name)?;
        if listed.contains(&backend) {
            return Err(format!("ci.sandbox lists '{name}' twice."));
        }
        listed.push(backend);
    }
    if listed.is_empty() {
        listed.push(CiBackend::Docker);
    }
    match require {
        Some(name) => {
            let backend = CiBackend::parse(name)?;
            if !listed.contains(&backend) {
                return Err(format!(
                    "ci.require is '{name}', which ci.sandbox does not list."
                ));
            }
            Ok(backend)
        }
        None => Ok(listed[0]),
    }
}

/// Pick the backend and probe it, and only it. A failed probe is a refusal,
/// never a step to the next entry.
pub fn select_backend(
    sandbox: &[String],
    require: Option<&str>,
    available: impl Fn(CiBackend) -> bool,
) -> Result<CiBackend, String> {
    let backend = declared_backend(sandbox, require)?;
    if available(backend) {
        Ok(backend)
    } else {
        Err(backend.missing_message())
    }
}

/// The real host probe. fastenv has no host service yet, so it never answers.
pub fn backend_available(backend: CiBackend) -> bool {
    match backend {
        CiBackend::Docker => crate::docker_available(),
        CiBackend::Fastenv => false,
    }
}

fn privilege_refusal(what: &str) -> String {
    format!(
        "CI sandbox refuses '{what}': a CI job runs as an unprivileged uid with --cap-drop=ALL and \
         no-new-privileges. Privileged and nested containers are not allowed ({DESIGN_DOC})."
    )
}

/// Refuse any argument that would give a CI job privilege back. Applied to
/// the final argv, so an operator `docker_args` value cannot slip past it.
pub fn check_unprivileged_argv(argv: &[String]) -> Result<(), String> {
    let mut has_cap_drop_all = false;
    let mut has_nnp = false;
    let mut i = 0;
    while i < argv.len() {
        let arg = argv[i].as_str();
        let next = argv.get(i + 1).map(String::as_str).unwrap_or("");
        let value = |flag: &str| -> Option<String> {
            if arg == flag {
                Some(next.to_string())
            } else {
                arg.strip_prefix(&format!("{flag}=")).map(str::to_string)
            }
        };
        if arg == "--privileged" || arg.starts_with("--privileged=") {
            return Err(privilege_refusal("--privileged"));
        }
        if let Some(cap) = value("--cap-add") {
            return Err(privilege_refusal(&format!("--cap-add={cap}")));
        }
        if let Some(cap) = value("--cap-drop") {
            if cap.eq_ignore_ascii_case("ALL") {
                has_cap_drop_all = true;
            }
        }
        if let Some(opt) = value("--security-opt") {
            if opt == "no-new-privileges" || opt == "no-new-privileges:true" {
                has_nnp = true;
            } else if opt.contains("unconfined") || opt.starts_with("no-new-privileges:false") {
                return Err(privilege_refusal(&format!("--security-opt={opt}")));
            }
        }
        for flag in ["--user", "-u"] {
            if let Some(user) = value(flag) {
                let name = user.split(':').next().unwrap_or("");
                if name == "0" || name == "root" {
                    return Err(privilege_refusal(&format!("{flag} {user}")));
                }
            }
        }
        for flag in ["-v", "--volume", "--mount"] {
            if let Some(spec) = value(flag) {
                if spec.contains("docker.sock") {
                    return Err(privilege_refusal(&format!("{flag} {spec}")));
                }
            }
        }
        for flag in ["--pid", "--userns", "--ipc", "--uts"] {
            if value(flag).as_deref() == Some("host") {
                return Err(privilege_refusal(&format!("{flag}=host")));
            }
        }
        i += 1;
    }
    if !has_cap_drop_all {
        return Err(privilege_refusal("a run without --cap-drop=ALL"));
    }
    if !has_nnp {
        return Err(privilege_refusal("a run without no-new-privileges"));
    }
    Ok(())
}

/// Which backend ran a CI job, and as whom: the run-record fact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxTier {
    pub backend: CiBackend,
    pub uid: u32,
    pub gid: u32,
}

/// Build the docker backend's argv for a CI step: today's confined argv,
/// plus a read-only root and a `/tmp` tmpfs, checked against
/// [`check_unprivileged_argv`]. Ends in [`crate::CMD_PLACEHOLDER`].
///
/// Refuses `nested_containers`, and refuses a workspace owned by root (the
/// job would run as uid 0).
pub fn ci_docker_argv(
    config: &SandboxConfig,
    owner_dir: &Path,
    container_workdir: &Path,
    volumes: &[String],
    run_label: Option<&str>,
) -> Result<(Vec<String>, SandboxTier), String> {
    if config.nested_containers {
        return Err(privilege_refusal("nested_containers"));
    }
    let (uid, gid) = crate::owner_of_path(owner_dir)?;
    if uid == 0 {
        return Err(format!(
            "CI sandbox refuses to run the job as uid 0: the mounted workspace {} is owned by \
             root. Run CI from a checkout owned by an ordinary user.",
            owner_dir.display()
        ));
    }
    let mut argv = crate::docker_argv_with_lifecycle_in(
        config,
        owner_dir,
        container_workdir,
        volumes,
        run_label,
    )?;
    // Image and placeholder are the last two; hardening goes before them.
    let tail = argv.split_off(argv.len() - 2);
    if !argv
        .iter()
        .any(|a| a == "--read-only" || a.starts_with("--read-only="))
    {
        argv.push("--read-only".into());
    }
    let tmp_mounted = argv
        .windows(2)
        .any(|w| w[0] == "--tmpfs" && w[1].starts_with("/tmp"))
        || argv.iter().any(|a| a.starts_with("--tmpfs=/tmp"))
        || volumes.iter().any(|v| v.split(':').nth(1) == Some("/tmp"));
    if !tmp_mounted {
        argv.push("--tmpfs".into());
        argv.push("/tmp:rw,exec,size=2g".into());
    }
    argv.extend(tail);
    check_unprivileged_argv(&argv)?;
    Ok((
        argv,
        SandboxTier {
            backend: CiBackend::Docker,
            uid,
            gid,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    fn config() -> SandboxConfig {
        SandboxConfig {
            image: "alpine:3".into(),
            ..Default::default()
        }
    }

    #[test]
    fn declared_backend_defaults_to_docker_and_honours_require() {
        assert_eq!(declared_backend(&[], None), Ok(CiBackend::Docker));
        assert_eq!(
            declared_backend(&s(&["docker", "fastenv"]), None),
            Ok(CiBackend::Docker)
        );
        assert_eq!(
            declared_backend(&s(&["docker", "fastenv"]), Some("fastenv")),
            Ok(CiBackend::Fastenv)
        );
        assert!(declared_backend(&s(&["podman"]), None)
            .unwrap_err()
            .contains("'podman', which is not a CI backend"));
        assert!(declared_backend(&s(&["docker"]), Some("fastenv"))
            .unwrap_err()
            .contains("ci.sandbox does not list"));
        assert!(declared_backend(&s(&["docker", "docker"]), None)
            .unwrap_err()
            .contains("twice"));
    }

    /// A missing first backend is refused by name; the second entry is never
    /// probed, so there is no fallback.
    #[test]
    fn missing_backend_is_refused_and_never_falls_back() {
        let probed = std::cell::RefCell::new(Vec::new());
        let err = select_backend(&s(&["docker", "fastenv"]), None, |b| {
            probed.borrow_mut().push(b);
            b == CiBackend::Fastenv
        })
        .unwrap_err();
        assert_eq!(*probed.borrow(), vec![CiBackend::Docker]);
        assert!(err.contains("'docker' is required"), "{err}");
        assert!(err.contains("docker' group"), "{err}");
        assert!(err.contains("no fallback"), "{err}");

        let err = select_backend(&s(&["fastenv"]), None, |_| false).unwrap_err();
        assert!(err.contains("fastenv host service"), "{err}");
        assert!(err.contains("CAP_SYS_ADMIN"), "{err}");
        assert_eq!(
            select_backend(&s(&["docker"]), None, |_| true),
            Ok(CiBackend::Docker)
        );
    }

    #[test]
    fn fastenv_probe_never_answers_until_its_service_exists() {
        assert!(!backend_available(CiBackend::Fastenv));
    }

    #[test]
    fn ci_docker_argv_is_unprivileged_read_only_and_names_the_uid() {
        let dir = std::env::current_dir().unwrap();
        let (argv, tier) =
            ci_docker_argv(&config(), &dir, Path::new("/workspace"), &[], None).unwrap();
        let (uid, gid) = crate::owner_of_path(&dir).unwrap();
        assert_ne!(uid, 0, "run the suite as an ordinary user");
        assert_eq!(
            tier,
            SandboxTier {
                backend: CiBackend::Docker,
                uid,
                gid
            }
        );
        for want in [
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges",
            "--read-only",
            "--network=none",
            "/tmp:rw,exec,size=2g",
        ] {
            assert!(argv.iter().any(|a| a == want), "{want} missing: {argv:?}");
        }
        let user = argv.iter().position(|a| a == "--user").expect("--user");
        assert_eq!(argv[user + 1], format!("{uid}:{gid}"));
        assert!(!argv.iter().any(|a| a == "--privileged"), "{argv:?}");
        assert_eq!(argv[argv.len() - 2], "alpine:3");
        assert_eq!(argv[argv.len() - 1], crate::CMD_PLACEHOLDER);
    }

    #[test]
    fn nested_containers_is_refused_before_any_argv_exists() {
        let cfg = SandboxConfig {
            nested_containers: true,
            ..config()
        };
        let dir = std::env::current_dir().unwrap();
        let err = ci_docker_argv(&cfg, &dir, Path::new("/workspace"), &[], None).unwrap_err();
        assert!(err.contains("nested_containers"), "{err}");
    }

    #[test]
    fn operator_docker_args_cannot_regain_privilege() {
        let dir = std::env::current_dir().unwrap();
        for bad in [
            s(&["--privileged"]),
            s(&["--cap-add=SYS_ADMIN"]),
            s(&["--cap-add", "NET_ADMIN"]),
            s(&["--user", "0:0"]),
            s(&["-u", "root"]),
            s(&["--security-opt", "seccomp=unconfined"]),
            s(&["-v", "/var/run/docker.sock:/var/run/docker.sock"]),
            s(&["--pid=host"]),
        ] {
            let cfg = SandboxConfig {
                docker_args: bad.clone(),
                ..config()
            };
            let err = ci_docker_argv(&cfg, &dir, Path::new("/workspace"), &[], None)
                .expect_err(&format!("{bad:?} must be refused"));
            assert!(err.contains("CI sandbox refuses"), "{bad:?}: {err}");
        }
    }

    #[test]
    fn a_root_owned_workspace_is_refused() {
        let err = ci_docker_argv(
            &config(),
            Path::new("/"),
            Path::new("/workspace"),
            &[],
            None,
        )
        .unwrap_err();
        assert!(err.contains("uid 0"), "{err}");
    }

    #[test]
    fn the_argv_check_requires_both_hardening_flags() {
        assert!(
            check_unprivileged_argv(&s(&["docker", "run", "--cap-drop=ALL"]))
                .unwrap_err()
                .contains("no-new-privileges")
        );
        assert!(check_unprivileged_argv(&s(&[
            "docker",
            "run",
            "--security-opt=no-new-privileges"
        ]))
        .unwrap_err()
        .contains("--cap-drop=ALL"));
        assert!(check_unprivileged_argv(&s(&[
            "docker",
            "run",
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges"
        ]))
        .is_ok());
    }
}
