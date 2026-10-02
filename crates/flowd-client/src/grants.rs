//! `grant-inventory`, client half: ask a local flowd which grants the node
//! holds, over its unix socket (`grants_list` request kind). Read-only; the
//! daemon never sends secret values or key material, and these types have no
//! field that could carry one. The shapes mirror
//! `forge_flowd::grants_inventory` (checked against it by a test below), kept
//! here so a library consumer need not link the daemon.

use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::path::Path;

const PROTOCOL: u32 = 1;
const MAX_FRAME: usize = 16 * 1024 * 1024;

/// One listed grant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantEntry {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub project: String,
    pub step: String,
    pub expires_at: Option<String>,
    pub policy_generation: String,
    pub detail: String,
}

/// The daemon's answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

/// List the grants of the flowd listening on `socket`. A refusal or error
/// from the daemon comes back as `Err` carrying its words.
pub fn list_grants(
    socket: &Path,
    session_token: Option<&str>,
) -> Result<(String, Vec<GrantEntry>), String> {
    let mut stream = std::os::unix::net::UnixStream::connect(socket)
        .map_err(|e| format!("cannot reach flowd at {}: {e}", socket.display()))?;
    let request = serde_json::json!({
        "protocol": PROTOCOL,
        "kind": "grants_list",
        "session_token": session_token,
    });
    let payload = serde_json::to_vec(&request).map_err(|e| e.to_string())?;
    stream
        .write_all(&(payload.len() as u32).to_be_bytes())
        .and_then(|_| stream.write_all(&payload))
        .map_err(|e| e.to_string())?;
    let mut len = [0u8; 4];
    stream.read_exact(&mut len).map_err(|e| e.to_string())?;
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_FRAME {
        return Err(format!("response frame {len} bytes exceeds {MAX_FRAME}"));
    }
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body).map_err(|e| e.to_string())?;
    match serde_json::from_slice::<GrantsListResponse>(&body) {
        Ok(GrantsListResponse::Done {
            policy_generation,
            grants,
        }) => Ok((policy_generation, grants)),
        Ok(GrantsListResponse::Refused { reason }) => Err(reason),
        Ok(GrantsListResponse::Error { message, .. }) => Err(message),
        Err(e) => Err(format!("unreadable response: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn serve_once(
        path: &Path,
        reply: forge_flowd::grants_inventory::GrantsListResponse,
    ) -> std::thread::JoinHandle<serde_json::Value> {
        let listener = std::os::unix::net::UnixListener::bind(path).unwrap();
        std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut len = [0u8; 4];
            conn.read_exact(&mut len).unwrap();
            let mut body = vec![0u8; u32::from_be_bytes(len) as usize];
            conn.read_exact(&mut body).unwrap();
            let out = serde_json::to_vec(&reply).unwrap();
            conn.write_all(&(out.len() as u32).to_be_bytes()).unwrap();
            conn.write_all(&out).unwrap();
            serde_json::from_slice(&body).unwrap()
        })
    }

    /// The client decodes exactly what the daemon's own types serialize.
    #[test]
    fn list_grants_decodes_the_daemons_listing() {
        use forge_flowd::grants_inventory as d;
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("f.sock");
        let reply = d::GrantsListResponse::Done {
            policy_generation: "sha256:abc".to_string(),
            grants: vec![d::GrantEntry {
                id: "secret-1".into(),
                kind: "secret".into(),
                name: "registry-token".into(),
                project: "ctl".into(),
                step: "push".into(),
                expires_at: Some("2030-01-01T00:00:00Z".into()),
                policy_generation: "sha256:abc".into(),
                detail: "source file".into(),
            }],
        };
        let server = serve_once(&sock, reply);
        let (generation, grants) = list_grants(&sock, Some("tok")).unwrap();
        let sent = server.join().unwrap();
        assert_eq!(sent["kind"], "grants_list");
        assert_eq!(sent["session_token"], "tok");
        assert_eq!(generation, "sha256:abc");
        assert_eq!(grants.len(), 1);
        assert_eq!(grants[0].name, "registry-token");
        assert_eq!(
            grants[0].expires_at.as_deref(),
            Some("2030-01-01T00:00:00Z")
        );
    }

    /// A daemon refusal surfaces as an error with the daemon's reason.
    #[test]
    fn list_grants_surfaces_a_refusal() {
        use forge_flowd::grants_inventory as d;
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("f.sock");
        let server = serve_once(
            &sock,
            d::GrantsListResponse::Refused {
                reason: "refused: nope".into(),
            },
        );
        let err = list_grants(&sock, None).unwrap_err();
        server.join().unwrap();
        assert_eq!(err, "refused: nope");
    }

    #[test]
    fn list_grants_names_an_unreachable_socket() {
        let err = list_grants(Path::new("/nonexistent/flowd.sock"), None).unwrap_err();
        assert!(err.contains("cannot reach flowd"), "{err}");
    }
}
