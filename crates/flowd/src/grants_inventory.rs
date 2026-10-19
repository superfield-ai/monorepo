//! `grant-inventory`: a local, read-only admin listing of what grants this
//! node holds, so an operator need not read `config.yaml` and `policy.yaml`.
//!
//! Served over the unix socket as the `grants_list` request kind. Each row
//! carries a stable grant id, the capability or secret *reference name*, the
//! project scope, the expiry and the policy generation. Nothing that could
//! be a secret or key material is ever copied into a row: a secret grant
//! shows only its reference name and the *kind* of its source (never the file
//! path, nor the environment variable's value), a `docker_arg` grant shows
//! only the flag (never the value after `=`), an `image` grant has any
//! `user:pass@` prefix stripped, and a network grant never shows a proxy URL
//! (which may carry credentials). The listing is built by projecting each
//! grant onto [`GrantEntry`]'s fixed fields, so a new secret-bearing field
//! on a grant type cannot leak by omission.
//!
//! Authority: the peer must be root or flowd's own uid. In session-routed
//! mode a session token authorized for `grants.list` is required as well, the
//! same way `gate` refuses a bare uid there.

use crate::capability::{CapabilityGrant, ContainerCapability};
use crate::network::NetworkGrant;
use crate::policy::PolicyEntry;
use crate::secrets::{SecretGrant, SecretSource};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// The request kind on the shared framed-JSON socket.
pub const KIND: &str = "grants_list";

/// What a `grants_list` request carries.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GrantsListRequest {
    pub protocol: u32,
    /// Always `"grants_list"`.
    pub kind: String,
    #[serde(default)]
    pub session_token: Option<String>,
}

/// One listed grant. Only these fields exist, so nothing else can be shown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantEntry {
    pub id: String,
    /// `capability`, `network`, `secret` or `gate`.
    pub kind: String,
    /// The capability name, secret reference name, or gate command list.
    pub name: String,
    /// Project scope; `*` means every project (node-wide).
    pub project: String,
    /// Step scope; empty means every step.
    pub step: String,
    /// RFC3339 expiry; absent means the grant never expires.
    pub expires_at: Option<String>,
    pub policy_generation: String,
    /// Non-secret qualifier (source kind, destinations, uid, features).
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GrantsListResponse {
    Refused {
        reason: String,
    },
    Done {
        policy_generation: String,
        grants: Vec<GrantEntry>,
    },
    Error {
        error_kind: String,
        message: String,
    },
}

/// The policy generation: the digest of `policy.yaml`'s exact bytes, so any
/// edit moves it. `none` when the file is absent or unreadable.
pub fn policy_generation(policy_path: Option<&Path>) -> String {
    match policy_path.and_then(|p| std::fs::read_to_string(p).ok()) {
        Some(text) => forge_flowd_protocol::jcs::digest(&text),
        None => "none".to_string(),
    }
}

/// Whether `uid` may list grants: only the daemon's own uid. Root is not
/// special here, so a non-root install is governed exactly like a root one.
pub fn is_admin_peer(uid: u32) -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    uid == unsafe { libc::geteuid() }
}

/// Strip `user:pass@` userinfo from anything URL-shaped.
fn strip_userinfo(s: &str) -> String {
    match (s.find("://"), s.find('@')) {
        (Some(scheme), Some(at)) if at > scheme => {
            format!("{}{}", &s[..scheme + 3], &s[at + 1..])
        }
        _ => match s.find('@') {
            Some(at) if !s[..at].contains('/') => s[at + 1..].to_string(),
            _ => s.to_string(),
        },
    }
}

fn capability_row(g: &CapabilityGrant) -> (String, String) {
    match &g.capability {
        ContainerCapability::Image(image) => (
            "image".to_string(),
            format!("image {}", strip_userinfo(image)),
        ),
        ContainerCapability::DockerArg(arg) => {
            let flag = arg.split(['=', ' ']).next().unwrap_or("");
            ("docker_arg".to_string(), format!("flag {flag}"))
        }
        other => (other.as_str().to_string(), String::new()),
    }
}

/// Build the inventory. `policy_path` supplies the generation; `policy`
/// supplies the gate grants (and their expiry).
pub fn build_inventory(
    capability_grants: &[CapabilityGrant],
    network_grants: &[NetworkGrant],
    secret_grants: &[SecretGrant],
    policy: &[PolicyEntry],
    policy_path: Option<&Path>,
) -> (String, Vec<GrantEntry>) {
    let generation = policy_generation(policy_path);
    let mut rows: Vec<GrantEntry> = Vec::new();
    let mut push = |kind: &str,
                    name: String,
                    project: String,
                    step: String,
                    expires_at: Option<String>,
                    detail: String| {
        // The id commits to scope fields only (never a secret); a duplicate
        // definition gets a numeric suffix so ids stay unique.
        let digest = forge_flowd_protocol::jcs::digest(&format!(
            "{kind}\u{1f}{name}\u{1f}{project}\u{1f}{step}\u{1f}{detail}"
        ));
        let base = format!("{kind}-{}", &digest["sha256:".len().."sha256:".len() + 12]);
        let dupes = rows.iter().filter(|r| r.id.starts_with(&base)).count();
        let id = if dupes == 0 {
            base
        } else {
            format!("{base}-{}", dupes + 1)
        };
        rows.push(GrantEntry {
            id,
            kind: kind.to_string(),
            name,
            project,
            step,
            expires_at,
            policy_generation: generation.clone(),
            detail,
        });
    };
    for g in capability_grants {
        let (name, detail) = capability_row(g);
        push(
            "capability",
            name,
            "*".to_string(),
            g.step.clone(),
            g.expires_at.clone(),
            detail,
        );
    }
    for g in network_grants {
        let mode = if g.proxy.is_some() {
            "explicit proxy"
        } else {
            "self-provisioned proxy"
        };
        push(
            "network",
            "network".to_string(),
            "*".to_string(),
            g.step.clone(),
            None,
            format!("{mode}; allow [{}]", g.allow.join(", ")),
        );
    }
    for g in secret_grants {
        let source = match g.source {
            SecretSource::File { .. } => "file",
            SecretSource::EnvVar { .. } => "env_var",
        };
        push(
            "secret",
            g.name.clone(),
            g.project.clone(),
            g.step.clone(),
            g.expires_at.clone(),
            format!("source {source}"),
        );
    }
    for e in policy {
        push(
            "gate",
            e.commands.join(","),
            e.project.clone(),
            String::new(),
            e.expires_at.clone(),
            format!("uid {}; features [{}]", e.uid, e.features.join(", ")),
        );
    }
    (generation, rows)
}

/// Render rows as an aligned table for the operator.
pub fn render_table(generation: &str, rows: &[GrantEntry]) -> String {
    let mut out = format!("policy generation: {generation}\n");
    out.push_str("ID\tKIND\tNAME\tPROJECT\tSTEP\tEXPIRES\tDETAIL\n");
    for r in rows {
        out.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
            r.id,
            r.kind,
            r.name,
            r.project,
            if r.step.is_empty() { "*" } else { &r.step },
            r.expires_at.as_deref().unwrap_or("never"),
            r.detail
        ));
    }
    out
}

/// Client half: ask a running flowd for its grant inventory.
pub fn fetch(socket: &Path, session_token: Option<String>) -> Result<GrantsListResponse, String> {
    use forge_core::bound::wire;
    let mut stream = forge_uds::connect(socket)
        .map_err(|e| format!("cannot reach flowd at {}: {e}", socket.display()))?;
    let request = GrantsListRequest {
        protocol: wire::PROTOCOL_VERSION,
        kind: KIND.to_string(),
        session_token,
    };
    let payload = serde_json::to_vec(&request).map_err(|e| e.to_string())?;
    wire::write_frame(&mut stream, &payload).map_err(|e| e.to_string())?;
    let bytes = wire::read_frame(&mut stream).map_err(|e| e.to_string())?;
    serde_json::from_slice(&bytes).map_err(|e| format!("unreadable response: {e}"))
}

/// Answer one request. `authorized_session` is `None` outside session-routed
/// mode, otherwise whether the presented token authorized `grants.list`.
pub fn resolve(
    uid: u32,
    authorized_session: Option<bool>,
    grants: &crate::server::NodeGrants,
    gate_ctx: &crate::gate::GateContext,
) -> GrantsListResponse {
    if !is_admin_peer(uid) {
        return GrantsListResponse::Refused {
            reason: format!(
                "refused: uid {uid} is not a local administrator; listing grants needs the daemon's own uid"
            ),
        };
    }
    if authorized_session == Some(false) {
        return GrantsListResponse::Refused {
            reason: "refused: missing or invalid session token: legacy listener is operating in session_routed mode; UID alone provides no authority".to_string(),
        };
    }
    let (policy_generation, grants) = build_inventory(
        &grants.capability_grants,
        &grants.network_grants,
        &grants.secret_grants,
        &gate_ctx.policy,
        gate_ctx.policy_path.as_deref(),
    );
    GrantsListResponse::Done {
        policy_generation,
        grants,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capability::ContainerCapability;

    #[test]
    fn capability_and_secret_rows_show_their_expiry_and_default_to_never() {
        let caps = vec![
            CapabilityGrant {
                project: String::new(),
                capability: ContainerCapability::Network,
                step: String::new(),
                expires_at: Some("2031-02-03T04:05:06Z".to_string()),
            },
            CapabilityGrant {
                project: String::new(),
                capability: ContainerCapability::NestedContainers,
                step: String::new(),
                expires_at: None,
            },
        ];
        let secrets = vec![SecretGrant {
            name: "tok".to_string(),
            step: String::new(),
            project: "*".to_string(),
            source: SecretSource::EnvVar {
                env_var: "X".to_string(),
            },
            expires_at: Some("2032-01-01T00:00:00Z".to_string()),
        }];
        let (_, rows) = build_inventory(&caps, &[], &secrets, &[], None);
        assert_eq!(rows[0].expires_at.as_deref(), Some("2031-02-03T04:05:06Z"));
        assert_eq!(rows[1].expires_at, None);
        assert_eq!(rows[2].expires_at.as_deref(), Some("2032-01-01T00:00:00Z"));
        let table = render_table("G", &rows);
        assert!(table.contains("2031-02-03T04:05:06Z"), "{table}");
        assert!(table.contains("2032-01-01T00:00:00Z"), "{table}");
        assert!(table.contains("never"), "{table}");
    }

    #[test]
    fn expires_at_parses_from_operator_config_yaml() {
        let config: crate::config::FlowdConfig = serde_saphyr::from_str(
            "capability_grants:\n  - capability: network\n    expires_at: 2031-02-03T04:05:06Z\n  - capability: nested_containers\nsecret_grants:\n  - name: t\n    project: \"*\"\n    source: { env_var: X }\n    expires_at: 2032-01-01T00:00:00Z\n",
        )
        .unwrap();
        assert_eq!(
            config.capability_grants[0].expires_at.as_deref(),
            Some("2031-02-03T04:05:06Z")
        );
        assert_eq!(config.capability_grants[1].expires_at, None);
        assert_eq!(
            config.secret_grants[0].expires_at.as_deref(),
            Some("2032-01-01T00:00:00Z")
        );
    }
}
