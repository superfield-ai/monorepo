//! Capability resolution — flowd's own copy (`flowd-bound-scaffold`,
//! `docs/technical/daemon.md` §5.1, §6.2-§6.3; `docs/technical/flowd.md`'s
//! phased-migration step 1), originally ported from forgectl's in-process
//! resolver.
//!
//! ## Why this was a port, not a shared dependency, at first
//!
//! Until `flowd-switch-run-executor`, forgectl's own in-process resolver
//! (deleted by that feature; `RunExecutor::run_full_env_with_grants`,
//! `crates/ci/src/exec.rs`, called it unchanged) and this module necessarily
//! coexisted: this module is where the vocabulary actually grows (`Image`,
//! `DockerArg`, criterion 3 of `flowd-bound-scaffold`), which the old
//! in-process copy could not, since growing it would have been a behavior
//! change on a file that feature was required to leave alone. Now that the
//! in-process copy is gone, this module is the only capability resolver in
//! the workspace.
//!
//! ## What's different from the original it was ported from
//!
//! `Network` carries no data, so a bare `CapabilityGrant`
//! could match a request by comparing a bare capability *name* (`"network"`)
//! against a bare grant name. `Image`/`DockerArg` carry a value — the image
//! reference, the docker arg — and per `daemon.md` §6.3 ("`image` granted →
//! replace `image`; `docker_arg` granted → append"), that value always comes
//! from the *grant* (`config.yaml`'s `capability: { image: "..." }`), never
//! from the step's request. A step asks for the *capability class* only
//! (`capabilities: [image]`, matching `ContainerCapability::as_str()`, same
//! as `network`); [`CapabilityGrant::matches`] therefore compares by
//! discriminant (same variant), not full equality, and [`resolve`] pushes the
//! *grant's* value into [`Granted`] rather than the request's (empty) one.
//! This is what "resolved the same way `Network` is" (criterion 3) means in
//! code: one matching pass, one all-or-nothing rule, unchanged for `Network`
//! and newly meaningful for the two data-carrying variants.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::path::Path;

/// A capability a step may request beyond the default confined sandbox.
///
/// `Image`/`DockerArg` are `flowd-bound-scaffold`'s addition (criterion 3) to
/// the single `Network` member the pre-`flowd-bound-scaffold` in-process
/// resolver's `ContainerCapability` had. The `String` payload is meaningful only on the *grant* side —
/// see the module doc comment — so a *parsed request* variant always carries
/// an empty string; nothing reads it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum ContainerCapability {
    Network,
    Image(String),
    DockerArg(String),
    /// `sandbox-docker-in-docker`'s addition, ported here (from the
    /// now-deleted `crates/core/src/container_capability.rs`) by
    /// `flowd-switch-run-executor`: a boolean grant, no payload, resolved
    /// the same way `Network` is. Requests
    /// [`forge_core::SandboxConfig::nested_containers`] — the underlying
    /// kernel privilege a nested container engine needs — so a step that
    /// wants to run containers of its own inside its confined container
    /// asks for it here, and only runs privileged when this node's operator
    /// has separately, out of band, granted it.
    NestedContainers,
    /// `ci-docker-test-lane`: the step's job reaches docker only through a
    /// per-run proxy socket flowd serves (`docs/technical/ci-docker-proxy.md`).
    /// A boolean grant, resolved like `network`.
    DockerApi,
}

impl ContainerCapability {
    /// One instance per known capability class, used for
    /// [`known_capability_names`] and [`ContainerCapability::parse`]'s
    /// vocabulary. The `String` payloads are dummy (empty) — see the type's
    /// doc comment — `String::new()` is a `const fn`, so this can stay a
    /// `const` exactly as the ported original was.
    pub const ALL: &'static [ContainerCapability] = &[
        ContainerCapability::Network,
        ContainerCapability::Image(String::new()),
        ContainerCapability::DockerArg(String::new()),
        ContainerCapability::NestedContainers,
        ContainerCapability::DockerApi,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            ContainerCapability::Network => "network",
            ContainerCapability::Image(_) => "image",
            ContainerCapability::DockerArg(_) => "docker_arg",
            ContainerCapability::NestedContainers => "nested_containers",
            ContainerCapability::DockerApi => "docker_api",
        }
    }

    /// `None` for anything not in [`Self::ALL`] — an unrecognized name is a
    /// refusal at the caller, never a silent non-match (this module's own
    /// doc comment).
    pub fn parse(token: &str) -> Option<Self> {
        match token {
            "network" => Some(ContainerCapability::Network),
            "image" => Some(ContainerCapability::Image(String::new())),
            "docker_arg" => Some(ContainerCapability::DockerArg(String::new())),
            "nested_containers" => Some(ContainerCapability::NestedContainers),
            "docker_api" => Some(ContainerCapability::DockerApi),
            _ => None,
        }
    }

    /// Same variant, regardless of payload — what [`CapabilityGrant::matches`]
    /// uses so a bare-name request (`Image("")`) matches a grant carrying the
    /// operator's real value (`Image("ci-deploy:latest")`).
    fn same_kind(&self, other: &ContainerCapability) -> bool {
        std::mem::discriminant(self) == std::mem::discriminant(other)
    }
}

impl std::fmt::Display for ContainerCapability {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Wire/config shape: `network` (a bare string) or `{image: "..."}` /
/// `{docker_arg: "..."}` (a single-key map) — `docs/technical/daemon.md`
/// §5.1's `capability_grants` example, spelled out because a plain
/// `#[derive(Deserialize)]` externally-tagged enum cannot mix a bare-string
/// variant with data-carrying map variants in one shape.
impl Serialize for ContainerCapability {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        match self {
            ContainerCapability::Network => serializer.serialize_str("network"),
            ContainerCapability::NestedContainers => serializer.serialize_str("nested_containers"),
            ContainerCapability::DockerApi => serializer.serialize_str("docker_api"),
            ContainerCapability::Image(image) => {
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry("image", image)?;
                map.end()
            }
            ContainerCapability::DockerArg(arg) => {
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry("docker_arg", arg)?;
                map.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for ContainerCapability {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Name(String),
            Image { image: String },
            DockerArg { docker_arg: String },
        }
        match Repr::deserialize(deserializer)? {
            Repr::Name(name) if name == "network" => Ok(ContainerCapability::Network),
            Repr::Name(name) if name == "nested_containers" => {
                Ok(ContainerCapability::NestedContainers)
            }
            Repr::Name(name) if name == "docker_api" => Ok(ContainerCapability::DockerApi),
            Repr::Name(name) => Err(serde::de::Error::custom(format!(
                "unknown capability '{name}' (known: {})",
                known_capability_names()
            ))),
            Repr::Image { image } => Ok(ContainerCapability::Image(image)),
            Repr::DockerArg { docker_arg } => Ok(ContainerCapability::DockerArg(docker_arg)),
        }
    }
}

/// The names [`ContainerCapability::parse`] accepts, comma-joined, for a
/// refusal message.
pub fn known_capability_names() -> String {
    ContainerCapability::ALL
        .iter()
        .map(|c| c.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// One operator-configured grant, `/etc/flowd/config.yaml`'s
/// `capability_grants` (`docs/technical/daemon.md` §5.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityGrant {
    pub capability: ContainerCapability,
    /// The step id this grant applies to; empty grants it to every step.
    #[serde(default)]
    pub step: String,
    /// The project this grant applies to, matched against the run
    /// request's project; empty grants it to every project. Step ids are
    /// not unique across projects (ctl's and monorepo's CI steps are both
    /// `ci`), so a grant that must reach one project names it. A
    /// `docker_api` grant must (`validate_grants`).
    #[serde(default)]
    pub project: String,
    /// Optional RFC3339 UTC expiry. Absent means the grant never expires;
    /// present, a grant at or past it (or with an unreadable date) is not
    /// honored when a step resolves its grants.
    #[serde(default)]
    pub expires_at: Option<String>,
}

impl CapabilityGrant {
    /// A grant with no expiry, for `step` (empty means every step).
    pub fn unexpiring(capability: ContainerCapability, step: &str) -> Self {
        CapabilityGrant {
            project: String::new(),
            capability,
            step: step.to_string(),
            expires_at: None,
        }
    }

    fn matches(
        &self,
        capability: &ContainerCapability,
        step_id: &str,
        project: &str,
        now: u64,
    ) -> bool {
        self.matches_step(capability, step_id, now)
            && (self.project.is_empty() || self.project == project)
    }

    fn matches_step(&self, capability: &ContainerCapability, step_id: &str, now: u64) -> bool {
        self.capability.same_kind(capability)
            && (self.step.is_empty() || self.step == step_id)
            && crate::policy::not_expired(self.expires_at.as_deref(), now)
    }
}

/// What resolving a step's declared capabilities against the operator's
/// grants decided. Unlike the request, entries here carry the *grant's*
/// value for `Image`/`DockerArg` — see the module doc comment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Granted {
    capabilities: Vec<ContainerCapability>,
}

impl Granted {
    pub fn network(&self) -> bool {
        self.capabilities
            .iter()
            .any(|c| matches!(c, ContainerCapability::Network))
    }

    /// Whether `nested_containers` was requested and granted — the caller
    /// applies this onto a `SandboxConfig` the same way it applies
    /// [`Self::network`]; see `forge_core::SandboxConfig::nested_containers`.
    pub fn nested_containers(&self) -> bool {
        self.capabilities
            .iter()
            .any(|c| matches!(c, ContainerCapability::NestedContainers))
    }

    /// Whether `docker_api` was requested and granted.
    pub fn docker_api(&self) -> bool {
        self.capabilities
            .iter()
            .any(|c| matches!(c, ContainerCapability::DockerApi))
    }

    /// The granted image, if any. `daemon.md` §6.3: "`image` granted →
    /// replace `image`."
    pub fn image(&self) -> Option<&str> {
        self.capabilities.iter().find_map(|c| match c {
            ContainerCapability::Image(image) => Some(image.as_str()),
            _ => None,
        })
    }

    /// Every granted `docker_arg` value, in resolution order. `daemon.md`
    /// §6.3: "`docker_arg` granted → append."
    pub fn docker_args(&self) -> Vec<&str> {
        self.capabilities
            .iter()
            .filter_map(|c| match c {
                ContainerCapability::DockerArg(arg) => Some(arg.as_str()),
                _ => None,
            })
            .collect()
    }
}

/// Check `step_id`'s `requested` capability names against `grants`.
///
/// All-or-nothing, the same rule the pre-`flowd-bound-scaffold` in-process
/// resolver used: a
/// step that asked for two capabilities and had only one granted gets
/// neither. The `Err` names exactly what was missing and how to grant it:
/// the `config` this daemon loaded (`flowd-messages-name-loaded-config`),
/// never a fixed root path, and never `~/.config/forgectl/config.yaml`
/// (that file no longer has a place to put a capability grant once
/// `flowd-switch-run-executor` lands; see `daemon.md` §10) and never an
/// environment variable.
pub fn resolve_for_project(
    step_id: &str,
    project: &str,
    requested: &[String],
    grants: &[CapabilityGrant],
    config: &Path,
) -> Result<Granted, String> {
    resolve_at_in(
        step_id,
        project,
        requested,
        grants,
        crate::control_plane::unix_now(),
        config,
    )
}

/// Refuse a `docker_api` grant that names no project: it would reach every
/// project's step of that name. The caller's load error already names the
/// config file, so the stanza only shows the grant's shape.
pub fn validate_grants(grants: &[CapabilityGrant]) -> Result<(), String> {
    for g in grants {
        if g.capability == ContainerCapability::DockerApi && g.project.is_empty() {
            return Err(format!(
                "capability_grants: a docker_api grant (step '{}') names no project. Step ids \
                 repeat across projects, so it would reach every project's step of that name.\n  \
                 Add the project key to that grant:\n{}",
                g.step,
                grant_stanza(&g.capability, &g.step, "<project>")
            ));
        }
    }
    Ok(())
}

/// The `capability_grants:` stanza an operator pastes into the loaded
/// config. A project-scoped grant carries its `project:` key, which a
/// `docker_api` grant must have (`validate_grants`).
fn grant_stanza(capability: &ContainerCapability, step: &str, project: &str) -> String {
    let project_line = if project.is_empty() {
        String::new()
    } else {
        format!("        project: {project}\n")
    };
    format!(
        "    capability_grants:\n      - capability: {capability}\n        step: {step}\n{project_line}"
    )
}

/// [`resolve_for_project`] with an injected clock (unix seconds), so expiry
/// is testable, and every refusal naming `config`.
fn resolve_at_in(
    step_id: &str,
    project: &str,
    requested: &[String],
    grants: &[CapabilityGrant],
    now: u64,
    config: &Path,
) -> Result<Granted, String> {
    let mut capabilities = Vec::new();
    for name in requested {
        let Some(capability) = ContainerCapability::parse(name) else {
            return Err(format!(
                "step '{step_id}' declares capability '{name}', which flowd does not know \
                 (known: {}).",
                known_capability_names()
            ));
        };
        let Some(grant) = grants
            .iter()
            .find(|g| g.matches(&capability, step_id, project, now))
        else {
            let elsewhere: Vec<&str> = grants
                .iter()
                .filter(|g| g.matches_step(&capability, step_id, now) && !g.project.is_empty())
                .map(|g| g.project.as_str())
                .collect();
            if !elsewhere.is_empty() {
                return Err(format!(
                    "step '{step_id}' of project '{project}' declares capability '{capability}', \
                     which this node grants to step '{step_id}' only for project(s) {}. It is \
                     refused for '{project}'.",
                    elsewhere.join(", ")
                ));
            }
            return Err(format!(
                "step '{step_id}' declares capability '{capability}', which is not granted on \
                 this node.\n  Grant it in {}:\n{}  (drop the 'step' line, or leave it empty, \
                 to grant '{capability}' to every step rather than only '{step_id}')",
                config.display(),
                grant_stanza(&capability, step_id, project)
            ));
        };
        capabilities.push(grant.capability.clone());
    }
    Ok(Granted { capabilities })
}

// `describe`/`describe_lines`/`RequestedCapability` — the in-process audit
// surface `flow-ci-container-capabilities` first built (as
// `forge_core::container_capability::describe`) and `flowd-switch-run-executor`
// ported here unchanged — lived here as dead code from the moment they
// landed in this module: nothing outside their own tests ever called them,
// because the grants they checked (`grants: &[CapabilityGrant]`) are this
// *process's* in-memory copy, reachable only from inside flowd itself, never
// from `workctl`/`forgectl` (a different uid, per `docs/technical/daemon.md`
// §2). `workctl-flow-show-dry-run` is what finally gives `workctl flow show`
// a real answer to the question these existed to answer — by asking flowd
// over the wire (`dry_run: true`, `daemon.md` §4), not by reading a copy of
// its config that no other process can reach — so this in-process pair is
// deleted rather than kept around unreachable. See
// `forge_ci::exec::RunExecutor::dry_run_step`/`describe_lines` for the
// successor.

#[cfg(test)]
mod tests {
    use super::*;

    /// The config a test daemon is said to have loaded: a user-layout path,
    /// so a refusal naming it proves the message is not the system file.
    const LOADED: &str = "/home/u/.config/flowd/config.yaml";

    fn resolve(
        step_id: &str,
        requested: &[String],
        grants: &[CapabilityGrant],
    ) -> Result<Granted, String> {
        resolve_for_project(step_id, "", requested, grants, Path::new(LOADED))
    }

    fn resolve_at(
        step_id: &str,
        project: &str,
        requested: &[String],
        grants: &[CapabilityGrant],
        now: u64,
    ) -> Result<Granted, String> {
        resolve_at_in(step_id, project, requested, grants, now, Path::new(LOADED))
    }

    // --- Ported verbatim from the pre-`flowd-bound-scaffold` in-process
    // resolver (criterion 4): every existing test, run here in-process, no
    // socket. ---

    #[test]
    fn an_unrequested_step_is_granted_nothing_and_never_refused() {
        let granted = resolve("build", &[], &[]).unwrap();
        assert!(!granted.network());
    }

    #[test]
    fn an_unknown_capability_name_is_refused_by_name() {
        let err = resolve("fetch", &["telepathy".to_string()], &[]).unwrap_err();
        assert!(err.contains("telepathy"), "{}", err);
        assert!(err.contains("network"), "{}", err);
    }

    #[test]
    fn a_requested_capability_with_no_matching_grant_is_refused_with_a_config_key_not_an_env_var() {
        let err = resolve("fetch", &["network".to_string()], &[]).unwrap_err();
        assert!(err.contains("fetch"), "{}", err);
        assert!(err.contains("network"), "{}", err);
        assert!(err.contains("capability_grants"), "{}", err);
        assert!(
            err.contains(LOADED),
            "the fix must name the config file flowd loaded: {}",
            err
        );
        assert!(
            !err.contains("/etc/"),
            "a user-mode run names no root path: {}",
            err
        );
        assert!(
            !err.to_uppercase().contains("FORGECTL_CAPS"),
            "must not point at the self-settable env-var gate: {}",
            err
        );
    }

    #[test]
    fn a_global_grant_with_an_empty_step_covers_every_step() {
        let grants = vec![CapabilityGrant {
            project: String::new(),
            capability: ContainerCapability::Network,
            step: String::new(),
            expires_at: None,
        }];
        let granted = resolve("fetch", &["network".to_string()], &grants).unwrap();
        assert!(granted.network());
        let granted = resolve("anything-else", &["network".to_string()], &grants).unwrap();
        assert!(granted.network());
    }

    #[test]
    fn a_step_scoped_grant_does_not_leak_to_a_different_step() {
        let grants = vec![CapabilityGrant {
            project: String::new(),
            capability: ContainerCapability::Network,
            step: "fetch".to_string(),
            expires_at: None,
        }];
        assert!(resolve("fetch", &["network".to_string()], &grants)
            .unwrap()
            .network());
        let err = resolve("other", &["network".to_string()], &grants).unwrap_err();
        assert!(err.contains("other"), "{}", err);
    }

    #[test]
    fn one_ungranted_capability_denies_the_whole_request_even_when_another_is_granted() {
        let grants = vec![CapabilityGrant {
            project: String::new(),
            capability: ContainerCapability::Network,
            step: "fetch".to_string(),
            expires_at: None,
        }];
        let err = resolve(
            "fetch",
            &["network".to_string(), "telepathy".to_string()],
            &grants,
        )
        .unwrap_err();
        assert!(err.contains("telepathy"), "{}", err);
    }

    // `describe`/`describe_lines` and their tests were removed by
    // `workctl-flow-show-dry-run` — see this module's comment where they
    // used to live, just above `resolve`'s tests, for why.

    // --- New: criterion 3 (Image/DockerArg, "resolved the same way Network
    // is") and criterion 5's YAML shape (daemon.md §5.1's config.yaml
    // example). ---

    #[test]
    fn an_image_grant_resolves_to_the_grants_value_not_the_requests() {
        let grants = vec![CapabilityGrant {
            project: String::new(),
            capability: ContainerCapability::Image("ci-deploy:latest".to_string()),
            step: "push-image".to_string(),
            expires_at: None,
        }];
        let granted = resolve("push-image", &["image".to_string()], &grants).unwrap();
        assert_eq!(granted.image(), Some("ci-deploy:latest"));
    }

    #[test]
    fn a_docker_arg_grant_resolves_and_appends() {
        let grants = vec![CapabilityGrant {
            project: String::new(),
            capability: ContainerCapability::DockerArg("--ulimit=nofile=65536".to_string()),
            step: String::new(),
            expires_at: None,
        }];
        let granted = resolve("any-step", &["docker_arg".to_string()], &grants).unwrap();
        assert_eq!(granted.docker_args(), vec!["--ulimit=nofile=65536"]);
    }

    #[test]
    fn an_image_request_with_no_matching_grant_is_refused() {
        let err = resolve("push-image", &["image".to_string()], &[]).unwrap_err();
        assert!(err.contains("push-image"), "{}", err);
        assert!(err.contains("image"), "{}", err);
        assert!(err.contains("capability_grants"), "{}", err);
    }

    #[test]
    fn image_and_docker_arg_are_scoped_by_step_like_network() {
        let grants = vec![CapabilityGrant {
            project: String::new(),
            capability: ContainerCapability::Image("ci-deploy:latest".to_string()),
            step: "push-image".to_string(),
            expires_at: None,
        }];
        let err = resolve("other-step", &["image".to_string()], &grants).unwrap_err();
        assert!(err.contains("other-step"), "{}", err);
    }

    // --- New: `sandbox-docker-in-docker`'s `NestedContainers`, ported here
    // (from the now-deleted `crates/core/src/container_capability.rs`) by
    // `flowd-switch-run-executor` — a boolean grant resolved the same way
    // `Network` is. ---

    #[test]
    fn a_nested_containers_grant_resolves_like_network() {
        let grants = vec![CapabilityGrant {
            project: String::new(),
            capability: ContainerCapability::NestedContainers,
            step: String::new(),
            expires_at: None,
        }];
        let granted = resolve("build", &["nested_containers".to_string()], &grants).unwrap();
        assert!(granted.nested_containers());
        assert!(!granted.network());
    }

    #[test]
    fn a_nested_containers_request_with_no_matching_grant_is_refused() {
        let err = resolve("build", &["nested_containers".to_string()], &[]).unwrap_err();
        assert!(err.contains("build"), "{}", err);
        assert!(err.contains("nested_containers"), "{}", err);
        assert!(err.contains("capability_grants"), "{}", err);
    }

    #[test]
    fn nested_containers_is_scoped_by_step_like_network() {
        let grants = vec![CapabilityGrant {
            project: String::new(),
            capability: ContainerCapability::NestedContainers,
            step: "build".to_string(),
            expires_at: None,
        }];
        assert!(
            resolve("build", &["nested_containers".to_string()], &grants)
                .unwrap()
                .nested_containers()
        );
        let err = resolve("other", &["nested_containers".to_string()], &grants).unwrap_err();
        assert!(err.contains("other"), "{}", err);
    }

    #[test]
    fn config_yaml_capability_grants_shape_matches_daemon_md_section_5_1() {
        // The exact §5.1 example: a bare-string `network` grant, a mapped
        // `{image: ...}` grant, a mapped `{docker_arg: ...}` grant, and a
        // bare-string `nested_containers` grant (`sandbox-docker-in-docker`,
        // ported here by `flowd-switch-run-executor`).
        let yaml = r#"
- capability: network
  step: ""
- capability: { image: "ci-deploy:latest" }
  step: push-image
- capability: { docker_arg: "--ulimit=nofile=65536" }
  step: ""
- capability: nested_containers
  step: ""
"#;
        let grants: Vec<CapabilityGrant> = serde_saphyr::from_str(yaml).unwrap();
        assert_eq!(grants.len(), 4);
        assert_eq!(grants[0].capability, ContainerCapability::Network);
        assert_eq!(
            grants[1].capability,
            ContainerCapability::Image("ci-deploy:latest".to_string())
        );
        assert_eq!(
            grants[2].capability,
            ContainerCapability::DockerArg("--ulimit=nofile=65536".to_string())
        );
        assert_eq!(grants[3].capability, ContainerCapability::NestedContainers);
    }

    #[test]
    fn an_unknown_bare_capability_name_in_yaml_is_a_parse_error() {
        let err = serde_saphyr::from_str::<Vec<CapabilityGrant>>(
            "- capability: telepathy\n  step: \"\"\n",
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("telepathy"), "{}", msg);
    }

    // --- `expires_at` ---

    fn expiring_network(expires_at: Option<&str>) -> Vec<CapabilityGrant> {
        vec![CapabilityGrant {
            project: String::new(),
            capability: ContainerCapability::Network,
            step: String::new(),
            expires_at: expires_at.map(String::from),
        }]
    }

    const T2030: u64 = 1_893_456_000; // 2030-01-01T00:00:00Z

    #[test]
    fn an_unexpired_grant_is_honored_and_an_expired_one_is_refused() {
        let grants = expiring_network(Some("2030-01-01T00:00:00Z"));
        let req = ["network".to_string()];
        assert!(resolve_at("fetch", "", &req, &grants, T2030 - 1)
            .unwrap()
            .network());
        // Expiry is exclusive: at the instant itself the grant is gone.
        let err = resolve_at("fetch", "", &req, &grants, T2030).unwrap_err();
        assert!(err.contains("not granted"), "{err}");
        assert!(resolve_at("fetch", "", &req, &grants, T2030 + 86_400).is_err());
    }

    #[test]
    fn a_grant_with_no_expiry_never_expires_and_a_bad_date_fails_closed() {
        let req = ["network".to_string()];
        assert!(resolve_at("fetch", "", &req, &expiring_network(None), u64::MAX / 2).is_ok());
        assert!(resolve_at("fetch", "", &req, &expiring_network(Some("soon")), 0).is_err());
    }

    #[test]
    fn an_expired_grant_does_not_shadow_a_live_one_for_the_same_capability() {
        let mut grants = expiring_network(Some("2020-01-01T00:00:00Z"));
        grants.extend(expiring_network(None));
        let req = ["network".to_string()];
        assert!(resolve_at("fetch", "", &req, &grants, T2030).is_ok());
    }
}
