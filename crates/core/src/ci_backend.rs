//! CI isolation backend declaration (`flowd-ci-sandbox-without-docker`,
//! `docs/technical/ci-sandbox-backends.md`).
//!
//! `ci.sandbox` lists backends; `ci.require`, else the first entry, is the
//! one backend for every run. Later entries are never a fallback. A project
//! that declares either key also accepts the unprivileged rule: no
//! `nested_containers` and no privilege-granting `docker_args`, refused at
//! config load. The probe and the argv live in `forge_sandbox::backend`.

use serde::{Deserialize, Serialize};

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
}

/// The backend a project's committed declaration requires. `require` empty
/// means none; `sandbox` empty means `[docker]`.
pub fn declared_backend(sandbox: &[String], require: &str) -> Result<CiBackend, String> {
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
    if require.is_empty() {
        return Ok(listed[0]);
    }
    let backend = CiBackend::parse(require)?;
    if !listed.contains(&backend) {
        return Err(format!(
            "ci.require is '{require}', which ci.sandbox does not list."
        ));
    }
    Ok(backend)
}

/// Whether a project opted into the declared-backend rule.
pub fn is_declared(sandbox: &[String], require: &str) -> bool {
    !sandbox.is_empty() || !require.is_empty()
}

/// The refusal for an argument or capability that gives a CI job privilege.
pub fn privilege_refusal(what: &str) -> String {
    format!(
        "CI sandbox refuses '{what}': a CI job runs as an unprivileged uid with --cap-drop=ALL and \
         no-new-privileges. Privileged and nested containers are not allowed ({DESIGN_DOC})."
    )
}

/// Refuse any `docker run` argument that would give a CI job privilege back:
/// `--privileged`, `--cap-add`, a root `--user`, an `unconfined` or
/// `no-new-privileges:false` security option, a docker socket mount, and
/// host pid/ipc/uts/userns.
pub fn refuse_privileged_args(args: &[String]) -> Result<(), String> {
    for (i, arg) in args.iter().enumerate() {
        let arg = arg.as_str();
        let next = args.get(i + 1).map(String::as_str).unwrap_or("");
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
        if let Some(opt) = value("--security-opt") {
            if opt.contains("unconfined") || opt.starts_with("no-new-privileges:false") {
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
    }
    Ok(())
}

/// Refuse `nested_containers` in a capability list.
pub fn refuse_nested(capabilities: &[String]) -> Result<(), String> {
    if capabilities.iter().any(|c| c == "nested_containers") {
        return Err(privilege_refusal("nested_containers"));
    }
    Ok(())
}

/// The run-record fact: which backend ran a CI job, and as whom.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxRecord {
    pub backend: String,
    pub uid: u32,
    pub gid: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn declared_backend_defaults_to_docker_and_honours_require() {
        assert_eq!(declared_backend(&[], ""), Ok(CiBackend::Docker));
        assert_eq!(
            declared_backend(&s(&["fastenv", "docker"]), ""),
            Ok(CiBackend::Fastenv)
        );
        assert_eq!(
            declared_backend(&s(&["docker", "fastenv"]), "fastenv"),
            Ok(CiBackend::Fastenv)
        );
        assert!(declared_backend(&s(&["podman"]), "")
            .unwrap_err()
            .contains("'podman', which is not a CI backend"));
        assert!(declared_backend(&s(&["docker"]), "fastenv")
            .unwrap_err()
            .contains("does not list"));
        assert!(declared_backend(&s(&["docker", "docker"]), "")
            .unwrap_err()
            .contains("twice"));
    }

    #[test]
    fn each_privileged_arg_is_refused_by_name() {
        for (bad, name) in [
            (s(&["--privileged"]), "--privileged"),
            (s(&["--cap-add=SYS_ADMIN"]), "--cap-add=SYS_ADMIN"),
            (s(&["--cap-add", "NET_ADMIN"]), "--cap-add=NET_ADMIN"),
            (s(&["--user", "0:0"]), "--user 0:0"),
            (s(&["-u", "root"]), "-u root"),
            (
                s(&["--security-opt", "seccomp=unconfined"]),
                "seccomp=unconfined",
            ),
            (
                s(&["-v", "/var/run/docker.sock:/var/run/docker.sock"]),
                "docker.sock",
            ),
            (s(&["--pid=host"]), "--pid=host"),
            (s(&["--userns", "host"]), "--userns=host"),
            (s(&["--ipc=host"]), "--ipc=host"),
            (s(&["--uts=host"]), "--uts=host"),
        ] {
            let err = refuse_privileged_args(&bad).expect_err(&format!("{bad:?}"));
            assert!(err.contains(name), "{bad:?}: {err}");
        }
        assert!(
            refuse_privileged_args(&s(&["--cpus=4", "--user", "1003:1003", "-v", "a:b"])).is_ok()
        );
        assert!(refuse_nested(&s(&["network", "nested_containers"])).is_err());
        assert!(refuse_nested(&s(&["network"])).is_ok());
    }
}
