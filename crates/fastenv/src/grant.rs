// grant.rs — the fastenv host grant: the probe and the refusals by name.
//
// Canonical docs:
//   - crates/fastenv/docs/redesign-architecture.md section 3 ("What fastenv
//     does on a host without the grant") and section 4 ("What both is an
//     error means")
//   - crates/fastenv/docs/prd.md N-6 (no weaker tier)
//
// `fastenv probe`, `fastenv doctor`, and every `fastenv exec` run the same
// probe before they create anything. The probe installs the Landlock ruleset
// and the seccomp filter a job gets, then checks the grant: a user namespace
// whose uid_map can be written and a mount namespace inside it.
//
// When fastenv-ns is installed at GRANT_PATH, the probe runs inside it, the
// one binary the grant covers. When it is not, fastenv checks the layers
// itself and refuses at the launcher lookup. It never makes a user or mount
// namespace itself, not even in a forked child: only fastenv-ns may (prd.md
// RL-2). There is no weaker mode and no fallback to crun, docker, or the host.

use std::fmt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::Command;

use crate::ns::{self, errno_name, Failure};

/// Where the operator installs fastenv-ns. Root-owned, not setuid. The
/// AppArmor profile of the grant names this exact path.
pub const GRANT_PATH: &str = "/usr/local/libexec/fastenv/fastenv-ns";

/// The one isolation tier fastenv has (OD-5). Run records name it (RL-10).
pub const TIER: &str = "grant";

/// The backend name fastenv answers to in a job request (section 4).
pub const BACKEND: &str = "fastenv";

/// Exit code for a missing grant, distinct from 1 for any other error.
pub const EXIT_GRANT_MISSING: i32 = 3;

/// A refusal before any namespace exists. Each one has an exact text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The grant check failed at `step` with `errno`.
    GrantMissing { step: &'static str, errno: String },
    /// A hygiene layer the job contract claims cannot be installed.
    LayerUnavailable { step: &'static str, errno: String },
    /// The job request selects a backend other than fastenv.
    WrongBackend { backend: String },
    /// A job option asks for something the grant tier does not provide.
    Unsupported { what: String },
}

impl Refusal {
    pub fn from_failure((step, e): Failure) -> Refusal {
        let errno = errno_name(e);
        if step.is_layer() {
            Refusal::LayerUnavailable {
                step: step.name(),
                errno,
            }
        } else {
            Refusal::GrantMissing {
                step: step.name(),
                errno,
            }
        }
    }

    /// The process exit code for this refusal.
    pub fn exit_code(&self) -> i32 {
        match self {
            Refusal::GrantMissing { .. } => EXIT_GRANT_MISSING,
            _ => 1,
        }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::GrantMissing { step, errno } => write!(
                f,
                "fastenv: refused: the fastenv host grant is missing on this host\n\
                 ({step}: {errno}). fastenv needs a one-time operator step:\n\
                 install fastenv-ns at {GRANT_PATH} and an\n\
                 AppArmor profile that allows it userns (crates/fastenv/docs/redesign-architecture.md,\n\
                 section 3). fastenv does not run jobs in a weaker mode."
            ),
            Refusal::LayerUnavailable { step, errno } => write!(
                f,
                "fastenv: refused: a layer the job contract claims cannot be installed\n\
                 on this host ({step}: {errno}). fastenv does not run jobs in a weaker mode."
            ),
            Refusal::WrongBackend { backend } => write!(
                f,
                "fastenv: refused: this job selects backend '{backend}' (ci.require or\n\
                 ci.sandbox[0] in .forgectl.yaml), not 'fastenv'. A project uses exactly\n\
                 one CI backend."
            ),
            Refusal::Unsupported { what } => write!(
                f,
                "fastenv: refused: {what}. fastenv does not run jobs in a weaker mode."
            ),
        }
    }
}

impl std::error::Error for Refusal {}

/// Refuse a job request whose committed selection is not fastenv.
pub fn check_backend(backend: &str) -> Result<(), Refusal> {
    if backend == BACKEND {
        Ok(())
    } else {
        Err(Refusal::WrongBackend {
            backend: backend.to_owned(),
        })
    }
}

/// Whether the installed launcher can carry the grant: a regular file owned
/// by root, writable by no one else, and not setuid or setgid.
fn launcher_is_sound(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    let mode = meta.permissions().mode();
    meta.is_file() && meta.uid() == 0 && mode & 0o022 == 0 && mode & 0o6000 == 0
}

/// Run the probe. `Ok(())` means a job can run with every layer.
pub fn probe() -> Result<(), Refusal> {
    probe_with(Path::new(GRANT_PATH))
}

fn probe_with(launcher: &Path) -> Result<(), Refusal> {
    if !launcher.exists() {
        // No launcher: the layers are still checked here, so a host without
        // Landlock or seccomp is named as such (defeat run 9). The grant
        // check is not: it needs a user namespace, which only fastenv-ns
        // may make (prd.md RL-2).
        ns::layer_check().map_err(Refusal::from_failure)?;
        return Err(Refusal::GrantMissing {
            step: "fastenv-ns lookup",
            errno: errno_name(libc::ENOENT),
        });
    }
    if !launcher_is_sound(launcher) {
        return Err(Refusal::GrantMissing {
            step: "fastenv-ns ownership",
            errno: errno_name(libc::EPERM),
        });
    }
    let out = Command::new(launcher)
        .arg("probe")
        .env_clear()
        .output()
        .map_err(|e| Refusal::GrantMissing {
            step: "fastenv-ns exec",
            errno: errno_name(e.raw_os_error().unwrap_or(libc::EIO)),
        })?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    match ns::parse_probe_line(&stdout) {
        Some(r) => r.map_err(Refusal::from_failure),
        None => Err(Refusal::GrantMissing {
            step: "fastenv-ns probe",
            errno: errno_name(libc::EIO),
        }),
    }
}

/// `fastenv probe`: print the result and return the exit code.
pub fn run_probe_command() -> i32 {
    match probe() {
        Ok(()) => {
            println!(
                "fastenv: the fastenv host grant is present; tier {TIER}, launcher {GRANT_PATH}"
            );
            0
        }
        Err(r) => {
            eprintln!("{r}");
            r.exit_code()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ns::Step;

    /// The exact text of redesign-architecture.md section 3, with the errno
    /// this host's probe sees.
    const SECTION_3: &str = "fastenv: refused: the fastenv host grant is missing on this host
(fastenv-ns lookup: ENOENT). fastenv needs a one-time operator step:
install fastenv-ns at /usr/local/libexec/fastenv/fastenv-ns and an
AppArmor profile that allows it userns (crates/fastenv/docs/redesign-architecture.md,
section 3). fastenv does not run jobs in a weaker mode.";

    const SECTION_4: &str = "fastenv: refused: this job selects backend 'docker' (ci.require or
ci.sandbox[0] in .forgectl.yaml), not 'fastenv'. A project uses exactly
one CI backend.";

    #[test]
    fn the_grant_refusal_is_the_section_3_text() {
        let r = Refusal::GrantMissing {
            step: "fastenv-ns lookup",
            errno: errno_name(libc::ENOENT),
        };
        assert_eq!(r.to_string(), SECTION_3);
        assert_eq!(r.exit_code(), 3);
        // With fastenv-ns installed and no AppArmor profile, H-2 names the
        // uid_map write instead.
        let h2 = Refusal::from_failure((Step::UidMapWrite, libc::EPERM)).to_string();
        assert_eq!(
            h2,
            SECTION_3.replace("fastenv-ns lookup: ENOENT", "uid_map write: EPERM")
        );
    }

    /// No launcher: the refusal names the lookup, and fastenv makes no
    /// namespace on the way. The guardrail run of this suite
    /// (src/rootless_guardrail.rs) fails if any descendant tries.
    #[test]
    fn without_a_launcher_the_probe_refuses_at_the_lookup() {
        let dir = tempfile::tempdir().unwrap();
        let r = probe_with(&dir.path().join("fastenv-ns")).unwrap_err();
        match r {
            Refusal::GrantMissing { step, errno } => {
                assert_eq!((step, errno.as_str()), ("fastenv-ns lookup", "ENOENT"))
            }
            // A host without Landlock or seccomp names that layer first.
            Refusal::LayerUnavailable { .. } => {}
            other => panic!("unexpected refusal: {other}"),
        }
    }

    #[test]
    fn the_section_3_text_is_the_one_the_design_commits() {
        let design = include_str!("../docs/redesign-architecture.md");
        assert!(design.contains(&format!("```text\n{SECTION_3}\n```")));
        assert!(design.contains(&format!("```text\n{SECTION_4}\n```")));
    }

    #[test]
    fn a_docker_job_request_is_refused_with_the_section_4_text() {
        let r = check_backend("docker").unwrap_err();
        assert_eq!(r.to_string(), SECTION_4);
        assert!(check_backend("fastenv").is_ok());
    }

    #[test]
    fn a_layer_failure_is_named_and_is_not_a_grant_refusal() {
        let r = Refusal::from_failure((Step::LandlockAbi, libc::ENOSYS));
        assert_eq!(
            r,
            Refusal::LayerUnavailable {
                step: "landlock abi",
                errno: "ENOSYS".into()
            }
        );
        assert!(r.to_string().contains("(landlock abi: ENOSYS)"));
        assert!(r.to_string().contains("does not run jobs in a weaker mode"));
        assert_eq!(r.exit_code(), 1);
    }

    #[test]
    fn a_launcher_the_user_owns_does_not_carry_the_grant() {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("fastenv-ns");
        std::fs::write(&fake, b"#!/bin/sh\necho ok\n").unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Owned by the test user, not root: refused before it is run, so its
        // canned "ok" is never read.
        if unsafe { libc::getuid() } != 0 {
            let r = probe_with(&fake).unwrap_err();
            assert_eq!(
                r,
                Refusal::GrantMissing {
                    step: "fastenv-ns ownership",
                    errno: "EPERM".into()
                }
            );
        }
    }
}
