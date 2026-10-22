//! `egress_enforcement`: the one global switch for how a self-provisioned
//! network grant (`network_grants` entry with no `proxy:`) is confined.
//!
//! - `shared_proxy` (the default): one shared proxy with the union
//!   allowlist, exactly as before this setting existed. No firewall rules.
//! - `policy_proxy` (opt-in): one proxy listener per egress policy digest,
//!   firewall rules per container, and refusals when they cannot be
//!   installed. Needs iptables rights for flowd's uid.
//!
//! Any other value fails config load with a message naming the key.

use serde::{Deserialize, Deserializer};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EgressEnforcement {
    #[default]
    SharedProxy,
    PolicyProxy,
}

impl EgressEnforcement {
    pub const KEY: &'static str = "egress_enforcement";

    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "shared_proxy" => Ok(EgressEnforcement::SharedProxy),
            "policy_proxy" => Ok(EgressEnforcement::PolicyProxy),
            other => Err(format!(
                "{}: {other:?} is not valid; use `shared_proxy` (default) or `policy_proxy`",
                Self::KEY
            )),
        }
    }

    pub fn is_policy_proxy(self) -> bool {
        self == EgressEnforcement::PolicyProxy
    }
}

impl<'de> Deserialize<'de> for EgressEnforcement {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Self::parse(&s).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_shared_proxy_and_bad_values_name_the_key() {
        assert_eq!(EgressEnforcement::default(), EgressEnforcement::SharedProxy);
        assert_eq!(
            EgressEnforcement::parse("policy_proxy"),
            Ok(EgressEnforcement::PolicyProxy)
        );
        let e = EgressEnforcement::parse("strict").unwrap_err();
        assert!(e.contains("egress_enforcement"), "{e}");
    }

    fn load(yaml: &str) -> Result<crate::config::FlowdConfig, String> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(&path, yaml).unwrap();
        crate::config::load_flowd_config(&path)
    }

    #[test]
    fn a_config_that_sets_nothing_new_is_shared_proxy() {
        let c = load("network_grants:\n  - allow: [\"a.test\"]\n").unwrap();
        assert_eq!(c.egress_enforcement, EgressEnforcement::SharedProxy);
        let c = load("egress_enforcement: policy_proxy\n").unwrap();
        assert!(c.egress_enforcement.is_policy_proxy());
    }

    #[test]
    fn an_invalid_value_fails_config_load_naming_the_key() {
        let e = load("egress_enforcement: strict\n").unwrap_err();
        assert!(e.contains("egress_enforcement"), "{e}");
    }
}
