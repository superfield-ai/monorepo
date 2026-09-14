//! Flowd v2 authority bootstrap module.
//!
//! Initializes the server trust anchor and initial root operator credential.
//! On a protected installation, only an enrolled administrator may create
//! controllers; ordinary worker sessions cannot access that administrative route.

use forge_flowd_proto_grpc::{SessionInfo, SessionStore};
use forge_flowd_protocol::BearerToken;

/// Result of bootstrapping an operator on an installation.
#[derive(Debug, Clone)]
pub struct BootstrapResult {
    pub session_info: SessionInfo,
    pub credential_id: String,
    pub bearer_token: BearerToken,
}

/// Initialize flowd v2 session store with the initial root operator credential.
pub fn bootstrap_operator(
    installation: &str,
    operator_session_id: &str,
) -> (SessionStore, BootstrapResult) {
    let session_store = SessionStore::new(installation);
    let (session_info, credential_id, bearer_token) =
        session_store.bootstrap_operator(operator_session_id);

    (
        session_store,
        BootstrapResult {
            session_info,
            credential_id,
            bearer_token,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bootstrap_operator() {
        let (store, result) = bootstrap_operator("test-installation-42", "root-operator");
        assert_eq!(result.session_info.session_id, "root-operator");
        assert_eq!(result.session_info.depth, 0);
        assert!(result
            .session_info
            .actions
            .contains(&"admin.enroll".to_string()));
        assert!(!result.credential_id.is_empty());
        assert!(!result.bearer_token.as_str().is_empty());

        // Verify that the bootstrapped token authenticates successfully
        let auth = store
            .authenticate_and_authorize(result.bearer_token.as_str(), "admin.enroll", None)
            .expect("bootstrapped operator must authenticate");
        assert_eq!(auth.session_id, "root-operator");
    }
}
