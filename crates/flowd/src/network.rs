//! Network egress grants (`flowd-network-egress`, `docs/technical/daemon.md`
//! §5.1/§6.3): what a granted `network` capability now additionally
//! requires, and what it means once granted.
//!
//! ## Why `network` alone stopped being enough
//!
//! Before this feature, `capability::resolve`'s `network` capability was a
//! bare boolean gate: granted, `apply_granted_capabilities` flipped
//! `cfg.network` from `"none"` to `"bridge"`, docker's own default network
//! with full outbound NAT to the open internet. That is the same
//! all-or-nothing shape the (already-merged) secrets work rejected for
//! credentials — "worth granting broadly, low blast radius if wrong" is not
//! true of network the way it is true of, say, `image`. This module is what
//! closes that gap: a `network` grant now additionally requires a matching
//! [`NetworkGrant`], naming which operator-provisioned egress-only docker
//! network and forward proxy this step's container actually gets, not
//! unrestricted `bridge`. See `docs/technical/flowd.md`'s "Network egress"
//! section for the full design rationale (SNI-based allowlisting, why the
//! proxy is bring-your-own operator infrastructure, the open questions this
//! module deliberately does not solve).
//!
//! ## What this module does not do
//!
//! `allow` is documentary only — printed back to an operator reading their
//! own config, never checked against the proxy's real ACL (that gap is
//! named, not closed, in `docs/technical/flowd.md`'s Open Questions). This
//! module also never starts, configures, or reaches into a proxy process:
//! flowd only names it (`NetworkGrant::proxy`) and refuses without a
//! matching grant — the egress network and the proxy are both host
//! infrastructure an operator provisions out of band, exactly like `docker`
//! itself (`forge_sandbox::refuse_without_docker`'s same posture).

use serde::{Deserialize, Serialize};

/// One operator-configured network grant — `/etc/flowd/config.yaml`'s
/// `network_grants` (`docs/technical/daemon.md` §5.1). Required, in addition
/// to a `network` `CapabilityGrant`, before a step's `network` request is
/// granted anything at all.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkGrant {
    /// The step id this grant applies to; empty grants it to every step —
    /// the same wildcard convention `CapabilityGrant::step` uses.
    #[serde(default)]
    pub step: String,
    /// The forward proxy this step's container's `HTTP_PROXY`/`HTTPS_PROXY`
    /// are set to, e.g. `"http://forgectl-egress-proxy:3128"`.
    pub proxy: String,
    /// Documentary only: what `proxy` is configured to allow, for an
    /// operator reading their own config back. Never enforced by flowd or by
    /// anything in this crate — the proxy's own ACL is the only thing that
    /// actually decides what a connection may reach.
    #[serde(default)]
    pub allow: Vec<String>,
}

impl NetworkGrant {
    fn matches(&self, step_id: &str) -> bool {
        self.step.is_empty() || self.step == step_id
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
pub fn resolve<'a>(step_id: &str, grants: &'a [NetworkGrant]) -> Result<&'a NetworkGrant, String> {
    grants.iter().find(|g| g.matches(step_id)).ok_or_else(|| {
        format!(
            "step '{step_id}' was granted capability 'network', but no matching NetworkGrant \
             exists in /etc/flowd/config.yaml's network_grants: a bare 'network' grant is no \
             longer sufficient on its own (docs/technical/daemon.md \u{a7}5.1).\n  Add:\n    \
             network_grants:\n      - step: {step_id}\n        proxy: \
             \"http://<operator-proxy-host>:3128\"\n        allow: [\"<destination>\"]\n  (drop \
             the 'step' line, or leave it empty, to grant the egress network to every step \
             rather than only '{step_id}')"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_global_grant_with_an_empty_step_covers_every_step() {
        let grants = vec![NetworkGrant {
            step: String::new(),
            proxy: "http://proxy:3128".to_string(),
            allow: vec![],
        }];
        assert!(resolve("fetch", &grants).is_ok());
        assert!(resolve("anything-else", &grants).is_ok());
    }

    #[test]
    fn a_step_scoped_grant_does_not_leak_to_a_different_step() {
        let grants = vec![NetworkGrant {
            step: "fetch".to_string(),
            proxy: "http://proxy:3128".to_string(),
            allow: vec![],
        }];
        assert!(resolve("fetch", &grants).is_ok());
        let err = resolve("other", &grants).unwrap_err();
        assert!(err.contains("other"), "{}", err);
    }

    #[test]
    fn no_matching_grant_names_network_grants_not_capability_grants() {
        let err = resolve("fetch", &[]).unwrap_err();
        assert!(err.contains("fetch"), "{}", err);
        assert!(err.contains("network_grants"), "{}", err);
        assert!(
            err.contains("/etc/flowd/config.yaml"),
            "the fix must name flowd's own config file: {}",
            err
        );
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
            step: "publish".to_string(),
            proxy: "http://proxy:3129".to_string(),
            allow: vec!["registry.npmjs.org".to_string()],
        }];
        let err = resolve("fetch", &grants).unwrap_err();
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
        assert_eq!(grants[0].proxy, "http://forgectl-egress-proxy:3128");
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
}
