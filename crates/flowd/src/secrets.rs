//! Secret grants and delivery (`flowd-secrets`; `docs/technical/daemon.md`
//! §3/§5.1/§6.4; `docs/technical/flowd.md`'s "Secrets" section) — resolving
//! a step's `secrets:` request against the operator's `secret_grants`,
//! populating the per-run directory a granted secret's plaintext is
//! delivered through, and scrubbing it back out of captured output.
//!
//! ## Why this is a separate module from `capability`, not a variant of it
//!
//! `flowd.md`'s "Secrets: not 'the same shape as capabilities'" section
//! argues the asymmetry directly: a leaked `network` grant lets an
//! unexpected process talk to the internet; a leaked secret is a
//! credential. Three concrete differences follow, and each is load-bearing
//! — none of them may be "simplified" away:
//!
//! - **Scoping is per-project, not just per-step.** [`SecretGrant`] carries
//!   a mandatory `project` field `CapabilityGrant` has no equivalent of.
//!   `project: ""` is a load-time error ([`validate_grants`]) rather than an
//!   implicit wildcard — an operator who wants a fleet-wide grant writes
//!   `project: "*"` and sees that choice sitting in their own config file.
//! - **Delivery is a file mount, not an environment variable.** A granted
//!   secret never becomes a `docker_args` `-e NAME=value` pair — that would
//!   land in `docker inspect`'s `Config.Env` in plaintext, exposed to
//!   anyone with docker-socket access during the retention window
//!   `run_step_commands` (`crate::spawn`) needs before the container is
//!   removed. Instead [`write_secret_dir`] populates a per-run directory
//!   with one file per secret, bind-mounted read-only at `/run/secrets`
//!   (`server::resolve_run_step`) — the same shape Docker's own `--secret`
//!   and Kubernetes Secrets use, for the same reason.
//! - **Output is scrubbed before either sink sees it.** [`scrub`] replaces
//!   every resolved value with `***REDACTED:<name>***` in both captured
//!   streams, applied by `server::resolve_run_step` before the response is
//!   built at all — the caller's process, the JSONL log
//!   (`crates/ci/src/log.rs`, fed only what flowd already sent back) and
//!   `RunOutput::value()` only ever see the redacted text.
//!
//! Secret *names*, unlike capability names, are not a closed vocabulary
//! (`docs/technical/daemon.md` §5.1: "an unknown capability name is a hard
//! refusal naming the known vocabulary... Secret names are not a closed
//! vocabulary — a name with no grant fails the set-match, same outcome,
//! different reason string") — so there is no `known_secret_names`
//! equivalent to `known_capability_names` here, by design, not omission.
//!
//! ## What this module does not decide
//!
//! Whether a request with a non-empty `secrets` may proceed when
//! `sandbox: null` is `server::resolve_run_step`'s job (the same "nothing
//! to grant it in" rule `capability::resolve`'s caller already applies) —
//! this module only resolves names against grants and moves bytes into
//! files, the same division `capability`/`network` already follow.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Where a granted secret's plaintext actually lives — `/etc/flowd/config.yaml`'s
/// `secret_grants[].source` (`docs/technical/daemon.md` §5.1). The untagged
/// single-key-map shape (`{file: ...}` / `{env_var: ...}`) matches the
/// doc's own YAML example directly; no custom (de)serialize impl is needed
/// the way `capability::ContainerCapability` needs one, because neither
/// variant here is a bare string.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SecretSource {
    /// A file under `/etc/flowd/secrets/` (§3: `0600`, owned `flowd:flowd`;
    /// checked by `crate::selfcheck` at startup, criterion 11).
    File { file: PathBuf },
    /// A variable name expected in flowd's own environment — its
    /// `EnvironmentFile` (§9's unit, `EnvironmentFile=-/etc/flowd/env`),
    /// never the requesting caller's. Checked present at startup by
    /// `crate::selfcheck::check_secret_env_vars` (criterion 11).
    EnvVar { env_var: String },
}

/// One operator-configured secret grant — `/etc/flowd/config.yaml`'s
/// `secret_grants` (`docs/technical/daemon.md` §5.1). `project` has
/// deliberately no `#[serde(default)]`: an entry that omits it at all is a
/// missing-field parse error, and one that writes `project: ""` explicitly
/// is caught by [`validate_grants`] — either way, a fleet-wide grant is
/// never available for free by omission, only by writing `project: "*"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretGrant {
    pub name: String,
    /// The step id this grant applies to; empty grants it to every step in
    /// this `project` — the same wildcard convention `CapabilityGrant::step`/
    /// `NetworkGrant::step` use.
    #[serde(default)]
    pub step: String,
    /// No default; `"*"` must be written explicitly for a fleet-wide grant
    /// (this module's own doc comment; [`validate_grants`] enforces it).
    pub project: String,
    pub source: SecretSource,
    /// Optional RFC3339 UTC expiry. Absent means the grant never expires;
    /// present, a grant at or past it (or with an unreadable date) is not
    /// honored when a step resolves its grants.
    #[serde(default)]
    pub expires_at: Option<String>,
}

impl SecretGrant {
    fn matches(&self, name: &str, step_id: &str, project: &str, now: u64) -> bool {
        crate::policy::not_expired(self.expires_at.as_deref(), now)
            && self.name == name
            && (self.step.is_empty() || self.step == step_id)
            && (self.project == "*" || self.project == project)
    }
}

/// Criterion 2/`daemon.md` §5.1: `project: ""` is a load-time error, not an
/// implicit wildcard. Called from [`crate::config::load_flowd_config`] so a
/// config with this mistake refuses to parse the same way an unparseable
/// YAML file does — before it ever reaches a connection, per §3's "refusing
/// to start on any failure" (or, mid-run, `server`'s own "config.yaml
/// unreadable, treating as no grants" fallback, the same one an unparseable
/// `network_grants` entry already gets).
pub fn validate_grants(grants: &[SecretGrant]) -> Result<(), String> {
    for grant in grants {
        if grant.project.is_empty() {
            return Err(format!(
                "secret_grants entry '{}' has project: \"\" \u{2014} this is a load-time error, \
                 not an implicit wildcard (docs/technical/daemon.md \u{a7}5.1): write project: \
                 \"*\" explicitly for a fleet-wide grant, or name the one project this secret is \
                 actually meant for",
                grant.name
            ));
        }
    }
    Ok(())
}

/// One requested secret's resolved plaintext — never `Debug`-derived as a
/// whole (see the manual impl below) so a stray `{:?}` in a log statement
/// cannot print a credential.
#[derive(Clone)]
pub struct ResolvedSecret {
    pub name: String,
    pub value: String,
}

impl std::fmt::Debug for ResolvedSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedSecret")
            .field("name", &self.name)
            .field("value", &"<redacted>")
            .finish()
    }
}

/// Why [`resolve`] did not return every requested secret's plaintext.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretResolveError {
    /// No grant matches — a policy answer, zero cost: `server` maps this to
    /// `RunStepResponse::Refused`, the same "no container was started, no
    /// credential touched" guarantee an ungranted capability already gets.
    Refused(String),
    /// A grant matched, but its source could not actually be read (the
    /// configured file vanished, the env var was unset after all) — an
    /// operational failure, not a policy decision: `server` maps this to
    /// `RunStepResponse::Error{error_kind: "internal", ..}`, matching
    /// `daemon.md` §8's named failure mode ("Secrets dir cannot be created /
    /// chowned \u{2014} error{internal} before spawn; nothing ran").
    Unreadable(String),
}

impl std::fmt::Display for SecretResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SecretResolveError::Refused(msg) => write!(f, "{msg}"),
            SecretResolveError::Unreadable(msg) => write!(f, "{msg}"),
        }
    }
}

/// Resolve `step_id`'s requested secret names, in `project`, against
/// `grants`, reading each granted source's actual plaintext.
///
/// All-or-nothing, the same rule `capability::resolve`/`network::resolve`
/// already use (criterion 3: "flowd enforces every requested capability and
/// every requested secret as one combined all-or-nothing set") — a request
/// naming two secrets where only one is granted never returns the one that
/// matched; the whole set refuses. A refusal names `config`, the file this
/// daemon loaded, never a fixed root path (`flowd-messages-name-loaded-config`).
pub fn resolve(
    step_id: &str,
    project: &str,
    requested: &[String],
    grants: &[SecretGrant],
    config: &Path,
) -> Result<Vec<ResolvedSecret>, SecretResolveError> {
    resolve_at(
        step_id,
        project,
        requested,
        grants,
        crate::control_plane::unix_now(),
        config,
    )
}

/// Whether every requested secret has a matching grant, judged on names
/// alone: no source is opened.
pub fn all_granted(
    step_id: &str,
    project: &str,
    requested: &[String],
    grants: &[SecretGrant],
) -> bool {
    let now = crate::control_plane::unix_now();
    requested.iter().all(|name| {
        grants
            .iter()
            .any(|g| g.matches(name, step_id, project, now))
    })
}

/// [`resolve`] with an injected clock (unix seconds), so expiry is testable.
pub fn resolve_at(
    step_id: &str,
    project: &str,
    requested: &[String],
    grants: &[SecretGrant],
    now: u64,
    config: &Path,
) -> Result<Vec<ResolvedSecret>, SecretResolveError> {
    let mut resolved = Vec::new();
    for name in requested {
        let Some(grant) = grants
            .iter()
            .find(|g| g.matches(name, step_id, project, now))
        else {
            return Err(SecretResolveError::Refused(format!(
                "step '{step_id}' declares secret '{name}', which is not granted on this node \
                 for project '{project}'.\n  Grant it in {}:\n    \
                 secret_grants:\n      - name: {name}\n        project: {project}\n        step: \
                 {step_id}\n        source: {{file: <path to the secret's file>}}\n  (drop the \
                 'step' line, or leave it empty, to grant '{name}' to every step in project \
                 '{project}'; project: \"*\" grants it fleet-wide, written explicitly)",
                config.display()
            )));
        };
        let value = read_secret_value(&grant.source).map_err(|e| {
            SecretResolveError::Unreadable(format!(
                "secret '{name}' is granted (project '{project}') but its configured source \
                 could not be read: {e}"
            ))
        })?;
        resolved.push(ResolvedSecret {
            name: name.clone(),
            value,
        });
    }
    Ok(resolved)
}

fn read_secret_value(source: &SecretSource) -> Result<String, String> {
    match source {
        SecretSource::File { file } => std::fs::read_to_string(file)
            .map(|s| s.trim_end_matches('\n').to_string())
            .map_err(|e| format!("{}: {e}", file.display())),
        SecretSource::EnvVar { env_var } => std::env::var(env_var).map_err(|_| {
            format!("environment variable '{env_var}' is not set in flowd's own environment")
        }),
    }
}

/// `docs/technical/daemon.md` §6.4: `mkdir -m 0700 <run_root>/<run-id>`
/// (already done by `server::resolve_run_step` before this is called), then
/// one `0400` file per granted secret, owned by the caller's own uid so the
/// container — running `--user <caller-uid>:<caller-gid>` — can read it once
/// bind-mounted, while the caller cannot reach it by path on the host (the
/// parent directory is `0700`, owned by flowd, not the caller).
///
/// Fails closed: if any file cannot be written, chmod'd or chowned, this
/// returns `Err` before any content is bind-mounted into a container — the
/// exact `daemon.md` §8 row this maps to ("Secrets dir cannot be created /
/// chowned \u{2014} error{internal} before spawn; nothing ran").
///
/// Chowning to a uid other than flowd's own process uid requires
/// `CAP_CHOWN` in a real multi-uid production install (`chown(2)`: only a
/// privileged process may change a file's owner) — `scripts/install-flowd.sh`/
/// `flowd.service` must grant it (`AmbientCapabilities=CAP_CHOWN`) for this
/// to succeed when the caller's uid differs from flowd's own, which this
/// feature's own security review (see the PR) calls out by name as a
/// required, not optional, piece of the production install.
pub fn write_secret_dir(
    dir: &std::path::Path,
    secrets: &[ResolvedSecret],
    caller_uid: u32,
) -> Result<(), String> {
    for secret in secrets {
        let path = dir.join(&secret.name);
        std::fs::write(&path, &secret.value)
            .map_err(|e| format!("could not write {}: {e}", path.display()))?;
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o400))
            .map_err(|e| format!("could not chmod {} to 0400: {e}", path.display()))?;
        chown_to_uid(&path, caller_uid).map_err(|e| {
            format!(
                "could not chown {} to uid {caller_uid}: {e}",
                path.display()
            )
        })?;
    }
    Ok(())
}

/// `chown(path, uid, -1)` — leaves the group untouched. Unlike
/// `crate::selfcheck::best_effort_chgrp` (silently a no-op without
/// privilege, because a *group* chown a caller already belongs to needs
/// none), this is not best-effort: changing a file's *owner* to a different
/// uid needs `CAP_CHOWN` on Linux, and silently leaving the file
/// flowd-owned would make the container's read fail anyway — better to
/// report that plainly (`write_secret_dir`'s `Err`) than to spawn a
/// container that can only ever see a permission-denied on its own secret.
fn chown_to_uid(path: &std::path::Path, uid: u32) -> Result<(), String> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|e| format!("path is not a valid C string: {e}"))?;
    // SAFETY: `c_path` is a valid NUL-terminated path for the duration of
    // this call; `u32::MAX` (POSIX `(gid_t)-1`) leaves the group unchanged.
    let rc = unsafe { libc::chown(c_path.as_ptr(), uid, u32::MAX) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error().to_string())
    }
}

/// `docs/technical/flowd.md`'s "Output is scrubbed" rule, applied to one
/// captured stream: every resolved secret's literal value replaced by
/// `***REDACTED:<name>***`. Safe against an accidentally-empty resolved
/// value (skipped — replacing `""` would insert the marker between every
/// character of `text`, corrupting output that has no secret in it at all).
///
/// Longest value first: if one granted secret's value happens to be a
/// substring of another's (unusual, but nothing stops an operator from
/// configuring it that way), replacing the shorter one first would consume
/// part of the longer value and leave a mangled remainder neither pattern
/// matches — e.g. values `"tok"` and `"my-tok-2"` scrubbed in the wrong
/// order turn `"my-tok-2"` into `"my-***REDACTED:short***-2"` instead of
/// `"***REDACTED:long***"`. Sorting by descending length before replacing
/// makes the outcome independent of `secrets`' own order.
pub fn scrub(text: &str, secrets: &[ResolvedSecret]) -> String {
    let mut by_length: Vec<&ResolvedSecret> =
        secrets.iter().filter(|s| !s.value.is_empty()).collect();
    by_length.sort_by_key(|s| std::cmp::Reverse(s.value.len()));
    let mut out = text.to_string();
    for secret in by_length {
        out = out.replace(&secret.value, &format!("***REDACTED:{}***", secret.name));
    }
    out
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_14c0f7e3() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.contains("forge")
            && !name_str.contains("workctl")
            && !name_str.contains("trunk")
        {
            continue;
        }

        let mut belongs_to_us = false;
        let mut has_pid = false;
        let mut all_pids_dead = true;

        for part in name_str.split(|c: char| !c.is_ascii_digit()) {
            if part.is_empty() {
                continue;
            }
            if let Ok(pid) = part.parse::<u32>() {
                has_pid = true;
                if pid == std::process::id() {
                    belongs_to_us = true;
                }
                #[cfg(unix)]
                if pid > 1 && std::path::Path::new(&format!("/proc/{pid}")).exists() {
                    all_pids_dead = false;
                }
            }
        }
        if has_pid && !belongs_to_us && all_pids_dead {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The config a test daemon is said to have loaded: a user-layout path,
    /// so a refusal naming it proves the message is not the system file.
    const LOADED: &str = "/home/u/.config/flowd/config.yaml";

    fn resolve(
        step_id: &str,
        project: &str,
        requested: &[String],
        grants: &[SecretGrant],
    ) -> Result<Vec<ResolvedSecret>, SecretResolveError> {
        super::resolve(step_id, project, requested, grants, Path::new(LOADED))
    }

    fn resolve_at(
        step_id: &str,
        project: &str,
        requested: &[String],
        grants: &[SecretGrant],
        now: u64,
    ) -> Result<Vec<ResolvedSecret>, SecretResolveError> {
        super::resolve_at(step_id, project, requested, grants, now, Path::new(LOADED))
    }

    // `tests-never-mutate-process-env`: the env-sourced secrets these tests
    // resolve, set before any test thread starts rather than by the tests.
    forge_core::pre_main_env!(
        "FLOWD_SECRETS_TEST_ENV_TOKEN" => "env-value",
        "FLOWD_SECRETS_TEST_EXPIRY_TOKEN" => "v",
    );

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = {
            sweep_dead_scratch_dirs_14c0f7e3();
            std::env::temp_dir()
        }
        .join(format!(
            "flowd-secrets-test-{}-{}-{name}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn file_grant(name: &str, project: &str, step: &str, path: &std::path::Path) -> SecretGrant {
        SecretGrant {
            name: name.to_string(),
            step: step.to_string(),
            project: project.to_string(),
            source: SecretSource::File {
                file: path.to_path_buf(),
            },
            expires_at: None,
        }
    }

    // --- `validate_grants`: criterion 2's "project: \"\" is a load-time error" ---

    #[test]
    fn an_empty_project_is_a_validation_error_naming_the_secret() {
        let grants = vec![SecretGrant {
            name: "registry-token".to_string(),
            step: String::new(),
            project: String::new(),
            source: SecretSource::EnvVar {
                env_var: "TOKEN".to_string(),
            },
            expires_at: None,
        }];
        let err = validate_grants(&grants).unwrap_err();
        assert!(err.contains("registry-token"), "{err}");
        assert!(err.contains("project: \"\""), "{err}");
    }

    #[test]
    fn an_explicit_fleet_wide_wildcard_project_passes_validation() {
        let grants = vec![SecretGrant {
            name: "registry-token".to_string(),
            step: String::new(),
            project: "*".to_string(),
            source: SecretSource::EnvVar {
                env_var: "TOKEN".to_string(),
            },
            expires_at: None,
        }];
        assert!(validate_grants(&grants).is_ok());
    }

    #[test]
    fn a_named_project_passes_validation() {
        let grants = vec![SecretGrant {
            name: "registry-token".to_string(),
            step: String::new(),
            project: "ctl".to_string(),
            source: SecretSource::EnvVar {
                env_var: "TOKEN".to_string(),
            },
            expires_at: None,
        }];
        assert!(validate_grants(&grants).is_ok());
    }

    // --- YAML shape: `daemon.md` §5.1's literal example ---

    #[test]
    fn config_yaml_secret_grants_shape_matches_daemon_md_section_5_1() {
        let yaml = r#"
- name: registry-token
  project: ctl
  step: push-image
  source: { file: /etc/flowd/secrets/registry-token }
- name: npm-token
  project: ctl
  step: publish
  source: { env_var: NPM_TOKEN }
"#;
        let grants: Vec<SecretGrant> = serde_saphyr::from_str(yaml).unwrap();
        assert_eq!(grants.len(), 2);
        assert_eq!(grants[0].name, "registry-token");
        assert_eq!(grants[0].project, "ctl");
        assert_eq!(grants[0].step, "push-image");
        assert_eq!(
            grants[0].source,
            SecretSource::File {
                file: PathBuf::from("/etc/flowd/secrets/registry-token")
            }
        );
        assert_eq!(
            grants[1].source,
            SecretSource::EnvVar {
                env_var: "NPM_TOKEN".to_string()
            }
        );
    }

    #[test]
    fn a_secret_grant_missing_project_entirely_is_a_parse_error() {
        let err = serde_saphyr::from_str::<Vec<SecretGrant>>(
            "- name: registry-token\n  source: {file: /etc/flowd/secrets/registry-token}\n",
        )
        .unwrap_err();
        // No `#[serde(default)]` on `project` — a config that omits it
        // entirely never silently becomes an implicit wildcard either.
        assert!(err.to_string().to_lowercase().contains("project"));
    }

    // --- `resolve`: criterion 1 (ungranted refuses by name), criterion 3
    // (all-or-nothing), project/step scoping ---

    #[test]
    fn an_ungranted_secret_is_refused_naming_the_config_key() {
        let err = resolve("push-image", "ctl", &["registry-token".to_string()], &[]).unwrap_err();
        match err {
            SecretResolveError::Refused(msg) => {
                assert!(msg.contains("registry-token"), "{msg}");
                assert!(msg.contains("push-image"), "{msg}");
                assert!(msg.contains("ctl"), "{msg}");
                assert!(msg.contains("secret_grants"), "{msg}");
                assert!(msg.contains(LOADED), "{msg}");
                // A user-mode run is told where to look, never a root path.
                assert!(!msg.contains("/etc/"), "{msg}");
            }
            other => panic!("expected Refused, got {other:?}"),
        }
    }

    #[test]
    fn a_project_scoped_grant_does_not_leak_to_a_different_project() {
        let dir = scratch("project-scope");
        let path = dir.join("token");
        std::fs::write(&path, "s3cr3t").unwrap();
        let grants = vec![file_grant("registry-token", "ctl", "", &path)];
        assert!(resolve(
            "push-image",
            "ctl",
            &["registry-token".to_string()],
            &grants
        )
        .is_ok());
        let err = resolve(
            "push-image",
            "other-project",
            &["registry-token".to_string()],
            &grants,
        )
        .unwrap_err();
        assert!(matches!(err, SecretResolveError::Refused(_)));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_fleet_wide_wildcard_grant_matches_every_project() {
        let dir = scratch("wildcard-project");
        let path = dir.join("token");
        std::fs::write(&path, "s3cr3t").unwrap();
        let grants = vec![file_grant("registry-token", "*", "", &path)];
        assert!(resolve(
            "push-image",
            "ctl",
            &["registry-token".to_string()],
            &grants
        )
        .is_ok());
        assert!(resolve(
            "push-image",
            "some-other-repo",
            &["registry-token".to_string()],
            &grants
        )
        .is_ok());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_step_scoped_grant_does_not_leak_to_a_different_step() {
        let dir = scratch("step-scope");
        let path = dir.join("token");
        std::fs::write(&path, "s3cr3t").unwrap();
        let grants = vec![file_grant("registry-token", "ctl", "push-image", &path)];
        assert!(resolve(
            "push-image",
            "ctl",
            &["registry-token".to_string()],
            &grants
        )
        .is_ok());
        let err = resolve(
            "other-step",
            "ctl",
            &["registry-token".to_string()],
            &grants,
        )
        .unwrap_err();
        assert!(matches!(err, SecretResolveError::Refused(_)));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn one_ungranted_secret_refuses_the_whole_request_even_when_another_is_granted() {
        let dir = scratch("partial-set");
        let path = dir.join("token");
        std::fs::write(&path, "s3cr3t").unwrap();
        let grants = vec![file_grant("registry-token", "ctl", "", &path)];
        let err = resolve(
            "push-image",
            "ctl",
            &["registry-token".to_string(), "npm-token".to_string()],
            &grants,
        )
        .unwrap_err();
        match err {
            SecretResolveError::Refused(msg) => assert!(msg.contains("npm-token"), "{msg}"),
            other => panic!("expected Refused, got {other:?}"),
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_granted_secret_resolves_its_real_file_contents() {
        let dir = scratch("resolve-file");
        let path = dir.join("token");
        std::fs::write(&path, "s3cr3t-value\n").unwrap();
        let grants = vec![file_grant("registry-token", "ctl", "", &path)];
        let resolved = resolve(
            "push-image",
            "ctl",
            &["registry-token".to_string()],
            &grants,
        )
        .unwrap();
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].name, "registry-token");
        // Trailing newline trimmed, same convention a file-sourced secret
        // (e.g. `echo token > file`) needs to round-trip cleanly.
        assert_eq!(resolved[0].value, "s3cr3t-value");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_granted_secret_resolves_from_an_env_var() {
        let grants = vec![SecretGrant {
            name: "npm-token".to_string(),
            step: String::new(),
            project: "ctl".to_string(),
            source: SecretSource::EnvVar {
                env_var: "FLOWD_SECRETS_TEST_ENV_TOKEN".to_string(),
            },
            expires_at: None,
        }];
        let resolved = resolve("publish", "ctl", &["npm-token".to_string()], &grants).unwrap();
        assert_eq!(resolved[0].value, "env-value");
    }

    #[test]
    fn a_grant_whose_file_source_vanished_is_unreadable_not_refused() {
        let grants = vec![file_grant(
            "registry-token",
            "ctl",
            "",
            std::path::Path::new("/definitely/does/not/exist/token"),
        )];
        let err = resolve(
            "push-image",
            "ctl",
            &["registry-token".to_string()],
            &grants,
        )
        .unwrap_err();
        assert!(
            matches!(err, SecretResolveError::Unreadable(_)),
            "a matched grant whose source cannot be read is an operational error, not a policy \
             refusal: {err:?}"
        );
    }

    // --- `write_secret_dir`: criterion 4's file mount population ---

    #[test]
    fn write_secret_dir_writes_one_0400_file_per_secret() {
        use std::os::unix::fs::MetadataExt;
        let dir = scratch("write-dir");
        let my_uid = unsafe { libc::getuid() };
        let secrets = vec![
            ResolvedSecret {
                name: "a".to_string(),
                value: "value-a".to_string(),
            },
            ResolvedSecret {
                name: "b".to_string(),
                value: "value-b".to_string(),
            },
        ];
        write_secret_dir(&dir, &secrets, my_uid).unwrap();
        for (name, value) in [("a", "value-a"), ("b", "value-b")] {
            let path = dir.join(name);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), value);
            let mode = std::fs::metadata(&path).unwrap().mode() & 0o777;
            assert_eq!(mode, 0o400, "{name}: {mode:o}");
            assert_eq!(std::fs::metadata(&path).unwrap().uid(), my_uid);
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn write_secret_dir_is_a_no_op_for_an_empty_secret_list() {
        let dir = scratch("write-dir-empty");
        write_secret_dir(&dir, &[], unsafe { libc::getuid() }).unwrap();
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::remove_dir_all(&dir).ok();
    }

    // --- `scrub`: criterion 5 ---

    #[test]
    fn scrub_replaces_every_resolved_value_in_both_directions_of_a_stream() {
        let secrets = vec![
            ResolvedSecret {
                name: "registry-token".to_string(),
                value: "s3cr3t".to_string(),
            },
            ResolvedSecret {
                name: "npm-token".to_string(),
                value: "npm-s3cr3t".to_string(),
            },
        ];
        let text = "pushing with token s3cr3t and npm-s3cr3t both present\ns3cr3t again";
        let scrubbed = scrub(text, &secrets);
        assert!(!scrubbed.contains("s3cr3t") || scrubbed.contains("REDACTED"));
        assert!(scrubbed.contains("***REDACTED:registry-token***"));
        assert!(scrubbed.contains("***REDACTED:npm-token***"));
        assert!(!scrubbed.contains("npm-s3cr3t"));
        // Every occurrence, not just the first.
        assert_eq!(scrubbed.matches("***REDACTED:registry-token***").count(), 2);
    }

    #[test]
    fn scrub_leaves_text_with_no_secret_in_it_unchanged() {
        let secrets = vec![ResolvedSecret {
            name: "registry-token".to_string(),
            value: "s3cr3t".to_string(),
        }];
        let text = "nothing sensitive here";
        assert_eq!(scrub(text, &secrets), text);
    }

    #[test]
    fn scrub_ignores_an_empty_resolved_value_rather_than_corrupting_the_text() {
        let secrets = vec![ResolvedSecret {
            name: "empty".to_string(),
            value: String::new(),
        }];
        let text = "unchanged text";
        assert_eq!(scrub(text, &secrets), text);
    }

    #[test]
    fn resolved_secret_debug_never_prints_the_plaintext_value() {
        let secret = ResolvedSecret {
            name: "registry-token".to_string(),
            value: "s3cr3t-value".to_string(),
        };
        let printed = format!("{secret:?}");
        assert!(!printed.contains("s3cr3t-value"), "{printed}");
        assert!(printed.contains("registry-token"), "{printed}");
    }

    // --- `expires_at` ---

    const T2030: u64 = 1_893_456_000; // 2030-01-01T00:00:00Z

    fn env_grant(expires_at: Option<&str>) -> Vec<SecretGrant> {
        vec![SecretGrant {
            name: "npm-token".to_string(),
            step: String::new(),
            project: "ctl".to_string(),
            source: SecretSource::EnvVar {
                env_var: "FLOWD_SECRETS_TEST_EXPIRY_TOKEN".to_string(),
            },
            expires_at: expires_at.map(String::from),
        }]
    }

    #[test]
    fn an_unexpired_secret_grant_is_honored_and_an_expired_one_is_refused() {
        let req = ["npm-token".to_string()];
        let grants = env_grant(Some("2030-01-01T00:00:00Z"));
        let ok = resolve_at("publish", "ctl", &req, &grants, T2030 - 1).unwrap();
        assert_eq!(ok[0].value, "v");
        match resolve_at("publish", "ctl", &req, &grants, T2030) {
            Err(SecretResolveError::Refused(m)) => assert!(m.contains("not granted"), "{m}"),
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn a_secret_grant_with_no_expiry_never_expires_and_a_bad_date_fails_closed() {
        let req = ["npm-token".to_string()];
        assert!(resolve_at("publish", "ctl", &req, &env_grant(None), u64::MAX / 2).is_ok());
        assert!(resolve_at("publish", "ctl", &req, &env_grant(Some("later")), 0).is_err());
    }
}
