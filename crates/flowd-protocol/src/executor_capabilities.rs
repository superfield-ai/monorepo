//! Executor capability advertisement: which workflow grammar versions an
//! executor can run (`workflow-version-envelope`).  A workflow with no
//! `format_version:` is the legacy grammar, which every executor runs.

use serde::{Deserialize, Serialize};

/// Workflow `format_version:` values this build executes.  `forge-flow`'s
/// parser keeps its own list; `forge-ci` tests that the two agree.
pub const SUPPORTED_WORKFLOW_FORMAT_VERSIONS: &[u32] = &[1];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutorCapabilities {
    /// Supported `format_version:` values, ascending.
    pub workflow_format_versions: Vec<u32>,
}

impl ExecutorCapabilities {
    /// What this build advertises.
    pub fn current() -> Self {
        ExecutorCapabilities {
            workflow_format_versions: SUPPORTED_WORKFLOW_FORMAT_VERSIONS.to_vec(),
        }
    }

    /// `None` is the legacy grammar and is always supported.
    pub fn supports_workflow_version(&self, version: Option<u32>) -> bool {
        version.is_none_or(|v| self.workflow_format_versions.contains(&v))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_is_always_supported_and_unknown_versions_are_not() {
        let caps = ExecutorCapabilities::current();
        assert!(caps.supports_workflow_version(None));
        assert!(caps.supports_workflow_version(Some(1)));
        assert!(!caps.supports_workflow_version(Some(2)));
        let json = serde_json::to_string(&caps).unwrap();
        assert_eq!(json, r#"{"workflow_format_versions":[1]}"#);
    }
}
