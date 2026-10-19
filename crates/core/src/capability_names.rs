//! The fixed vocabulary of container-capability names a step's
//! `capabilities:` list may use — `network`, `image`, `docker_arg`,
//! `nested_containers` — checked at parse/config time so a typo is a
//! load-time error rather than a silently-never-granted request.
//!
//! ## Why this exists, separate from flowd
//!
//! Before `flowd-switch-run-executor`, one file in this crate owned two
//! things: the fixed vocabulary (parsed at commit time, on every node,
//! independent of whether flowd is even installed) and grant *resolution*
//! (matching a request against an operator's grants, which only ever ran
//! in-process on the caller's own uid). That file is deleted now:
//! resolution lives solely in `crates/flowd/src/capability.rs`, next to
//! the grants it resolves against (`/etc/flowd/config.yaml`). But a
//! project's `.forgectl.yaml` and a flow's YAML are parsed and validated by
//! `forgectl`/`workctl` themselves, before any request is ever sent to
//! flowd (indeed, before flowd needs to be running at all — `forgectl spec`,
//! `plan`, `replan` all parse this content with no run in sight) — so the
//! *vocabulary* check has to stay in `forge-core`, reachable with no socket,
//! no daemon, and no operator grant in scope. This module is that half,
//! nothing else: no `CapabilityGrant`, no `resolve`, no `Granted`. An
//! unrecognized name is refused here exactly as it always was; whether a
//! *recognized* one is actually granted is a question only flowd can answer,
//! at run time, per `docs/technical/daemon.md` §5.1/§6.2.

/// Every name a step or a grant may spell, in the order [`validate_names`]'s
/// refusal lists them. Kept in lockstep with
/// `crates/flowd/src/capability.rs::ContainerCapability::ALL` by inspection —
/// the two lists cannot share a type across the forgectl/flowd process
/// boundary, so this is the one place the client-side vocabulary is written
/// down.
pub const KNOWN_CAPABILITY_NAMES: &[&str] = &[
    "network",
    "image",
    "docker_arg",
    "nested_containers",
    "docker_api",
];

pub fn is_known_capability(name: &str) -> bool {
    KNOWN_CAPABILITY_NAMES.contains(&name)
}

/// The names [`is_known_capability`] accepts, comma-joined, for a refusal
/// message.
pub fn known_capability_names() -> String {
    KNOWN_CAPABILITY_NAMES.join(", ")
}

/// Shared by `crate::config`'s `ci.workflow[].capabilities` and
/// `ci.capabilities` validation, and by `forge_flow::parse` for a flow
/// step's `capabilities:`: an unrecognized capability name is refused at
/// parse time, by name, the same way an unrecognized top-level key is.
/// `step` is `Some(name)` for a step's own capabilities, `None` for the
/// desugared `ci.command` step's `ci.capabilities` — so both callers share
/// one message shape without either building it themselves.
pub fn validate_names(
    capabilities: &[String],
    file: &str,
    step: Option<&str>,
) -> Result<(), String> {
    for capability in capabilities {
        if !is_known_capability(capability) {
            let context = match step {
                Some(name) => format!("step '{name}'"),
                None => "'ci.capabilities'".to_string(),
            };
            return Err(format!(
                "{file} {context} declares capability '{capability}', which forgectl does not \
                 know (known: {}). This is only ever a request — see flowd's config.yaml's \
                 'capability_grants' on the node that runs it.",
                known_capability_names()
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_names_are_accepted_and_unknown_ones_are_refused_by_name() {
        assert!(is_known_capability("network"));
        assert!(is_known_capability("image"));
        assert!(is_known_capability("docker_arg"));
        assert!(is_known_capability("nested_containers"));
        assert!(!is_known_capability("telepathy"));
    }

    #[test]
    fn validate_names_names_the_step_and_the_unknown_capability() {
        let err =
            validate_names(&["telepathy".to_string()], "flow.yaml", Some("fetch")).unwrap_err();
        assert!(err.contains("fetch"), "{}", err);
        assert!(err.contains("telepathy"), "{}", err);
        assert!(err.contains("flowd's config.yaml"), "{}", err);
        assert!(!err.contains("/etc/"), "{}", err);
    }

    #[test]
    fn validate_names_passes_every_known_name() {
        assert!(validate_names(
            &[
                "network".to_string(),
                "image".to_string(),
                "docker_arg".to_string(),
                "nested_containers".to_string()
            ],
            "flow.yaml",
            None
        )
        .is_ok());
    }
}
