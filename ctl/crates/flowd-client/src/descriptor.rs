//! `ctl-registry-descriptor-transport`, client half: ask a local flowd
//! for an authorized content-verified descriptor with open file descriptor
//! passing over Unix socket.

use forge_flowd_protocol::{
    RegistryDescribeGrant, RegistryDescribeRequest, RegistryDescribeResponse,
    REGISTRY_DESCRIBE_KIND,
};
use std::collections::BTreeSet;
use std::fs::File;
use std::path::{Path, PathBuf};

/// A caller's authority for descriptor requests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    pub id: String,
    pub repositories: BTreeSet<String>,
    pub expires_at: u64,
    pub offline_until: Option<u64>,
    pub warm_roots: BTreeSet<PathBuf>,
    pub principal: Option<String>,
}

impl From<Grant> for RegistryDescribeGrant {
    fn from(g: Grant) -> Self {
        RegistryDescribeGrant {
            id: g.id,
            repositories: g.repositories,
            expires_at: g.expires_at,
            offline_until: g.offline_until,
            warm_roots: g.warm_roots,
            principal: g.principal,
        }
    }
}

/// Request for a descriptor.
#[derive(Debug, Clone)]
pub struct DescribeRequest<'a> {
    pub repository: &'a str,
    pub kind: &'a str, // "manifest" or "blob"
    pub digest: &'a str,
    pub policy_revision: u64,
    pub warm_root: Option<&'a Path>,
    pub grant: Grant,
    pub caller_principal: Option<String>,
    pub defeat_bypass_reachability: bool,
    pub defeat_trust_caller_principal: bool,
}

/// An allowed descriptor response with the verified open file.
#[derive(Debug)]
pub struct DescribedFile {
    pub repository: String,
    pub kind: String,
    pub digest: String,
    pub media_type: String,
    pub size: u64,
    pub policy_revision: u64,
    pub grant_id: String,
    pub warm_root: Option<PathBuf>,
    pub file: File,
}

/// Refusals or errors returned by the descriptor transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DescribeRefusal {
    GrantRevoked,
    GrantExpired,
    AuthorityUnavailable,
    StalePolicy { current: Option<u64> },
    RepositoryNotGranted,
    MalformedDigest,
    UnauthorizedWarmRoot,
    PrincipalMismatch,
    NotFound,
    Corrupt,
    Refused(String),
    Error(String),
}

impl DescribeRefusal {
    pub fn parse_reason(reason: &str) -> Self {
        let trimmed = reason.trim_start_matches("refused: ").trim();
        if trimmed == "grant-revoked" {
            DescribeRefusal::GrantRevoked
        } else if trimmed == "grant-expired" {
            DescribeRefusal::GrantExpired
        } else if trimmed == "authority-unavailable" {
            DescribeRefusal::AuthorityUnavailable
        } else if trimmed == "stale-policy-revision" {
            DescribeRefusal::StalePolicy { current: None }
        } else if trimmed == "repository-not-granted" {
            DescribeRefusal::RepositoryNotGranted
        } else if trimmed == "malformed-digest" {
            DescribeRefusal::MalformedDigest
        } else if trimmed == "unauthorized-warm-root" {
            DescribeRefusal::UnauthorizedWarmRoot
        } else if trimmed.contains("principal") {
            DescribeRefusal::PrincipalMismatch
        } else if trimmed == "not-found" {
            DescribeRefusal::NotFound
        } else if trimmed == "corrupt" {
            DescribeRefusal::Corrupt
        } else {
            DescribeRefusal::Refused(reason.to_string())
        }
    }
}

/// Connect to flowd on `socket`, submit a descriptor request, and receive the
/// verified descriptor metadata and open file handle.
pub fn describe_descriptor(
    socket: &Path,
    req: &DescribeRequest<'_>,
) -> Result<DescribedFile, DescribeRefusal> {
    let mut stream = forge_uds::connect(socket).map_err(|e| {
        DescribeRefusal::Error(format!("cannot reach flowd at {}: {e}", socket.display()))
    })?;

    let wire_req = RegistryDescribeRequest {
        protocol: 1,
        kind: REGISTRY_DESCRIBE_KIND.to_string(),
        repository: req.repository.to_string(),
        descriptor_kind: req.kind.to_string(),
        digest: req.digest.to_string(),
        policy_revision: req.policy_revision,
        warm_root: req.warm_root.map(|p| p.to_path_buf()),
        grant: req.grant.clone().into(),
        caller_principal: req.caller_principal.clone(),
        defeat_bypass_reachability: req.defeat_bypass_reachability,
        defeat_trust_caller_principal: req.defeat_trust_caller_principal,
    };

    let payload =
        serde_json::to_vec(&wire_req).map_err(|e| DescribeRefusal::Error(e.to_string()))?;

    forge_uds::send_fd_frame(&stream, &payload, None)
        .map_err(|e| DescribeRefusal::Error(format!("failed to send descriptor request: {e}")))?;

    let (resp_bytes, maybe_file) = forge_uds::recv_fd_frame(&mut stream).map_err(|e| {
        DescribeRefusal::Error(format!("failed to receive descriptor response: {e}"))
    })?;

    match serde_json::from_slice::<RegistryDescribeResponse>(&resp_bytes) {
        Ok(RegistryDescribeResponse::Described {
            repository,
            kind,
            digest,
            media_type,
            size,
            policy_revision,
            grant_id,
            warm_root,
        }) => {
            let file = maybe_file.ok_or_else(|| {
                DescribeRefusal::Error(
                    "server indicated Described but provided no file descriptor".to_string(),
                )
            })?;
            Ok(DescribedFile {
                repository,
                kind,
                digest,
                media_type,
                size,
                policy_revision,
                grant_id,
                warm_root,
                file,
            })
        }
        Ok(RegistryDescribeResponse::Refused { reason }) => {
            Err(DescribeRefusal::parse_reason(&reason))
        }
        Ok(RegistryDescribeResponse::Error { message, .. }) => Err(DescribeRefusal::Error(message)),
        Err(e) => Err(DescribeRefusal::Error(format!(
            "unreadable descriptor response: {e}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::unix::io::AsRawFd;

    #[test]
    fn describe_descriptor_unreachable_socket_returns_error() {
        let req = DescribeRequest {
            repository: "library/test",
            kind: "blob",
            digest: "sha256:1111111111111111111111111111111111111111111111111111111111111111",
            policy_revision: 1,
            warm_root: None,
            grant: Grant {
                id: "g".into(),
                repositories: BTreeSet::new(),
                expires_at: 1000,
                offline_until: None,
                warm_roots: BTreeSet::new(),
                principal: None,
            },
            caller_principal: None,
            defeat_bypass_reachability: false,
            defeat_trust_caller_principal: false,
        };
        let err = describe_descriptor(Path::new("/nonexistent/path/flowd.sock"), &req).unwrap_err();
        match err {
            DescribeRefusal::Error(msg) => assert!(msg.contains("cannot reach flowd")),
            other => panic!("expected Error, got {other:?}"),
        }
    }

    #[test]
    fn describe_descriptor_decodes_refusals() {
        assert_eq!(
            DescribeRefusal::parse_reason("refused: grant-revoked"),
            DescribeRefusal::GrantRevoked
        );
        assert_eq!(
            DescribeRefusal::parse_reason("refused: grant-expired"),
            DescribeRefusal::GrantExpired
        );
        assert_eq!(
            DescribeRefusal::parse_reason("refused: authority-unavailable"),
            DescribeRefusal::AuthorityUnavailable
        );
        assert_eq!(
            DescribeRefusal::parse_reason("refused: stale-policy-revision"),
            DescribeRefusal::StalePolicy { current: None }
        );
        assert_eq!(
            DescribeRefusal::parse_reason("refused: repository-not-granted"),
            DescribeRefusal::RepositoryNotGranted
        );
        assert_eq!(
            DescribeRefusal::parse_reason("refused: malformed-digest"),
            DescribeRefusal::MalformedDigest
        );
        assert_eq!(
            DescribeRefusal::parse_reason("refused: unauthorized-warm-root"),
            DescribeRefusal::UnauthorizedWarmRoot
        );
        assert_eq!(
            DescribeRefusal::parse_reason(
                "refused: grant principal 'alice' does not match authenticated principal 'bob'"
            ),
            DescribeRefusal::PrincipalMismatch
        );
        assert_eq!(
            DescribeRefusal::parse_reason("refused: not-found"),
            DescribeRefusal::NotFound
        );
        assert_eq!(
            DescribeRefusal::parse_reason("refused: corrupt"),
            DescribeRefusal::Corrupt
        );
    }

    #[test]
    fn describe_descriptor_round_trips_through_server_thread() {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("test.sock");
        let listener = forge_uds::bind(&sock_path).unwrap();

        let tmp_file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp_file.path(), b"descriptor content here").unwrap();
        let file = File::open(tmp_file.path()).unwrap();

        let srv = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let (_req_bytes, _) = forge_uds::recv_fd_frame(&mut conn).unwrap();
            let resp = RegistryDescribeResponse::Described {
                repository: "library/test".to_string(),
                kind: "blob".to_string(),
                digest: "sha256:abc".to_string(),
                media_type: "application/octet-stream".to_string(),
                size: 23,
                policy_revision: 5,
                grant_id: "g_test".to_string(),
                warm_root: None,
            };
            let payload = serde_json::to_vec(&resp).unwrap();
            forge_uds::send_fd_frame(&conn, &payload, Some(file.as_raw_fd())).unwrap();
        });

        let req = DescribeRequest {
            repository: "library/test",
            kind: "blob",
            digest: "sha256:abc",
            policy_revision: 5,
            warm_root: None,
            grant: Grant {
                id: "g_test".into(),
                repositories: BTreeSet::new(),
                expires_at: 1000,
                offline_until: None,
                warm_roots: BTreeSet::new(),
                principal: None,
            },
            caller_principal: None,
            defeat_bypass_reachability: false,
            defeat_trust_caller_principal: false,
        };

        let result = describe_descriptor(&sock_path, &req).unwrap();
        assert_eq!(result.repository, "library/test");
        assert_eq!(result.digest, "sha256:abc");
        assert_eq!(result.policy_revision, 5);

        let mut read_bytes = Vec::new();
        let mut f = result.file;
        f.read_to_end(&mut read_bytes).unwrap();
        assert_eq!(read_bytes, b"descriptor content here");

        srv.join().unwrap();
    }
}
