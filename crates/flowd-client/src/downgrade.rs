//! Downgrade prevention, fallback prohibition, and enforcement rules.
//!
//! Per `docs/flowd-transports.md` §3, §4.6, §9 and acceptance criteria:
//! 1. No client or service downgrade exists: server-identity, invalid or expired credential,
//!    revoked session, unavailable endpoint, unsupported version or unknown required security
//!    capability on v2 never retries a less restrictive v1 endpoint.
//! 2. In an isolated v2 deployment the legacy UID-gated listener is disabled or routed through
//!    the same mandatory session checks. Deployment documentation names which mode applies and
//!    makes no v2 enforcement claim while a broader UID path remains.
//! 3. No automatic fallback from an unavailable external authority to a local developer daemon exists.
//! 4. UID, SID and PID may enrich audit or further restrict transport admission but never manufacture
//!    session authority. An OS-authenticated peer without a valid opaque credential is denied on all
//!    v2 methods including reads.
//! 5. The SO_PEERCRED policy path no longer grants authority in v2. Any retained v1 endpoint is explicit,
//!    bounded, visibly legacy and cannot share protected credentials or effects that exceed the v2 session path.
//! 6. In an isolated v2 deployment the v2 authority is served by the production daemon and the legacy
//!    UID-gated listener is disabled; an OS-authenticated peer without a valid opaque credential is denied
//!    on every v2 method, including reads.

use crate::ClientError;
use forge_flowd_protocol::{Endpoint, ProtocolError};
use serde::{Deserialize, Serialize};

/// Failure conditions evaluated by the downgrade matrix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DowngradeScenario {
    /// Server TLS or installation identity mismatch (potential spoofing or untrusted endpoint).
    WrongServerIdentity,
    /// Caller presented no credential at all.
    MissingCredential,
    /// Credential presented was unknown to the authority.
    UnknownCredential,
    /// Credential was once valid but has expired past its validity window.
    ExpiredCredential,
    /// Session or its parent was explicitly revoked by operator or upstream authority.
    RevokedSession,
    /// Target authority endpoint is offline, unreachable, or refused connection.
    UnavailableEndpoint,
    /// Protocol or wire version is unsupported by the endpoint.
    UnsupportedVersion,
    /// An unknown required capability or unrecognized required security field was specified.
    UnknownRequiredCapability,
    /// Explicit policy denial from authority.
    PolicyDenied,
}

impl DowngradeScenario {
    pub fn as_str(&self) -> &'static str {
        match self {
            DowngradeScenario::WrongServerIdentity => "wrong_server_identity",
            DowngradeScenario::MissingCredential => "missing_credential",
            DowngradeScenario::UnknownCredential => "unknown_credential",
            DowngradeScenario::ExpiredCredential => "expired_credential",
            DowngradeScenario::RevokedSession => "revoked_session",
            DowngradeScenario::UnavailableEndpoint => "unavailable_endpoint",
            DowngradeScenario::UnsupportedVersion => "unsupported_version",
            DowngradeScenario::UnknownRequiredCapability => "unknown_required_capability",
            DowngradeScenario::PolicyDenied => "policy_denied",
        }
    }
}

/// The decision produced by evaluating a downgrade scenario.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DowngradeDecision {
    pub scenario: DowngradeScenario,
    /// Whether any downgrade to a legacy protocol or weaker transport is permitted (ALWAYS false).
    pub downgrade_permitted: bool,
    /// Whether retrying against a v1 Unix listener or less restrictive endpoint is permitted (ALWAYS false).
    pub v1_retry_permitted: bool,
    /// Whether automatic fallback to a local developer daemon is permitted (ALWAYS false).
    pub local_daemon_fallback_permitted: bool,
    /// Descriptive explanation of the enforcement rationale.
    pub rationale: String,
}

/// Formal downgrade prevention matrix.
pub struct DowngradeMatrix;

impl DowngradeMatrix {
    /// Evaluate the downgrade policy for a given scenario.
    ///
    /// Every v2 failure condition strictly forbids downgrade, v1 retry, and local daemon fallback.
    pub fn evaluate(scenario: DowngradeScenario) -> DowngradeDecision {
        let rationale = match scenario {
            DowngradeScenario::WrongServerIdentity => {
                "Server identity mismatch indicates an untrusted or spoofed server; retry against v1 or unverified endpoint is strictly prohibited."
            }
            DowngradeScenario::MissingCredential => {
                "Missing credentials cannot be satisfied by unauthenticated access or ambient UID authority."
            }
            DowngradeScenario::UnknownCredential => {
                "Unknown credential rejected by authority; falling back to ambient UID authority is forbidden."
            }
            DowngradeScenario::ExpiredCredential => {
                "Expired credential represents lapsed authorization; falling back to ambient UID violates absolute horizons."
            }
            DowngradeScenario::RevokedSession => {
                "Revoked session or parent explicitly terminates authority; retry against legacy endpoint would defeat revocation."
            }
            DowngradeScenario::UnavailableEndpoint => {
                "Unavailable authority fails closed; automatic fallback to local developer daemon or v1 socket is forbidden."
            }
            DowngradeScenario::UnsupportedVersion => {
                "Unsupported protocol version requires explicit upgrade; downgrade to deprecated v1 endpoint is prohibited."
            }
            DowngradeScenario::UnknownRequiredCapability => {
                "Unknown required security capability must fail closed; falling back to legacy endpoint bypasses required security."
            }
            DowngradeScenario::PolicyDenied => {
                "Policy denial by authority cannot be bypassed by querying a less restrictive legacy endpoint."
            }
        };

        DowngradeDecision {
            scenario,
            downgrade_permitted: false,
            v1_retry_permitted: false,
            local_daemon_fallback_permitted: false,
            rationale: rationale.to_string(),
        }
    }

    /// Classify a client error into its matching downgrade scenario.
    pub fn classify_client_error(err: &ClientError) -> Option<DowngradeScenario> {
        match err {
            ClientError::Protocol(ProtocolError::WrongIdentity { .. }) => {
                Some(DowngradeScenario::WrongServerIdentity)
            }
            ClientError::Protocol(ProtocolError::Unauthenticated(msg)) => {
                let lower = msg.to_lowercase();
                if lower.contains("expired") {
                    Some(DowngradeScenario::ExpiredCredential)
                } else if lower.contains("revoked") {
                    Some(DowngradeScenario::RevokedSession)
                } else if lower.contains("missing") {
                    Some(DowngradeScenario::MissingCredential)
                } else {
                    Some(DowngradeScenario::UnknownCredential)
                }
            }
            ClientError::Protocol(ProtocolError::PolicyDenied(msg)) => {
                let lower = msg.to_lowercase();
                if lower.contains("revoked") {
                    Some(DowngradeScenario::RevokedSession)
                } else {
                    Some(DowngradeScenario::PolicyDenied)
                }
            }
            ClientError::Protocol(ProtocolError::Unavailable(_)) => {
                Some(DowngradeScenario::UnavailableEndpoint)
            }
            ClientError::Transport(_) => Some(DowngradeScenario::UnavailableEndpoint),
            ClientError::Protocol(ProtocolError::UnsupportedProtocol(_)) => {
                Some(DowngradeScenario::UnsupportedVersion)
            }
            ClientError::Protocol(ProtocolError::InvalidRequest(msg)) => {
                let lower = msg.to_lowercase();
                if lower.contains("capability") || lower.contains("unknown") {
                    Some(DowngradeScenario::UnknownRequiredCapability)
                } else {
                    None
                }
            }
            ClientError::Tls(_) => Some(DowngradeScenario::WrongServerIdentity),
            _ => None,
        }
    }

    /// Return all canonical downgrade scenarios to guarantee complete matrix coverage.
    pub fn all_scenarios() -> &'static [DowngradeScenario] {
        &[
            DowngradeScenario::WrongServerIdentity,
            DowngradeScenario::MissingCredential,
            DowngradeScenario::UnknownCredential,
            DowngradeScenario::ExpiredCredential,
            DowngradeScenario::RevokedSession,
            DowngradeScenario::UnavailableEndpoint,
            DowngradeScenario::UnsupportedVersion,
            DowngradeScenario::UnknownRequiredCapability,
            DowngradeScenario::PolicyDenied,
        ]
    }
}

/// Fallback prevention policy.
pub struct FallbackPolicy;

impl FallbackPolicy {
    /// Assert that an unavailable external authority NEVER falls back to a local developer daemon.
    pub fn allows_fallback_from_external_to_local(
        _endpoint: &Endpoint,
        _error: &ClientError,
    ) -> bool {
        false
    }
}

/// Name carried by every refusal of an implicit v1 downgrade, so an operator
/// or test can match on it.
pub const IMPLICIT_DOWNGRADE_REFUSED: &str = "implicit_v1_downgrade_refused";

/// The explicit, bounded migration period during which a client may choose
/// the v1 (unix, UID-gated) transport on purpose. Mirrors the daemon's
/// `legacy_migration.expires_at`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V1Migration {
    /// Unix seconds at which v1 use stops being allowed.
    pub expires_at: u64,
}

impl FallbackPolicy {
    /// May this client use the v1 transport at `now`? Only when a migration
    /// period was configured explicitly and has not expired. `failure` is the
    /// v2 error that preceded the attempt, if any: a TLS or authentication
    /// failure never makes v1 acceptable, migration period or not.
    pub fn authorize_v1(
        failure: Option<&ClientError>,
        migration: Option<V1Migration>,
        now: u64,
    ) -> Result<(), ClientError> {
        if let Some(err) = failure {
            let scenario = DowngradeMatrix::classify_client_error(err)
                .map(|s| s.as_str())
                .unwrap_or("unclassified_failure");
            return Err(ClientError::DowngradeRefused(format!(
                "{IMPLICIT_DOWNGRADE_REFUSED}: v2 failed ({scenario}: {err}); falling back to v1 is refused"
            )));
        }
        match migration {
            None => Err(ClientError::DowngradeRefused(
                "v1_not_permitted: no migration period is configured".to_string(),
            )),
            Some(m) if now >= m.expires_at => Err(ClientError::DowngradeRefused(format!(
                "v1_migration_expired: the migration period ended at unix time {}",
                m.expires_at
            ))),
            Some(_) => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v1_requires_an_unexpired_configured_migration() {
        let m = Some(V1Migration { expires_at: 100 });
        assert!(FallbackPolicy::authorize_v1(None, m, 99).is_ok());
        let e = FallbackPolicy::authorize_v1(None, m, 100).unwrap_err();
        assert!(e.to_string().contains("v1_migration_expired"), "{e}");
        let e = FallbackPolicy::authorize_v1(None, None, 0).unwrap_err();
        assert!(e.to_string().contains("v1_not_permitted"), "{e}");
    }

    #[test]
    fn tls_or_auth_failure_never_downgrades_even_inside_the_migration_period() {
        let m = Some(V1Migration {
            expires_at: u64::MAX,
        });
        for err in [
            ClientError::Tls("bad certificate".into()),
            ClientError::Protocol(ProtocolError::Unauthenticated("expired".into())),
            ClientError::Transport("connection refused".into()),
        ] {
            let e = FallbackPolicy::authorize_v1(Some(&err), m, 0).unwrap_err();
            assert!(matches!(e, ClientError::DowngradeRefused(_)));
            assert!(e.to_string().contains(IMPLICIT_DOWNGRADE_REFUSED), "{e}");
        }
    }

    #[test]
    fn every_scenario_forbids_downgrade_and_fallback() {
        for &scenario in DowngradeMatrix::all_scenarios() {
            let decision = DowngradeMatrix::evaluate(scenario);
            assert_eq!(decision.scenario, scenario);
            assert!(
                !decision.downgrade_permitted,
                "downgrade must be forbidden for {:?}",
                scenario
            );
            assert!(
                !decision.v1_retry_permitted,
                "v1 retry must be forbidden for {:?}",
                scenario
            );
            assert!(
                !decision.local_daemon_fallback_permitted,
                "local daemon fallback must be forbidden for {:?}",
                scenario
            );
            assert!(!decision.rationale.is_empty());
        }
    }

    #[test]
    fn fallback_from_external_authority_is_always_prohibited() {
        let ep = Endpoint {
            address: "https://auth.internal:7443".to_string(),
            installation: "inst-prod".to_string(),
            trust: "trust.pem".to_string(),
            session: "token".to_string(),
        };
        let err = ClientError::Protocol(ProtocolError::Unavailable("server down".to_string()));
        assert!(!FallbackPolicy::allows_fallback_from_external_to_local(
            &ep, &err
        ));
    }
}
