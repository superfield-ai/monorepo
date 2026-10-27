//! `ctl-registry-descriptor-transport`: wire types and constants for
//! obtaining an authorized content-verified descriptor with open file
//! descriptor passing over Unix socket.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::PathBuf;

/// Request kind for obtaining an authorized content-verified descriptor with open
/// file descriptor passing over Unix socket.
pub const REGISTRY_DESCRIBE_KIND: &str = "registry_describe";

/// Wire grant for [`RegistryDescribeRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryDescribeGrant {
    pub id: String,
    pub repositories: BTreeSet<String>,
    pub expires_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offline_until: Option<u64>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub warm_roots: BTreeSet<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
}

/// Request to flowd's local descriptor transport.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegistryDescribeRequest {
    pub protocol: u32,
    /// Always [`REGISTRY_DESCRIBE_KIND`].
    pub kind: String,
    pub repository: String,
    pub descriptor_kind: String,
    pub digest: String,
    pub policy_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warm_root: Option<PathBuf>,
    pub grant: RegistryDescribeGrant,
    /// Caller-supplied principal; server validates this against authenticated peer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_principal: Option<String>,
    /// Defeat run: if set, server bypasses repository reachability.
    #[serde(default)]
    pub defeat_bypass_reachability: bool,
    /// Defeat run: if set, server trusts caller_principal over SO_PEERCRED.
    #[serde(default)]
    pub defeat_trust_caller_principal: bool,
}

/// flowd's answer to [`RegistryDescribeRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "descriptor", rename_all = "snake_case")]
pub enum RegistryDescribeResponse {
    Described {
        repository: String,
        kind: String,
        digest: String,
        media_type: String,
        size: u64,
        policy_revision: u64,
        grant_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        warm_root: Option<PathBuf>,
    },
    Refused {
        reason: String,
    },
    Error {
        error_kind: String,
        message: String,
    },
}
