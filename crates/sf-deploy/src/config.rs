//! Target configuration for Superfield deploy tooling.
//!
//! A [`TargetConfig`] describes where and how to ship a build. It is the
//! primary input to [`crate::deploy()`] and is validated before any I/O
//! occurs.
//!
//! # Configuration fields
//!
//! | Field      | Required | Description                                      |
//! |------------|----------|--------------------------------------------------|
//! | `name`     | yes      | Logical target name, e.g. `"prod"` or `"staging"`|
//! | `kind`     | yes      | Target type (see [`TargetKind`])                 |
//! | `host`     | for SSH  | Hostname or IP of the remote host                |
//! | `user`     | for SSH  | SSH login user                                   |
//! | `dest_dir` | for SSH  | Remote directory where the artefact is placed    |
//!
//! Superfield does not target Kubernetes. A config whose `kind` is
//! `"kubernetes"` is refused when it is parsed. See the buy-versus-build
//! procedure in `docs/engineering-strategy.md` section 3, step 6.

use crate::DeployError;
use serde::{Deserialize, Deserializer, Serialize};

/// The type of target that will receive the build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    /// Ship via SSH (scp + remote exec). Used for bare-metal and VPS targets.
    Ssh,
    /// In-memory stub used in integration tests — no real I/O.
    Stub,
}

impl TargetKind {
    /// The `kind` values a target config may name.
    pub const SUPPORTED: &'static [&'static str] = &["ssh", "stub"];

    /// Parse a `kind` value. Any value outside [`TargetKind::SUPPORTED`] is
    /// refused with a message that lists the supported targets.
    pub fn parse(value: &str) -> Result<Self, String> {
        let supported = Self::SUPPORTED.join(", ");
        match value {
            "ssh" => Ok(Self::Ssh),
            "stub" => Ok(Self::Stub),
            "kubernetes" => Err(format!(
                "target kind 'kubernetes' is not supported. \
                 Superfield does not target Kubernetes. \
                 Supported targets: {supported}."
            )),
            other => Err(format!(
                "target kind '{other}' is not supported. Supported targets: {supported}."
            )),
        }
    }
}

impl<'de> Deserialize<'de> for TargetKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Self::parse(&value).map_err(serde::de::Error::custom)
    }
}

/// Full configuration for a single deploy target.
///
/// Constructed from TOML/JSON config files or from the CLI `deploy` subcommand.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TargetConfig {
    /// Logical name for this target (e.g. `"prod"`, `"staging"`).
    pub name: String,
    /// Transport type.
    pub kind: TargetKind,

    // SSH-specific fields.
    /// Remote hostname or IP (required for [`TargetKind::Ssh`]).
    pub host: Option<String>,
    /// SSH login user (required for [`TargetKind::Ssh`]).
    pub user: Option<String>,
    /// Remote destination directory (required for [`TargetKind::Ssh`]).
    pub dest_dir: Option<String>,
}

impl TargetConfig {
    /// Construct a minimal stub target config for testing.
    pub fn stub(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            kind: TargetKind::Stub,
            host: None,
            user: None,
            dest_dir: None,
        }
    }

    /// Validate the configuration, returning [`DeployError::InvalidConfig`]
    /// if any required field for the chosen [`TargetKind`] is missing or empty.
    ///
    /// This is the single authoritative validation gate; [`crate::deploy()`]
    /// calls it before performing any I/O.
    pub fn validate(&self) -> Result<(), DeployError> {
        if self.name.trim().is_empty() {
            return Err(DeployError::InvalidConfig(
                "target name must not be empty".into(),
            ));
        }

        match self.kind {
            TargetKind::Ssh => {
                require_field(&self.host, "host", &self.name)?;
                require_field(&self.user, "user", &self.name)?;
                require_field(&self.dest_dir, "dest_dir", &self.name)?;
            }
            TargetKind::Stub => {
                // Stub requires no extra fields — used in tests.
            }
        }

        Ok(())
    }
}

/// Helper: return `Err(InvalidConfig)` when a required `Option<String>` field
/// is `None` or empty.
fn require_field(
    field: &Option<String>,
    field_name: &str,
    target_name: &str,
) -> Result<(), DeployError> {
    match field {
        Some(v) if !v.trim().is_empty() => Ok(()),
        _ => Err(DeployError::InvalidConfig(format!(
            "target '{}': '{}' is required for this target kind",
            target_name, field_name
        ))),
    }
}

// ── Unit tests ─────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn ssh_config(
        name: &str,
        host: Option<&str>,
        user: Option<&str>,
        dest_dir: Option<&str>,
    ) -> TargetConfig {
        TargetConfig {
            name: name.to_string(),
            kind: TargetKind::Ssh,
            host: host.map(str::to_string),
            user: user.map(str::to_string),
            dest_dir: dest_dir.map(str::to_string),
        }
    }

    #[test]
    fn stub_validates_ok() {
        TargetConfig::stub("test").validate().unwrap();
    }

    #[test]
    fn empty_name_fails() {
        let cfg = TargetConfig::stub("  ");
        let err = cfg.validate().unwrap_err();
        assert!(matches!(err, DeployError::InvalidConfig(_)));
    }

    #[test]
    fn ssh_all_fields_ok() {
        ssh_config(
            "prod",
            Some("10.0.0.1"),
            Some("deploy"),
            Some("/opt/superfield"),
        )
        .validate()
        .unwrap();
    }

    #[test]
    fn ssh_missing_host_fails() {
        let err = ssh_config("prod", None, Some("deploy"), Some("/opt/superfield"))
            .validate()
            .unwrap_err();
        assert!(matches!(err, DeployError::InvalidConfig(_)));
    }

    #[test]
    fn ssh_missing_user_fails() {
        let err = ssh_config("prod", Some("10.0.0.1"), None, Some("/opt/superfield"))
            .validate()
            .unwrap_err();
        assert!(matches!(err, DeployError::InvalidConfig(_)));
    }

    #[test]
    fn ssh_missing_dest_dir_fails() {
        let err = ssh_config("prod", Some("10.0.0.1"), Some("deploy"), None)
            .validate()
            .unwrap_err();
        assert!(matches!(err, DeployError::InvalidConfig(_)));
    }

    #[test]
    fn ssh_empty_host_fails() {
        let err = ssh_config("prod", Some("  "), Some("deploy"), Some("/opt/superfield"))
            .validate()
            .unwrap_err();
        assert!(matches!(err, DeployError::InvalidConfig(_)));
    }

    #[test]
    fn supported_kinds_parse() {
        for kind in TargetKind::SUPPORTED {
            let parsed: TargetKind = serde_json::from_str(&format!("\"{kind}\"")).unwrap();
            assert_eq!(
                serde_json::to_string(&parsed).unwrap(),
                format!("\"{kind}\"")
            );
        }
    }

    #[test]
    fn kubernetes_kind_is_refused() {
        let err = serde_json::from_str::<TargetKind>("\"kubernetes\"").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("'kubernetes' is not supported"), "{msg}");
        assert!(msg.contains("Supported targets: ssh, stub"), "{msg}");
    }

    #[test]
    fn unknown_kind_is_refused() {
        let err = serde_json::from_str::<TargetKind>("\"nomad\"").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("'nomad' is not supported"), "{msg}");
        assert!(msg.contains("Supported targets: ssh, stub"), "{msg}");
    }
}
