//! Network egress grants (`flowd-network-egress`, extended by
//! `flowd-network-egress-self-provisioned`; `docs/technical/daemon.md`
//! §5.1/§6.3): what a granted `network` capability now additionally
//! requires, and what it means once granted.
//!
//! ## Why `network` alone stopped being enough
//!
//! Before `flowd-network-egress`, `capability::resolve`'s `network`
//! capability was a bare boolean gate: granted, `apply_granted_capabilities`
//! flipped `cfg.network` from `"none"` to `"bridge"`, docker's own default
//! network with full outbound NAT to the open internet. That is the same
//! all-or-nothing shape the (already-merged) secrets work rejected for
//! credentials — "worth granting broadly, low blast radius if wrong" is not
//! true of network the way it is true of, say, `image`. This module is what
//! closes that gap: a `network` grant now additionally requires a matching
//! [`NetworkGrant`], naming which egress-only docker network this step's
//! container actually gets, not unrestricted `bridge`. See
//! `docs/technical/flowd.md`'s "Network egress" section for the full design
//! rationale (SNI-based allowlisting, the open questions this module
//! deliberately does not solve).
//!
//! ## Self-provisioning (`flowd-network-egress-self-provisioned`)
//!
//! `proxy` used to be required — an operator's own bring-your-own forward
//! proxy, named literally. The operator has since directed the opposite
//! ("hosts should not require any specialized configuration"): `proxy` is
//! now optional. `None` (the default — an operator writing `allow:` with no
//! `proxy:` line at all) means "use flowd's own self-provisioned proxy"
//! (`crate::proxy`), which flowd starts and manages itself, dual-homed onto
//! `egress_network` and the host's own normal internet route (see
//! `crate::proxy`'s module doc for the reachability mechanism and why it was
//! chosen). `Some(url)` still means exactly what it always did: an
//! operator's own proxy, used as-is, untouched by this crate. `allow` also
//! changes meaning for the self-provisioned path: it is no longer
//! documentary-only there — `crate::proxy` renders every self-provisioning
//! grant's `allow` list into that proxy's own real, enforced SNI/Host
//! allowlist (`crate::proxy::self_provisioned_allowlist`). For an explicit
//! `proxy` override, `allow` remains exactly as documentary as before: an
//! operator's own proxy's ACL is the only thing that decides what a
//! connection may reach there, unchanged from `flowd-network-egress`.

use serde::{Deserialize, Serialize};

/// One operator-configured network grant — `/etc/flowd/config.yaml`'s
/// `network_grants` (`docs/technical/daemon.md` §5.1). Required, in addition
/// to a `network` `CapabilityGrant`, before a step's `network` request is
/// granted anything at all.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct NetworkGrant {
    /// The step id this grant applies to; empty grants it to every step —
    /// the same wildcard convention `CapabilityGrant::step` uses.
    #[serde(default)]
    pub step: String,
    /// The project this grant applies to, matched against the run
    /// request's project; empty grants it to every project, as before.
    /// Step ids repeat across projects (ctl's and monorepo's CI steps are
    /// both `ci`), so a grant meant for one project names it.
    #[serde(default)]
    pub project: String,
    /// An explicit bring-your-own forward proxy, e.g.
    /// `"http://forgectl-egress-proxy:3128"`. `None` (the default, and the
    /// common case as of `flowd-network-egress-self-provisioned`) means use
    /// flowd's own self-provisioned proxy instead — see this module's
    /// "Self-provisioning" doc section and `crate::proxy`.
    #[serde(default)]
    pub proxy: Option<String>,
    /// What destinations this grant allows. For the self-provisioned proxy
    /// (`proxy: None`), this is enforced — rendered into that proxy's own
    /// real SNI/Host allowlist (`crate::proxy::self_provisioned_allowlist`).
    /// For an explicit `proxy` override, this stays documentary only, as it
    /// always was: an operator's own proxy's ACL is the only thing that
    /// actually decides what that connection may reach.
    #[serde(default)]
    pub allow: Vec<String>,
    /// Hostnames from `allow` that may resolve to private, loopback,
    /// link-local or metadata addresses (`egress-policy-proxy`). Anything
    /// else resolving there is refused at connect time.
    #[serde(default)]
    pub allow_private: Vec<String>,
}

impl NetworkGrant {
    fn matches(&self, step_id: &str, project: &str) -> bool {
        (self.step.is_empty() || self.step == step_id)
            && (self.project.is_empty() || self.project == project)
    }
}

/// Find the [`NetworkGrant`] that applies to `step_id` among `grants`, or a
/// refusal naming exactly what is missing from `/etc/flowd/config.yaml` —
/// the same missing-grant shape `capability::resolve` already uses (name the
/// step, name what was asked for, name the exact stanza that would grant
/// it), applied to `network_grants` instead of `capability_grants`.
///
/// Called only when a step's `network` capability has *already* been
/// granted by `capability::resolve` (see `server::resolve_run_step`) — this
/// function answers a different, additional question: not "may this step
/// have network at all" but "which egress network and proxy does that
/// grant actually mean."
pub fn resolve<'a>(
    step_id: &str,
    grants: &'a [NetworkGrant],
    config: &std::path::Path,
) -> Result<&'a NetworkGrant, String> {
    resolve_for_project(step_id, "", grants, config)
}

/// [`resolve`] for a run of `project`: an entry naming a project applies
/// only to that project's runs; another project's run is refused by name.
pub fn resolve_for_project<'a>(
    step_id: &str,
    project: &str,
    grants: &'a [NetworkGrant],
    config: &std::path::Path,
) -> Result<&'a NetworkGrant, String> {
    if let Some(g) = grants.iter().find(|g| g.matches(step_id, project)) {
        return Ok(g);
    }
    let elsewhere: Vec<&str> = grants
        .iter()
        .filter(|g| (g.step.is_empty() || g.step == step_id) && !g.project.is_empty())
        .map(|g| g.project.as_str())
        .collect();
    if !elsewhere.is_empty() {
        return Err(format!(
            "step '{step_id}' of project '{project}' was granted capability 'network', but \
             this node's network_grants for step '{step_id}' apply only to project(s) {}. It is \
             refused for '{project}'.",
            elsewhere.join(", ")
        ));
    }
    // The stanza carries the project key for a project-scoped run, so the
    // operator's fix lands on the project that was refused.
    let project_line = if project.is_empty() {
        String::new()
    } else {
        format!("        project: {project}\n")
    };
    Err(format!(
        "step '{step_id}' was granted capability 'network', but no matching NetworkGrant \
         exists in {}'s network_grants: a bare 'network' grant is no longer sufficient on its \
         own (docs/technical/daemon.md \u{a7}5.1).\n  Add:\n    network_grants:\n      - step: \
         {step_id}\n{project_line}        proxy: \"http://<operator-proxy-host>:3128\"\n        \
         allow: [\"<destination>\"]\n  (drop the 'step' line, or leave it empty, to grant the \
         egress network to every step rather than only '{step_id}')",
        config.display()
    ))
}

/// The union of `allow` across every grant that uses the self-provisioned
/// proxy (`proxy: None`) — the ACL `crate::proxy` renders into that proxy's
/// own real SNI/Host allowlist. There is one self-provisioned proxy per
/// node, not one per step or per grant (`docs/technical/daemon.md` §13's
/// open question, carried unchanged: "one proxy per node ... unless a
/// future revision gives each distinct `NetworkGrant` policy its own proxy
/// instance") — so every step routed to it shares the same enforced
/// allowlist, the union of what every self-provisioning grant names.
/// Grants with an explicit `proxy` override are excluded: their `allow` is
/// documentary for their own bring-your-own proxy, never enforced by
/// flowd's proxy, which never sees that traffic at all.
/// Deduplicated (not that it matters for correctness — the allowlist check
/// is a `contains`, not a count — but it keeps a rendered/logged list
/// readable) and otherwise order-preserving.
pub fn self_provisioned_allowlist(grants: &[NetworkGrant]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut allowed = Vec::new();
    for grant in grants.iter().filter(|g| g.proxy.is_none()) {
        for host in &grant.allow {
            if seen.insert(host.clone()) {
                allowed.push(host.clone());
            }
        }
    }
    allowed
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The config a test daemon is said to have loaded (a user layout).
    const LOADED: &str = "/home/u/.config/flowd/config.yaml";

    #[test]
    fn a_global_grant_with_an_empty_step_covers_every_step() {
        let grants = vec![NetworkGrant {
            project: String::new(),
            step: String::new(),
            proxy: Some("http://proxy:3128".to_string()),
            allow: vec![],
            ..Default::default()
        }];
        assert!(resolve("fetch", &grants, std::path::Path::new(LOADED)).is_ok());
        assert!(resolve("anything-else", &grants, std::path::Path::new(LOADED)).is_ok());
    }

    #[test]
    fn a_step_scoped_grant_does_not_leak_to_a_different_step() {
        let grants = vec![NetworkGrant {
            project: String::new(),
            step: "fetch".to_string(),
            proxy: Some("http://proxy:3128".to_string()),
            allow: vec![],
            ..Default::default()
        }];
        assert!(resolve("fetch", &grants, std::path::Path::new(LOADED)).is_ok());
        let err = resolve("other", &grants, std::path::Path::new(LOADED)).unwrap_err();
        assert!(err.contains("other"), "{}", err);
    }

    #[test]
    fn no_matching_grant_names_network_grants_not_capability_grants() {
        let err = resolve("fetch", &[], std::path::Path::new(LOADED)).unwrap_err();
        assert!(err.contains("fetch"), "{}", err);
        assert!(err.contains("network_grants"), "{}", err);
        assert!(
            err.contains(LOADED),
            "the fix must name the config file flowd loaded: {}",
            err
        );
        assert!(!err.contains("/etc/flowd"), "{}", err);
        // Distinguishes this refusal from `capability::resolve`'s own
        // missing-grant message, which never mentions `network_grants` —
        // pinning this is what makes a defeat run (deleting this module's
        // own check) fail visibly rather than passing vacuously against
        // some other refusal that happens to also contain "network".
        assert!(
            !err.contains("capability_grants"),
            "must not be confused with the capability-grant refusal: {}",
            err
        );
    }

    #[test]
    fn a_present_but_non_matching_step_scoped_grant_still_refuses_by_name() {
        let grants = vec![NetworkGrant {
            project: String::new(),
            step: "publish".to_string(),
            proxy: Some("http://proxy:3129".to_string()),
            allow: vec!["registry.npmjs.org".to_string()],
            ..Default::default()
        }];
        let err = resolve("fetch", &grants, std::path::Path::new(LOADED)).unwrap_err();
        assert!(err.contains("fetch"), "{}", err);
        assert!(err.contains("network_grants"), "{}", err);
    }

    #[test]
    fn config_yaml_network_grants_shape_matches_daemon_md_section_5_1() {
        let yaml = r#"
- step: ""
  proxy: "http://forgectl-egress-proxy:3128"
  allow: ["index.crates.io", "static.crates.io"]
- step: publish
  proxy: "http://forgectl-egress-proxy:3129"
  allow: ["registry.npmjs.org"]
"#;
        let grants: Vec<NetworkGrant> = serde_saphyr::from_str(yaml).unwrap();
        assert_eq!(grants.len(), 2);
        assert_eq!(grants[0].step, "");
        assert_eq!(
            grants[0].proxy,
            Some("http://forgectl-egress-proxy:3128".to_string())
        );
        assert_eq!(
            grants[0].allow,
            vec![
                "index.crates.io".to_string(),
                "static.crates.io".to_string()
            ]
        );
        assert_eq!(grants[1].step, "publish");
    }

    #[test]
    fn allow_and_step_default_when_absent() {
        let grants: Vec<NetworkGrant> =
            serde_saphyr::from_str("- proxy: \"http://proxy:3128\"\n").unwrap();
        assert_eq!(grants.len(), 1);
        assert_eq!(grants[0].step, "");
        assert!(grants[0].allow.is_empty());
    }

    /// `flowd-network-egress-self-provisioned`: `proxy` is now optional —
    /// an operator writing only `allow:` (no `proxy:` line at all) gets
    /// `None`, meaning "use flowd's own self-provisioned proxy" (this
    /// module's "Self-provisioning" doc section) rather than a load error or
    /// an accidental empty-string proxy URL.
    #[test]
    fn proxy_defaults_to_none_meaning_self_provisioned() {
        let grants: Vec<NetworkGrant> =
            serde_saphyr::from_str("- step: \"\"\n  allow: [\"index.crates.io\"]\n").unwrap();
        assert_eq!(grants.len(), 1);
        assert_eq!(grants[0].proxy, None);
        assert_eq!(grants[0].allow, vec!["index.crates.io".to_string()]);
    }

    /// An explicit bring-your-own `proxy:` still parses to `Some` — the
    /// override path (criterion 4) is not merely "not broken", it round
    /// trips exactly the string the operator wrote.
    #[test]
    fn an_explicit_proxy_parses_to_some() {
        let grants: Vec<NetworkGrant> =
            serde_saphyr::from_str("- step: \"\"\n  proxy: \"http://my-proxy:3128\"\n").unwrap();
        assert_eq!(grants[0].proxy, Some("http://my-proxy:3128".to_string()));
    }

    #[test]
    fn self_provisioned_allowlist_unions_every_grant_with_no_explicit_proxy() {
        let grants = vec![
            NetworkGrant {
                project: String::new(),
                step: "fetch".to_string(),
                proxy: None,
                allow: vec!["index.crates.io".to_string()],
                ..Default::default()
            },
            NetworkGrant {
                project: String::new(),
                step: "publish".to_string(),
                proxy: None,
                allow: vec![
                    "registry.npmjs.org".to_string(),
                    "index.crates.io".to_string(),
                ],
                ..Default::default()
            },
            NetworkGrant {
                project: String::new(),
                step: "custom".to_string(),
                proxy: Some("http://operator-proxy:3128".to_string()),
                allow: vec!["should-not-appear.example".to_string()],
                ..Default::default()
            },
        ];
        let mut allowed = self_provisioned_allowlist(&grants);
        allowed.sort();
        assert_eq!(
            allowed,
            vec![
                "index.crates.io".to_string(),
                "registry.npmjs.org".to_string()
            ]
        );
    }
}

#[cfg(test)]
mod project_tests {
    /// The config a test daemon is said to have loaded (a user layout).
    const LOADED: &str = "/home/u/.config/flowd/config.yaml";
    use super::{resolve_for_project, NetworkGrant};

    fn ci_grant(project: &str) -> NetworkGrant {
        NetworkGrant {
            step: "ci".to_string(),
            project: project.to_string(),
            proxy: None,
            allow: vec!["index.crates.io".to_string()],
            allow_private: vec![],
        }
    }

    #[test]
    fn a_network_grant_scoped_to_ctl_refuses_a_monorepo_ci_run_by_name() {
        let grants = vec![ci_grant("ctl")];
        let err = resolve_for_project("ci", "monorepo", &grants, std::path::Path::new(LOADED))
            .unwrap_err();
        assert!(
            err.contains("'monorepo'") && err.contains("only to project(s) ctl"),
            "{err}"
        );
    }

    #[test]
    fn a_network_grant_scoped_to_ctl_reaches_the_ctl_ci_run() {
        let grants = vec![ci_grant("ctl")];
        let g = resolve_for_project("ci", "ctl", &grants, std::path::Path::new(LOADED))
            .expect("ctl's ci step");
        assert_eq!(g.project, "ctl");
    }

    #[test]
    fn an_unscoped_network_grant_keeps_reaching_every_project() {
        let grants = vec![ci_grant("")];
        assert!(
            resolve_for_project("ci", "monorepo", &grants, std::path::Path::new(LOADED)).is_ok()
        );
        assert!(resolve_for_project("ci", "ctl", &grants, std::path::Path::new(LOADED)).is_ok());
    }
}
