//! CI isolation backends (`flowd-ci-sandbox-without-docker`,
//! `docs/technical/ci-sandbox-backends.md`).
//!
//! A CI run has exactly one backend, `docker` or `fastenv`, chosen from the
//! committed `ci.sandbox`/`ci.require` keys
//! ([`forge_core::ci_backend::declared_backend`]) and never from what the
//! host happens to have. The job runs as an unprivileged uid with every
//! capability dropped, `no-new-privileges`, a read-only root and a scratch
//! tmpfs. Privileged and nested containers are refused, by name, before
//! anything spawns.

use std::path::Path;

use forge_core::ci_backend::{declared_backend, privilege_refusal, refuse_privileged_args};
pub use forge_core::ci_backend::{CiBackend, SandboxRecord, DESIGN_DOC};
use forge_core::SandboxConfig;

/// The scratch tmpfs a read-only-root CI job writes into.
pub const SCRATCH_TMPFS: &str = "/tmp:rw,exec,size=2g";

/// The refusal for a backend whose probe failed: names the backend, what is
/// missing, and the one-time admin setup it needs.
pub fn missing_message(backend: CiBackend) -> String {
    match backend {
        CiBackend::Docker => "CI sandbox 'docker' is required by ci.sandbox in .forgectl.yaml, \
             and 'docker version' did not answer on this host. An admin sets this up once: \
             install Docker Engine, start the daemon, and add the flowd user to the 'docker' \
             group. There is no fallback to another backend or to the host."
            .to_string(),
        CiBackend::Fastenv => {
            let piece = match crate::native_wire::readiness(&crate::native_wire::Probe::from_env())
            {
                Ok(_) => "none".to_string(),
                Err(e) => e,
            };
            format!(
                "CI sandbox 'fastenv' is required by ci.sandbox in \
                 .forgectl.yaml, and no fastenv service answered. fastenv forks need \
                 CAP_SYS_ADMIN for the overlay mount (monorepo crates/fastenv/src/fork.rs:69), \
                 so an admin must install the fastenv host service once. The native backend is \
                 selectable only when ctl's wire adapter, the installed server and the launcher \
                 features are all present ({piece}). There is no fallback to another backend \
                 or to the host."
            )
        }
    }
}

/// The refusal for a call site that asks `confine_ci` for an argv from a native backend. A native job is a
/// request to a provider (`native_ci::run_native_ci_job`), not an argv, so this path has nothing to return.
pub fn native_is_not_an_argv_message() -> String {
    "CI sandbox 'fastenv' is ready, and a native job is a request to the provider, not an argv: it runs \
     through forge_sandbox::native_ci::run_native_ci_job. This call site has no native path yet, so the \
     job was not run. There is no fallback to another backend or to the host."
        .to_string()
}

/// What `ci-exec` answers for a selected native backend (`ctl-native-nested-real-run`). A job that asks for
/// `nested_containers` is decided by `native_nest_wire::nested_decision`: it is admitted only when the NestHost
/// adapter, the launcher's `nest-scope` feature and the server's nested operations are all present, and otherwise
/// the refusal names the first missing piece. Nested scopes are recursive children of the job, never a docker
/// socket or a sibling. Nothing falls back to docker or the host.
pub fn native_refusal_message(
    nested_containers: bool,
    probe: &crate::native_wire::Probe,
) -> String {
    if !nested_containers {
        return native_is_not_an_argv_message();
    }
    match crate::native_nest_wire::nested_decision(probe) {
        Err(piece) => format!(
            "CI sandbox 'fastenv' cannot run nested_containers: {piece}. A native job gets recursive child \
             scopes from the provider, never a docker socket or a sibling launch, so the job was not run. \
             There is no fallback to another backend or to the host."
        ),
        Ok(()) => format!(
            "{} Nested scopes are proven: the job's service fixtures start as child scopes through \
             forge_sandbox::native_nested::run_with_services.",
            native_is_not_an_argv_message()
        ),
    }
}

/// Pick the declared backend and probe it, and only it. A failed probe is a
/// refusal, never a step to the next entry.
pub fn select_backend(
    sandbox: &[String],
    require: &str,
    available: impl Fn(CiBackend) -> bool,
) -> Result<CiBackend, String> {
    let backend = declared_backend(sandbox, require)?;
    if available(backend) {
        Ok(backend)
    } else {
        Err(missing_message(backend))
    }
}

// Plan: docs/prototypes/forge-prototype-plan.md §5 ctl row 5 (FastEnv as a first-class sandbox for flowd, at
//       parity with Docker); decision 4; §6 (canon: Docker is ctl's only sandbox)
// Intent: a hosted forge runs CI and workflow jobs on FastEnv, so flowd must select it as it selects Docker.
// Approach: this probe stays the one host answer. Parity is a recorded run of the CI job contract on both
//           sandboxes, which `fastenv::forge_ci::require_ci_parity` would read.
// Status: the probe is implemented and unchanged. Parity is a proposed scaffold; not yet implemented.
/// The real host probe. fastenv answers only when ctl's wire adapter, the installed launcher features, a grant
/// token and a version 1 server with the operations, profile, hard disk bound, volumes and `attest` the adapter
/// needs are all present (`native_wire::readiness` names the first missing piece).
pub fn backend_available(backend: CiBackend) -> bool {
    match backend {
        CiBackend::Docker => crate::docker_available(),
        CiBackend::Fastenv => {
            crate::native_wire::readiness(&crate::native_wire::Probe::from_env()).is_ok()
        }
    }
}

/// Refuse any argument that would give a CI job privilege back, and require
/// both hardening flags. Applied to the final argv, so an operator
/// `docker_args` value cannot slip past it.
pub fn check_unprivileged_argv(argv: &[String]) -> Result<(), String> {
    refuse_privileged_args(argv)?;
    let has = |flag: &str, ok: &dyn Fn(&str) -> bool| {
        argv.iter().enumerate().any(|(i, a)| {
            a.strip_prefix(&format!("{flag}=")).is_some_and(ok)
                || (a == flag && argv.get(i + 1).is_some_and(|v| ok(v)))
        })
    };
    if !has("--cap-drop", &|v| v.eq_ignore_ascii_case("ALL")) {
        return Err(privilege_refusal("a run without --cap-drop=ALL"));
    }
    if !has("--security-opt", &|v| {
        v == "no-new-privileges" || v == "no-new-privileges:true"
    }) {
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

impl SandboxTier {
    pub fn record(&self) -> SandboxRecord {
        SandboxRecord {
            backend: self.backend.as_str().to_string(),
            uid: self.uid,
            gid: self.gid,
        }
    }
}

/// Set by flowd in a `docker_api` job's environment
/// (`docs/technical/ci-docker-proxy.md`): the `uid:gid` every child the job
/// starts must run as. The proxy refuses any other, so the argv builder
/// asks for exactly this one. Unset everywhere else.
pub const DOCKER_API_CHILD_ENV: &str = "FORGE_DOCKER_API_CHILD";

/// The child identity a `docker_api` job must use, when this process runs
/// inside one. `None` when unset; a malformed or root value is an error,
/// never a silent fallback to the workspace owner.
pub fn docker_api_child() -> Result<Option<(u32, u32)>, String> {
    let value = match std::env::var(DOCKER_API_CHILD_ENV) {
        Ok(v) if !v.is_empty() => v,
        _ => return Ok(None),
    };
    let parsed = value
        .split_once(':')
        .and_then(|(u, g)| Some((u.parse::<u32>().ok()?, g.parse::<u32>().ok()?)));
    match parsed {
        Some((u, g)) if u != 0 && g != 0 => Ok(Some((u, g))),
        _ => Err(format!(
            "{DOCKER_API_CHILD_ENV}='{value}' is not a non-root numeric uid:gid"
        )),
    }
}

/// Build the docker backend's argv for a CI step: today's confined argv,
/// plus a read-only root and a scratch tmpfs, checked against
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
    let scratch = SCRATCH_TMPFS.split(':').next().unwrap_or_default();
    let targets_scratch = |spec: &str| spec.split(':').next() == Some(scratch);
    let bind_targets_scratch = |spec: &str| spec.split(':').nth(1) == Some(scratch);
    let scratch_mounted = argv.windows(2).any(|w| {
        (w[0] == "--tmpfs" && targets_scratch(&w[1]))
            || (w[0] == "-v" && bind_targets_scratch(&w[1]))
    }) || argv
        .iter()
        .any(|a| a.strip_prefix("--tmpfs=").is_some_and(targets_scratch));
    if !scratch_mounted {
        argv.push("--tmpfs".into());
        argv.push(SCRATCH_TMPFS.into());
    }
    argv.extend(tail);
    // Inside a `docker_api` job the child runs as the proxy's isolated uid,
    // never the workspace owner; the record names the uid it ran as.
    let (uid, gid) = match docker_api_child()? {
        Some((child_uid, child_gid)) => {
            let at = argv.iter().position(|a| a == "--user").ok_or_else(|| {
                "the CI argv has no --user to set the docker_api child uid on".to_string()
            })?;
            argv[at + 1] = format!("{child_uid}:{child_gid}");
            (child_uid, child_gid)
        }
        None => (uid, gid),
    };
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

/// The confined invocation of `program args` for one CI command, and the
/// tier it runs as. The one entry point both the forgectl executor
/// (`forge_ci::exec::run_confined`) and flowd's spawn
/// (`forge_flowd::spawn`) use, so a run flowd executes and a run forgectl
/// executes record the same fact by the same rule.
///
/// A project that declared `ci.sandbox`/`ci.require` (carried on
/// [`SandboxConfig::ci_sandbox`]/[`SandboxConfig::ci_require`]) gets the one
/// declared backend, probed by `available` and never a later one, and the
/// unprivileged read-only argv. A project that declared neither keeps the
/// pre-backend argv and records docker with the uid it starts as: the
/// mounted directory's owner, or 0 for a `nested_containers` run, whose
/// image starts as root.
#[allow(clippy::too_many_arguments)]
pub fn confine_ci(
    cfg: &SandboxConfig,
    workdir: &Path,
    mount: &crate::StableMount,
    extra_volumes: &[String],
    run_label: &str,
    program: &str,
    args: &[String],
    available: impl Fn(CiBackend) -> bool,
) -> Result<((String, Vec<String>), SandboxTier), String> {
    if forge_core::ci_backend::is_declared(&cfg.ci_sandbox, &cfg.ci_require) {
        let backend = select_backend(&cfg.ci_sandbox, &cfg.ci_require, available)?;
        if backend == CiBackend::Fastenv {
            return Err(native_refusal_message(
                cfg.nested_containers,
                &crate::native_wire::Probe::from_env(),
            ));
        }
        if backend != CiBackend::Docker {
            return Err(missing_message(backend));
        }
        let mut volumes = vec![if cfg.workspace_read_only {
            format!("{}:ro", mount.volume)
        } else {
            mount.volume.clone()
        }];
        volumes.extend(extra_volumes.iter().cloned());
        let (wrapper, tier) = ci_docker_argv(
            cfg,
            workdir,
            &mount.container_dir,
            &volumes,
            Some(run_label),
        )?;
        return Ok((crate::apply_sandbox(&wrapper, program, args)?, tier));
    }
    let wrapped =
        crate::confine_retained_in(cfg, workdir, mount, extra_volumes, run_label, program, args)?;
    let (uid, gid) = if cfg.nested_containers {
        (0, 0)
    } else {
        crate::owner_of_path(workdir)?
    };
    Ok((
        wrapped,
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

    /// A missing first backend is refused by name; the second entry is never
    /// probed, so there is no fallback.
    #[test]
    fn missing_backend_is_refused_and_never_falls_back() {
        let probed = std::cell::RefCell::new(Vec::new());
        let err = select_backend(&s(&["docker", "fastenv"]), "", |b| {
            probed.borrow_mut().push(b);
            b == CiBackend::Fastenv
        })
        .unwrap_err();
        assert_eq!(*probed.borrow(), vec![CiBackend::Docker]);
        assert!(err.contains("'docker' is required"), "{err}");
        assert!(err.contains("docker' group"), "{err}");
        assert!(err.contains("no fallback"), "{err}");

        let err = select_backend(&s(&["fastenv"]), "", |_| false).unwrap_err();
        assert!(err.contains("fastenv host service"), "{err}");
        assert!(err.contains("CAP_SYS_ADMIN"), "{err}");
        assert_eq!(
            select_backend(&s(&["docker"]), "", |_| true),
            Ok(CiBackend::Docker)
        );
    }

    /// Hermetic: the probe is pointed at nothing, so the answer is false and the missing piece is named.
    #[test]
    fn fastenv_probe_names_the_missing_piece_when_nothing_is_installed() {
        let nothing = crate::native_wire::Probe {
            socket: "/nonexistent/fastenv.sock".into(),
            launcher: "/nonexistent/fastenv-ns".into(),
            token: None,
        };
        let why = crate::native_wire::readiness(&nothing).unwrap_err();
        assert!(why.contains("missing piece: installed launcher"), "{why}");
    }

    #[test]
    fn ci_docker_argv_is_unprivileged_read_only_and_names_the_uid() {
        let dir = std::env::current_dir().unwrap();
        let (argv, tier) =
            ci_docker_argv(&config(), &dir, Path::new("/workspace"), &[], None).unwrap();
        let (uid, gid) = crate::owner_of_path(&dir).unwrap();
        assert_ne!(uid, 0, "run the suite as an ordinary user");
        assert_eq!(
            tier.record(),
            SandboxRecord {
                backend: "docker".into(),
                uid,
                gid
            }
        );
        for want in [
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges",
            "--read-only",
            "--network=none",
            SCRATCH_TMPFS,
        ] {
            assert!(argv.iter().any(|a| a == want), "{want} missing: {argv:?}");
        }
        let user = argv.iter().position(|a| a == "--user").expect("--user");
        assert_eq!(argv[user + 1], format!("{uid}:{gid}"));
        assert!(!argv.iter().any(|a| a == "--privileged"), "{argv:?}");
        assert_eq!(argv[argv.len() - 2], "alpine:3");
        assert_eq!(argv[argv.len() - 1], crate::CMD_PLACEHOLDER);
    }

    /// A project that already bind-mounts the scratch path (ctl's own
    /// `scratch` cache) gets no second mount on top of it.
    #[test]
    fn an_existing_scratch_bind_mount_is_kept() {
        let dir = std::env::current_dir().unwrap();
        let scratch_bind = format!("{}:{}", dir.display(), "/tmp");
        let cfg = SandboxConfig {
            docker_args: vec!["-v".into(), scratch_bind],
            ..config()
        };
        let (argv, _) = ci_docker_argv(&cfg, &dir, Path::new("/workspace"), &[], None).unwrap();
        assert!(!argv.iter().any(|a| a == SCRATCH_TMPFS), "{argv:?}");
        assert!(argv.iter().any(|a| a == "--read-only"), "{argv:?}");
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
            s(&["--userns=host"]),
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
