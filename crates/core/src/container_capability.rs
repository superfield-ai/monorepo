//! Per-step container capability grants — `network` today, and the seam a
//! later feature (docker_args/image/resource capabilities) attaches to
//! without redesigning this one.
//!
//! ## The trust boundary
//!
//! A `FlowStep`/`CiStep` is committed, untrusted-author content in a shared
//! repo — the same threat model `docs/technical/universal-isolation.md`
//! confines a CI command against. Writing `capabilities: [network]` on a step
//! is therefore never a grant by itself: it is only ever a *request*, and a
//! request changes what a container actually gets only when this node's own
//! operator has separately, out of band, allow-listed it in
//! `~/.config/forgectl/config.yaml` — never because the committed file that
//! requested it says so, and never through an environment variable (the
//! `FORGECTL_CAPS` pattern `src/fragments/capabilities.rs` uses for gating
//! forgectl's *own* subcommands is deliberately not reused here: that gate is
//! read from this same process's environment, which is exactly the kind of
//! self-settable control a step confined *inside* a container must not be
//! able to reach around).
//!
//! [`resolve`] is the one function every caller uses to decide a request —
//! `forge_ci::exec::RunExecutor` (shared by `forgectl ci-exec` and
//! `workctl`'s flow engine, see that module's doc comment on "one place a run
//! step is executed") — so a request is honoured, or refused, identically
//! wherever a `run:` step executes.
//!
//! ## Why a closed enum and not an arbitrary string
//!
//! `runs-on:` labels are free-form because an unmatched label just means "no
//! node volunteers" — a typo fails safe on its own. A capability name is
//! different: it is read against an operator's allow-list, and an
//! unrecognized name has to be a hard parse-time error rather than quietly
//! never matching anything, because "quietly never matching" and "the
//! operator revoked this" are indistinguishable from the inside. So
//! [`ContainerCapability::parse`] is total over a fixed vocabulary, and both
//! `crates/core/src/config.rs` (`CiStep`, `GlobalConfig`) and
//! `crates/flow/src/parse.rs` (`FlowStep`) refuse an unknown name before a
//! step is ever considered runnable.

use serde::{Deserialize, Serialize};

/// A capability a step may request beyond the default confined sandbox
/// (`--network=none`, the harness's default resource limits, and the image
/// the workflow/project already named).
///
/// `Network` was the only member for a while, deliberately
/// (`flow-ci-container-capabilities`): the acceptance criteria that feature
/// answered to named docker_args/image/resource grants as things a
/// capability *could* eventually cover, not things that feature had to wire
/// up. `NestedContainers` (`sandbox-docker-in-docker`) is the second: it
/// requests [`crate::SandboxConfig::nested_containers`] — the
/// underlying kernel privilege a nested container engine needs — the same
/// request/grant shape `Network` already uses, so a step or project that
/// wants to run containers of its own inside its confined container asks
/// for it here, and only runs privileged when this node's operator has
/// separately, out of band, granted it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ContainerCapability {
    #[serde(rename = "network")]
    Network,
    #[serde(rename = "nested_containers")]
    NestedContainers,
}

impl ContainerCapability {
    /// Every name a step or a grant may spell, in the order
    /// [`resolve`]'s refusal lists them.
    pub const ALL: &'static [ContainerCapability] = &[
        ContainerCapability::Network,
        ContainerCapability::NestedContainers,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ContainerCapability::Network => "network",
            ContainerCapability::NestedContainers => "nested_containers",
        }
    }

    /// `None` for anything not in [`Self::ALL`] — see the module doc for why
    /// that has to be a refusal at the caller rather than a silent miss here.
    pub fn parse(token: &str) -> Option<Self> {
        match token {
            "network" => Some(ContainerCapability::Network),
            "nested_containers" => Some(ContainerCapability::NestedContainers),
            _ => None,
        }
    }
}

impl std::fmt::Display for ContainerCapability {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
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

/// Shared by `crate::config`'s `ci.workflow[].capabilities` and
/// `ci.capabilities` validation: an unrecognized capability name is refused
/// at parse time, by name, the same way an unrecognized top-level key is.
/// `step` is `Some(name)` for a `ci.workflow` step's own capabilities, `None`
/// for the desugared `ci.command` step's `ci.capabilities` — so both callers
/// share one message shape without either building it themselves.
pub fn validate_names(
    capabilities: &[String],
    file: &str,
    step: Option<&str>,
) -> Result<(), String> {
    for capability in capabilities {
        if ContainerCapability::parse(capability).is_none() {
            let context = match step {
                Some(name) => format!("step '{name}'"),
                None => "'ci.capabilities'".to_string(),
            };
            return Err(format!(
                "{file} {context} declares capability '{capability}', which forgectl does not \
                 know (known: {}). This is only ever a request — see \
                 ~/.config/forgectl/config.yaml's 'capability_grants'.",
                known_capability_names()
            ));
        }
    }
    Ok(())
}

/// One operator-configured grant.
///
/// Lives in `~/.config/forgectl/config.yaml` — `GlobalConfig::capability_grants`
/// — which is deliberately the *only* layer that key exists in:
/// `config::GLOBAL_SECTIONS` lists it and `config::PROJECT_SECTIONS` does
/// not, so a project file (`.forgectl.yaml`) that tries to set
/// `capability_grants:` is refused at parse time by the same layer check that
/// already keeps `SandboxConfig`'s docker arguments out of committed config —
/// see `SandboxSection`'s doc comment in `crates/core/src/config.rs`, which
/// this follows rather than reinvents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityGrant {
    /// The capability's name, as [`ContainerCapability::parse`] reads it.
    pub capability: String,
    /// The step id (`CiStep.name` / `FlowStep.id`) this grant applies to.
    /// Empty grants it to every step — an explicit choice an operator writes,
    /// not a default a missing field falls into unnoticed, though the two
    /// happen to read the same on the wire; `resolve`'s refusal message spells
    /// out both spellings so an operator copying it in never has to guess
    /// which one they meant.
    #[serde(default)]
    pub step: String,
}

impl CapabilityGrant {
    fn matches(&self, capability: ContainerCapability, step_id: &str) -> bool {
        self.capability == capability.as_str() && (self.step.is_empty() || self.step == step_id)
    }
}

/// What resolving a step's declared capabilities against the operator's
/// grants decided.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Granted {
    capabilities: Vec<ContainerCapability>,
}

impl Granted {
    pub fn network(&self) -> bool {
        self.capabilities.contains(&ContainerCapability::Network)
    }

    /// Whether `nested_containers` was requested and granted — the caller
    /// applies this onto a `SandboxConfig` the same way it applies
    /// [`Self::network`]; see `crate::SandboxConfig::nested_containers`.
    pub fn nested_containers(&self) -> bool {
        self.capabilities
            .contains(&ContainerCapability::NestedContainers)
    }
}

/// Check `step_id`'s `requested` capability names against `grants`.
///
/// All-or-nothing: a step that asked for two capabilities and had only one
/// granted gets neither, because a step that runs with half its declared
/// needs is a step running under conditions its own author never described —
/// see the acceptance criterion this answers to ("never a silent fallback to
/// confined-as-usual and never silent escalation"). The `Err` names exactly
/// what was missing and how to grant it — a config key, spelled out, never an
/// environment variable — so an operator reading it can act without reading
/// this module's source.
pub fn resolve(
    step_id: &str,
    requested: &[String],
    grants: &[CapabilityGrant],
) -> Result<Granted, String> {
    let mut capabilities = Vec::new();
    for name in requested {
        let Some(capability) = ContainerCapability::parse(name) else {
            return Err(format!(
                "step '{step_id}' declares capability '{name}', which forgectl does not know \
                 (known: {}).",
                known_capability_names()
            ));
        };
        if !grants.iter().any(|g| g.matches(capability, step_id)) {
            return Err(format!(
                "step '{step_id}' declares capability '{capability}', which is not granted on \
                 this node.\n  Grant it in ~/.config/forgectl/config.yaml:\n    \
                 capability_grants:\n      - capability: {capability}\n        step: {step_id}\n  \
                 (drop the 'step' line, or leave it empty, to grant '{capability}' to every step \
                 rather than only '{step_id}')"
            ));
        }
        capabilities.push(capability);
    }
    Ok(Granted { capabilities })
}

/// One requested capability's audit status: what a step asked for, and
/// whether *this* node's grants cover it — independent of [`resolve`]'s
/// all-or-nothing rule, so an operator inspecting a step sees the status of
/// every declared name rather than only the first one that would have
/// stopped a real run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestedCapability {
    /// The name exactly as the step wrote it — including an unrecognized
    /// one, so a typo shows up in an audit rather than being swallowed.
    pub name: String,
    pub granted: bool,
    /// Why it is not granted, when it is not — `None` only when `granted` is
    /// `true`.
    pub reason: Option<String>,
}

/// [`resolve`], reshaped for an audit surface (`workctl flow show`, a CI
/// workflow's own describe surface) rather than for a run: every requested
/// name gets an answer, an unknown name is reported rather than aborting the
/// whole listing, and nothing here ever changes what a container gets — only
/// [`resolve`], called at the point a step actually executes, does that.
pub fn describe(
    step_id: &str,
    requested: &[String],
    grants: &[CapabilityGrant],
) -> Vec<RequestedCapability> {
    requested
        .iter()
        .map(|name| match ContainerCapability::parse(name) {
            None => RequestedCapability {
                name: name.clone(),
                granted: false,
                reason: Some(format!(
                    "unknown capability (known: {})",
                    known_capability_names()
                )),
            },
            Some(capability) => {
                let granted = grants.iter().any(|g| g.matches(capability, step_id));
                RequestedCapability {
                    name: name.clone(),
                    granted,
                    reason: (!granted).then(|| {
                        "not granted on this node — see 'capability_grants' in \
                         ~/.config/forgectl/config.yaml"
                            .to_string()
                    }),
                }
            }
        })
        .collect()
}

/// [`describe`], rendered as the lines an audit surface prints — one per
/// requested capability, `  <name> [granted]` or `  <name> [denied] <reason>`.
///
/// Pure, so the wording is pinned by a unit test rather than by capturing a
/// subprocess's or a CLI dispatch's stdout — the same reason
/// `capability_footer_lines` (`src/fragments/capabilities.rs`, forgectl's own
/// `FORGECTL_CAPS` surface) is a pure function of its inputs rather than a
/// `println!` block. `workctl flow show` calls this directly.
pub fn describe_lines(
    step_id: &str,
    requested: &[String],
    grants: &[CapabilityGrant],
) -> Vec<String> {
    describe(step_id, requested, grants)
        .into_iter()
        .map(|cap| match cap.reason {
            Some(reason) => format!("  {} [denied] {}", cap.name, reason),
            None => format!("  {} [granted]", cap.name),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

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
            err.contains("~/.config/forgectl/config.yaml"),
            "the fix must name the node-local file, never an env var: {}",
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
            capability: "network".to_string(),
            step: String::new(),
        }];
        let granted = resolve("fetch", &["network".to_string()], &grants).unwrap();
        assert!(granted.network());
        let granted = resolve("anything-else", &["network".to_string()], &grants).unwrap();
        assert!(granted.network());
    }

    #[test]
    fn a_step_scoped_grant_does_not_leak_to_a_different_step() {
        let grants = vec![CapabilityGrant {
            capability: "network".to_string(),
            step: "fetch".to_string(),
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
            capability: "network".to_string(),
            step: "fetch".to_string(),
        }];
        // A second capability doesn't exist yet to prove this with two real
        // names, so this proves the same all-or-nothing rule the way it will
        // actually be hit today: a granted capability plus an unknown one
        // still refuses rather than partially granting the known one.
        let err = resolve(
            "fetch",
            &["network".to_string(), "telepathy".to_string()],
            &grants,
        )
        .unwrap_err();
        assert!(err.contains("telepathy"), "{}", err);
    }

    #[test]
    fn describe_reports_every_requested_name_rather_than_stopping_at_the_first_problem() {
        let grants = vec![CapabilityGrant {
            capability: "network".to_string(),
            step: "fetch".to_string(),
        }];
        let report = describe(
            "fetch",
            &["network".to_string(), "telepathy".to_string()],
            &grants,
        );
        assert_eq!(report.len(), 2, "{:?}", report);
        assert!(report[0].granted, "{:?}", report[0]);
        assert!(report[0].reason.is_none());
        assert!(!report[1].granted, "{:?}", report[1]);
        assert!(
            report[1].reason.as_deref().unwrap().contains("unknown"),
            "{:?}",
            report[1]
        );
    }

    #[test]
    fn describe_marks_an_ungranted_request_denied_with_a_reason() {
        let report = describe("fetch", &["network".to_string()], &[]);
        assert_eq!(report.len(), 1);
        assert!(!report[0].granted);
        assert!(
            report[0]
                .reason
                .as_deref()
                .unwrap()
                .contains("capability_grants"),
            "{:?}",
            report[0]
        );
    }

    /// Pinned text for the exact lines `workctl flow show` prints — the same
    /// "pure function, not captured stdout" contract
    /// `capability_footer_lines` uses for `show-plan`'s footer.
    #[test]
    fn describe_lines_names_granted_and_denied_plainly() {
        let grants = vec![CapabilityGrant {
            capability: "network".to_string(),
            step: "fetch".to_string(),
        }];
        let lines = describe_lines("fetch", &["network".to_string()], &grants);
        assert_eq!(lines, vec!["  network [granted]".to_string()]);

        let lines = describe_lines("fetch", &["network".to_string()], &[]);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with("  network [denied]"), "{:?}", lines);
        assert!(lines[0].contains("capability_grants"), "{:?}", lines);
    }
}
