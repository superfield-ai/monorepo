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

/// Config-load check of a project's `ci:` section. A declared project is
/// refused for privilege or an unpinned registry image; an undeclared one
/// asking for privilege is warned on stderr. A `dockerfile:` spec's FROM
/// lines are checked when a run reads the file.
pub fn validate_ci(
    ci: &crate::config::CiSection,
    sandbox_image: &str,
    file: &str,
) -> Result<(), String> {
    let capability_lists = std::iter::once(ci.capabilities.as_slice())
        .chain(ci.workflow.iter().map(|s| s.capabilities.as_slice()));
    if !is_declared(&ci.sandbox, &ci.require) {
        if let Some(warning) = undeclared_privilege_warning(file, capability_lists, &ci.docker_args)
        {
            eprintln!("{warning}");
        }
        return Ok(());
    }
    let at = |why: String| format!("{file} {why}");
    declared_backend(&ci.sandbox, &ci.require).map_err(at)?;
    for caps in capability_lists {
        refuse_nested(caps).map_err(at)?;
    }
    refuse_privileged_args(&ci.docker_args).map_err(at)?;
    let image = if ci.image.is_empty() {
        sandbox_image
    } else {
        &ci.image
    };
    if !image.starts_with("dockerfile:") {
        refuse_unpinned_image(image, |_| None).map_err(at)?;
    }
    Ok(())
}

/// The load-time warning for a project that asks for privilege without
/// declaring `ci.sandbox`/`ci.require`: the refusal applies only to a
/// declared project, so the request still runs, loudly. It states that rule
/// as it stands and names no future trigger, since a named feature outlives
/// its merge (`ci-sandbox-warning-trigger-current`). `None` when nothing
/// privileged is asked.
pub fn undeclared_privilege_warning<'a>(
    file: &str,
    capability_lists: impl IntoIterator<Item = &'a [String]>,
    docker_args: &[String],
) -> Option<String> {
    let why = capability_lists
        .into_iter()
        .find_map(|caps| refuse_nested(caps).err())
        .or_else(|| refuse_privileged_args(docker_args).err())?;
    Some(format!(
        "warning: {file} asks for CI privilege without declaring ci.sandbox, which blueprint \
         ARCH-P-006 forbids: {why} It still runs because this refusal applies only to a \
         project that declares ci.sandbox or ci.require. Declare `ci.sandbox: [docker]` and \
         drop the privilege to clear this warning."
    ))
}

/// Whether `reference` names an image by content: `name@sha256:<64 hex>`.
pub fn is_digest_pinned(reference: &str) -> bool {
    match reference.rsplit_once("@sha256:") {
        Some((name, hex)) => {
            !name.is_empty() && hex.len() == 64 && hex.chars().all(|c| c.is_ascii_hexdigit())
        }
        None => false,
    }
}

fn unpinned(what: &str) -> String {
    format!(
        "CI sandbox refuses the image '{what}': a project that declares ci.sandbox pins its CI \
         image by digest (name@sha256:<digest>), so the image a verdict names cannot move under \
         it ({DESIGN_DOC})."
    )
}

/// Refuse a declared project's CI image unless it is pinned by digest.
///
/// A registry reference must carry `@sha256:`. A `dockerfile:<path>[:ctx]`
/// spec is built from committed source, so its own bytes are pinned by the
/// commit; every base image its `FROM` lines pull must then be pinned by
/// digest too. `read_dockerfile` returns the Dockerfile's text for a path.
/// An empty spec is left to the "no CI image configured" refusal.
pub fn refuse_unpinned_image(
    spec: &str,
    read_dockerfile: impl Fn(&str) -> Option<String>,
) -> Result<(), String> {
    if spec.is_empty() {
        return Ok(());
    }
    let Some(rest) = spec.strip_prefix("dockerfile:") else {
        return if is_digest_pinned(spec) {
            Ok(())
        } else {
            Err(unpinned(spec))
        };
    };
    let path = rest.split_once(':').map(|(p, _)| p).unwrap_or(rest);
    let text = read_dockerfile(path)
        .ok_or_else(|| format!("CI sandbox cannot read the Dockerfile {path} to check its pins"))?;
    let mut stages: Vec<String> = Vec::new();
    for line in text.lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        if !words
            .first()
            .is_some_and(|w| w.eq_ignore_ascii_case("FROM"))
        {
            continue;
        }
        let image = words
            .iter()
            .skip(1)
            .find(|w| !w.starts_with("--"))
            .copied()
            .unwrap_or("");
        let is_stage = stages.iter().any(|s| *s == image.to_ascii_lowercase());
        if !(image == "scratch" || is_stage || is_digest_pinned(image)) {
            return Err(format!("{} (FROM in {path})", unpinned(image)));
        }
        if let Some(pos) = words.iter().position(|w| w.eq_ignore_ascii_case("AS")) {
            if let Some(alias) = words.get(pos + 1) {
                stages.push(alias.to_ascii_lowercase());
            }
        }
    }
    Ok(())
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

    const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn a_registry_image_must_be_pinned_by_digest() {
        let pinned = format!("alpine@sha256:{DIGEST}");
        assert!(refuse_unpinned_image(&pinned, |_| None).is_ok());
        for bad in [
            "alpine:3",
            "alpine",
            "ghcr.io/x/ci:latest",
            "alpine@sha256:abc",
        ] {
            let err = refuse_unpinned_image(bad, |_| None).expect_err(bad);
            assert!(err.contains("pins its CI image by digest"), "{bad}: {err}");
        }
    }

    #[test]
    fn a_dockerfile_image_needs_every_base_pinned_by_digest() {
        let good = format!(
            "FROM rust@sha256:{DIGEST} AS build\nRUN true\nFROM build\nFROM scratch\n\
             FROM --platform=linux/amd64 debian@sha256:{DIGEST}\n"
        );
        let read = |text: String| move |p: &str| (p == "ci/Dockerfile").then(|| text.clone());
        assert!(refuse_unpinned_image("dockerfile:ci/Dockerfile:.", read(good)).is_ok());
        let bad = format!("FROM rust@sha256:{DIGEST} AS build\nFROM debian:13\n");
        let err = refuse_unpinned_image("dockerfile:ci/Dockerfile:.", read(bad)).unwrap_err();
        assert!(
            err.contains("debian:13") && err.contains("ci/Dockerfile"),
            "{err}"
        );
        assert!(refuse_unpinned_image("dockerfile:ci/Dockerfile", |_| None).is_err());
    }

    #[test]
    fn the_undeclared_warning_states_the_current_rule_not_a_trigger() {
        let w = undeclared_privilege_warning(
            ".forgectl.yaml",
            [s(&["network", "nested_containers"]).as_slice()],
            &[],
        )
        .expect("nested_containers warns");
        assert!(w.contains("ARCH-P-006"), "{w}");
        assert!(
            w.contains("applies only to a project that declares ci.sandbox or ci.require"),
            "{w}"
        );
        assert!(!w.contains("feature "), "no future trigger is named: {w}");
        assert!(!w.contains("lands"), "no future trigger is named: {w}");
        assert!(!w.contains("202"), "no date is set, so none is named: {w}");
        assert!(undeclared_privilege_warning(
            "f",
            [s(&["network"]).as_slice()],
            &s(&["--cap-add=NET_ADMIN"])
        )
        .is_some_and(|w| w.contains("--cap-add")));
        assert!(
            undeclared_privilege_warning("f", [s(&["network"]).as_slice()], &s(&["--cpus=4"]))
                .is_none()
        );
    }
}
