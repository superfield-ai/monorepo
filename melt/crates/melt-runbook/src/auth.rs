//! Canonical operator authentication and target-bound approval verification for runbook gates.
//!
//! Human gates (`stage:report`, `prod:authorize-cutover`, `prod:report`, and any custom `gate` step)
//! never trust environment variables (`MELT_OPERATOR`, `MELT_OPERATOR_SCOPES`) or terminal presence
//! (`stdin.is_terminal()`). Every gate attestation requires a cryptographic proof issued by the
//! `melt-auth` ES256 authority:
//!
//! 1. An ES256 `melt-auth` identity token (`TokenKind::User` only; `Agent`, `Worker`, `Delegated`,
//!    and `twin` tokens are refused) verified via [`melt_auth::token::Verifier`].
//! 2. An ES256-signed [`ApprovalClaims`] envelope bound to the authenticated operator (`sub`, `jti`),
//!    a unique single-use `approval_id`, and the exact [`ApprovalTarget`] (`action`, `runbook`,
//!    `digest`, `step`, `env`) with an explicit expiration window (`iat`..`exp`).
//!
//! The same path issues first-enrollment passkey grants ([`issue_enrollment_grant`]): a provisioned person with
//! no passkey gets one single-use grant only after a human operator holding [`ENROLLMENT_SCOPE`] proves an
//! approval bound to that person ([`enrollment_target`]). Design: `melt/docs/design/http.md`, First passkey
//! enrollment.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use melt_auth::passkey::{EnrollmentGrant, GrantRequest, PasskeyError, Passkeys};
use melt_auth::token::{IssueRequest, Issuer, TokenError, TokenKind, Verifier};
use melt_cred::keyfile;
use p256::ecdsa::signature::{Signer, Verifier as _};
use p256::ecdsa::{Signature, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

/// The exact runbook action, artifact digest, step, and environment an approval authorizes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalTarget {
    pub action: String,
    pub runbook: String,
    pub digest: String,
    pub step: String,
    pub env: String,
}

/// Signed target-bound approval claims attached to the operator's `melt-auth` token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalClaims {
    pub approval_id: String,
    pub sub: String,
    pub jti: String,
    pub action: String,
    pub runbook: String,
    pub digest: String,
    pub step: String,
    pub env: String,
    pub scopes: Vec<String>,
    pub iat: u64,
    pub exp: u64,
}

/// Request to issue an operator approval proof for a runbook gate.
#[derive(Debug, Clone)]
pub struct ApprovalIssueRequest {
    pub approval_id: String,
    pub sub: String,
    pub kind: TokenKind,
    pub scopes: Vec<String>,
    pub iat: u64,
    pub token_exp: u64,
    pub approval_exp: u64,
    pub target: ApprovalTarget,
    pub task_id: Option<String>,
    pub on_behalf_of: Option<String>,
    pub twin: Option<String>,
}

/// Verified operator identity and target-bound approval.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedApproval {
    pub approver: String,
    pub approval_id: String,
    pub jti: String,
    pub scopes: Vec<String>,
    pub target: ApprovalTarget,
    pub issued_at: u64,
    pub expires_at: u64,
}

/// Structured refusal from operator authentication or approval verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthRefusal {
    /// Cryptographically verified principal from the `melt-auth` token, when the token signature was valid.
    pub verified_principal: Option<String>,
    pub reason: String,
}

/// Issues `melt-auth` ES256 operator tokens and target-bound runbook approvals.
pub struct OperatorAuthority {
    kid: String,
    signing_key: SigningKey,
    issuer: Issuer,
}

/// Verifies `melt-auth` ES256 operator tokens and target-bound runbook approvals.
pub struct OperatorVerifier {
    token_verifier: Verifier,
    keys: BTreeMap<String, VerifyingKey>,
}

impl Clone for OperatorVerifier {
    fn clone(&self) -> Self {
        Self::new(self.keys.iter().map(|(k, v)| (k.clone(), *v)).collect())
    }
}

fn derive_signing_key(version: u32, raw_key: &[u8; 32]) -> SigningKey {
    for counter in 0u32.. {
        let mut h = Sha256::new();
        h.update(b"melt-runbook-operator-authority-v1:");
        h.update(version.to_be_bytes());
        h.update(counter.to_be_bytes());
        h.update(raw_key);
        let digest = h.finalize();
        if let Ok(sk) = SigningKey::from_slice(&digest) {
            return sk;
        }
    }
    unreachable!("SHA-256 counter search finds a valid P-256 scalar")
}

impl OperatorAuthority {
    pub fn new(kid: impl Into<String>, signing_key: SigningKey) -> Self {
        let kid = kid.into();
        let issuer = Issuer::new(signing_key.clone(), &kid);
        Self {
            kid,
            signing_key,
            issuer,
        }
    }

    pub fn from_seed(kid: impl Into<String>, seed: &[u8; 32]) -> Self {
        let signing_key = derive_signing_key(1, seed);
        Self::new(kid, signing_key)
    }

    /// Load the active authority key from a validated Melt keyfile (`MELT_KEYFILE`).
    pub fn from_keyfile(path: &Path) -> Result<Self, String> {
        let kms = keyfile::load(path).map_err(|e| e.to_string())?;
        let text = fs::read_to_string(path).map_err(|e| format!("key file: {e}"))?;
        let entries = keyfile::parse(&text).map_err(|e| e.to_string())?;
        let active = kms.current_version();
        let (_, raw) = entries
            .into_iter()
            .find(|(v, _)| *v == active)
            .ok_or_else(|| "key file has no active version".to_string())?;
        let sk = derive_signing_key(active, &raw);
        Ok(Self::new(format!("k{active}"), sk))
    }

    pub fn kid(&self) -> &str {
        &self.kid
    }

    pub fn verifying_key(&self) -> VerifyingKey {
        *self.signing_key.verifying_key()
    }

    pub fn verifier(&self) -> OperatorVerifier {
        OperatorVerifier::new(vec![(self.kid.clone(), self.verifying_key())])
    }

    /// Issue a signed operator proof combining a `melt-auth` ES256 token and a signed target-bound approval.
    pub fn issue_approval(&self, req: &ApprovalIssueRequest) -> Result<String, TokenError> {
        let scope_refs: Vec<&str> = req.scopes.iter().map(String::as_str).collect();
        let ttl_secs = req.token_exp.saturating_sub(req.iat);
        let issue_req = IssueRequest {
            kind: req.kind,
            sub: &req.sub,
            scopes: &scope_refs,
            ttl_secs,
            now: req.iat,
            task_id: req.task_id.as_deref(),
            on_behalf_of: req.on_behalf_of.as_deref(),
            twin: req.twin.as_deref(),
        };
        let (token, token_claims) = self.issuer.issue(&issue_req)?;
        let claims = ApprovalClaims {
            approval_id: req.approval_id.clone(),
            sub: token_claims.sub.clone(),
            jti: token_claims.jti.clone(),
            action: req.target.action.clone(),
            runbook: req.target.runbook.clone(),
            digest: req.target.digest.clone(),
            step: req.target.step.clone(),
            env: req.target.env.clone(),
            scopes: req.scopes.clone(),
            iat: req.iat,
            exp: req.approval_exp,
        };
        let claims_bytes =
            serde_json::to_vec(&claims).map_err(|_| TokenError::BadRequest("approval json"))?;
        let claims_b64 = URL_SAFE_NO_PAD.encode(&claims_bytes);
        let signing_input = format!("{token}.{claims_b64}");
        let sig: Signature = self.signing_key.sign(signing_input.as_bytes());
        let sig = sig.normalize_s();
        let sig_b64 = URL_SAFE_NO_PAD.encode(sig.to_bytes());
        Ok(format!("{signing_input}.{sig_b64}"))
    }
}

impl OperatorVerifier {
    pub fn new(keys: Vec<(String, VerifyingKey)>) -> Self {
        let map: BTreeMap<String, VerifyingKey> = keys.iter().cloned().collect();
        Self {
            token_verifier: Verifier::new(keys),
            keys: map,
        }
    }

    /// Build a verifier from a validated Melt keyfile (`MELT_KEYFILE`).
    pub fn from_keyfile(path: &Path) -> Result<Self, String> {
        let _ = keyfile::load(path).map_err(|e| e.to_string())?;
        let text = fs::read_to_string(path).map_err(|e| format!("key file: {e}"))?;
        let entries = keyfile::parse(&text).map_err(|e| e.to_string())?;
        let keys = entries
            .into_iter()
            .map(|(version, raw)| {
                let sk = derive_signing_key(version, &raw);
                (format!("k{version}"), *sk.verifying_key())
            })
            .collect();
        Ok(Self::new(keys))
    }

    /// Verify a proof string against the authority keys, clock `now`, and expected [`ApprovalTarget`].
    pub fn verify(
        &self,
        proof: Option<&str>,
        now: u64,
        expected: &ApprovalTarget,
    ) -> Result<VerifiedApproval, AuthRefusal> {
        let Some(raw) = proof.map(str::trim).filter(|s| !s.is_empty()) else {
            return Err(AuthRefusal {
                verified_principal: None,
                reason: "missing operator approval proof".into(),
            });
        };
        let parts: Vec<&str> = raw.split('.').collect();
        if parts.len() != 5 || parts.iter().any(|p| p.is_empty()) {
            return Err(AuthRefusal {
                verified_principal: None,
                reason: "operator approval proof is malformed".into(),
            });
        }
        let user_token = format!("{}.{}.{}", parts[0], parts[1], parts[2]);
        let approval_b64 = parts[3];
        let sig_b64 = parts[4];

        let header_bytes = URL_SAFE_NO_PAD.decode(parts[0]).map_err(|_| AuthRefusal {
            verified_principal: None,
            reason: "operator approval proof header is malformed".into(),
        })?;
        let header: Value = serde_json::from_slice(&header_bytes).map_err(|_| AuthRefusal {
            verified_principal: None,
            reason: "operator approval proof header is malformed".into(),
        })?;
        let kid = header
            .get("kid")
            .and_then(Value::as_str)
            .ok_or_else(|| AuthRefusal {
                verified_principal: None,
                reason: "operator approval proof header is missing kid".into(),
            })?;
        let Some(verifying_key) = self.keys.get(kid) else {
            return Err(AuthRefusal {
                verified_principal: None,
                reason: "operator approval proof signed by unknown authority key".into(),
            });
        };

        let token_claims = self
            .token_verifier
            .verify(&user_token, now)
            .map_err(|e| match e {
                TokenError::Expired => AuthRefusal {
                    verified_principal: None,
                    reason: "operator approval proof has expired".into(),
                },
                TokenError::Invalid | TokenError::BadRequest(_) => AuthRefusal {
                    verified_principal: None,
                    reason: "operator approval proof is invalid".into(),
                },
            })?;

        let principal = if token_claims.sub.trim().is_empty() {
            None
        } else {
            Some(token_claims.sub.clone())
        };

        let sig_bytes = URL_SAFE_NO_PAD.decode(sig_b64).map_err(|_| AuthRefusal {
            verified_principal: principal.clone(),
            reason: "operator approval signature is malformed".into(),
        })?;
        if sig_bytes.len() != 64 {
            return Err(AuthRefusal {
                verified_principal: principal.clone(),
                reason: "operator approval signature is malformed".into(),
            });
        }
        let sig = Signature::from_slice(&sig_bytes).map_err(|_| AuthRefusal {
            verified_principal: principal.clone(),
            reason: "operator approval signature is malformed".into(),
        })?;
        if sig.normalize_s() != sig {
            return Err(AuthRefusal {
                verified_principal: principal.clone(),
                reason: "operator approval signature is not in low-S form".into(),
            });
        }
        let signing_input = format!("{user_token}.{approval_b64}");
        verifying_key
            .verify(signing_input.as_bytes(), &sig)
            .map_err(|_| AuthRefusal {
                verified_principal: principal.clone(),
                reason: "operator approval signature is invalid".into(),
            })?;

        let approval_bytes = URL_SAFE_NO_PAD
            .decode(approval_b64)
            .map_err(|_| AuthRefusal {
                verified_principal: principal.clone(),
                reason: "operator approval claims are malformed".into(),
            })?;
        let approval: ApprovalClaims =
            serde_json::from_slice(&approval_bytes).map_err(|_| AuthRefusal {
                verified_principal: principal.clone(),
                reason: "operator approval claims are malformed".into(),
            })?;

        if token_claims.kind != TokenKind::User || token_claims.on_behalf_of.is_some() {
            return Err(AuthRefusal {
                verified_principal: principal,
                reason: "only a human may attest a gate: delegated or agent proof refused".into(),
            });
        }
        if token_claims.twin.is_some() {
            return Err(AuthRefusal {
                verified_principal: principal,
                reason: "only a human may attest a gate: twin proof refused".into(),
            });
        }
        if token_claims.sub.trim().is_empty() {
            return Err(AuthRefusal {
                verified_principal: None,
                reason: "an attestation needs who decided and what they wrote".into(),
            });
        }
        if approval.sub != token_claims.sub
            || approval.jti != token_claims.jti
            || approval.approval_id.trim().is_empty()
        {
            return Err(AuthRefusal {
                verified_principal: principal,
                reason: "operator approval does not match the authenticated operator".into(),
            });
        }
        if approval.iat > now || now >= approval.exp {
            return Err(AuthRefusal {
                verified_principal: principal,
                reason: "operator approval has expired".into(),
            });
        }
        if approval.action != expected.action {
            return Err(AuthRefusal {
                verified_principal: principal,
                reason: format!(
                    "approval action mismatch: approved for {:?}, target is {:?}",
                    approval.action, expected.action
                ),
            });
        }
        if approval.runbook != expected.runbook {
            return Err(AuthRefusal {
                verified_principal: principal,
                reason: format!(
                    "approval runbook mismatch: approved for {:?}, target is {:?}",
                    approval.runbook, expected.runbook
                ),
            });
        }
        if approval.digest != expected.digest {
            return Err(AuthRefusal {
                verified_principal: principal,
                reason: format!(
                    "foreign artifact approval: approved for digest {}, target is {}",
                    approval.digest, expected.digest
                ),
            });
        }
        if approval.step != expected.step {
            return Err(AuthRefusal {
                verified_principal: principal,
                reason: format!(
                    "approval step mismatch: approved for {}, target is {}",
                    approval.step, expected.step
                ),
            });
        }
        if approval.env != expected.env {
            return Err(AuthRefusal {
                verified_principal: principal,
                reason: format!(
                    "approval environment mismatch: approved for {}, target is {}",
                    approval.env, expected.env
                ),
            });
        }

        let scopes: Vec<String> = approval
            .scopes
            .into_iter()
            .filter(|s| token_claims.scopes.iter().any(|ts| ts == s))
            .collect();

        Ok(VerifiedApproval {
            approver: token_claims.sub,
            approval_id: approval.approval_id,
            jti: token_claims.jti,
            scopes,
            target: expected.clone(),
            issued_at: approval.iat,
            expires_at: approval.exp.min(token_claims.exp),
        })
    }
}

/// The approval action that lets an operator issue a first-enrollment passkey grant.
pub const ENROLLMENT_ACTION: &str = "issue-enrollment-grant";
/// The scope an operator's token and approval must both carry to issue a first-enrollment grant.
pub const ENROLLMENT_SCOPE: &str = "passkey:enroll";

/// The approval target for a first-enrollment grant: bound to one subject in one environment. The subject sits
/// in `digest`, so an approval for one person verifies for no other.
pub fn enrollment_target(subject: &str, env: &str) -> ApprovalTarget {
    ApprovalTarget {
        action: ENROLLMENT_ACTION.into(),
        runbook: "passkey-enrollment".into(),
        digest: format!("subject:{subject}"),
        step: "first-enrollment".into(),
        env: env.into(),
    }
}

/// What the operator asks for: who to enroll, how long the grant lives, and whether a person who already holds
/// a passkey may enroll another with it.
#[derive(Debug, Clone)]
pub struct EnrollmentGrantRequest<'a> {
    pub subject: &'a str,
    pub env: &'a str,
    pub ttl_secs: u64,
    pub allow_existing: bool,
}

/// Why no grant was issued.
#[derive(Debug)]
pub enum EnrollmentGrantError {
    /// The operator proof was refused, or lacks [`ENROLLMENT_SCOPE`].
    Auth(AuthRefusal),
    /// The passkey store refused or failed to issue the grant.
    Passkey(PasskeyError),
}

/// Issue a first-enrollment passkey grant for `req.subject`, after verifying the operator's `melt-auth` proof
/// against [`enrollment_target`] at `now`. Only a human user token whose verified scopes include
/// [`ENROLLMENT_SCOPE`] may issue one. The grant text is returned once and is never logged here.
pub fn issue_enrollment_grant(
    verifier: &OperatorVerifier,
    proof: Option<&str>,
    now: u64,
    passkeys: &Passkeys,
    req: &EnrollmentGrantRequest<'_>,
) -> Result<EnrollmentGrant, EnrollmentGrantError> {
    let verified = verifier
        .verify(proof, now, &enrollment_target(req.subject, req.env))
        .map_err(EnrollmentGrantError::Auth)?;
    if !verified.scopes.iter().any(|s| s == ENROLLMENT_SCOPE) {
        return Err(EnrollmentGrantError::Auth(AuthRefusal {
            verified_principal: Some(verified.approver),
            reason: format!("issuing an enrollment grant needs the {ENROLLMENT_SCOPE} scope"),
        }));
    }
    passkeys
        .issue_enrollment_grant(&GrantRequest {
            subject: req.subject,
            operator: &verified.approver,
            ttl_secs: req.ttl_secs,
            allow_existing: req.allow_existing,
        })
        .map_err(EnrollmentGrantError::Passkey)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEED: [u8; 32] = [42u8; 32];
    const NOW: u64 = 1_700_000_000;

    fn test_target() -> ApprovalTarget {
        ApprovalTarget {
            action: "attest".into(),
            runbook: "app-upgrade".into(),
            digest: "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
                .into(),
            step: "prod:authorize-cutover".into(),
            env: "prod".into(),
        }
    }

    fn sample_req(target: ApprovalTarget) -> ApprovalIssueRequest {
        ApprovalIssueRequest {
            approval_id: "appr-uuid-1".into(),
            sub: "alice".into(),
            kind: TokenKind::User,
            scopes: vec!["cutover".into(), "deploy".into()],
            iat: NOW,
            token_exp: NOW + 3600,
            approval_exp: NOW + 1800,
            target,
            task_id: None,
            on_behalf_of: None,
            twin: None,
        }
    }

    #[test]
    fn valid_proof_verifies_successfully() {
        let auth = OperatorAuthority::from_seed("k1", &SEED);
        let verifier = auth.verifier();
        let target = test_target();
        let req = sample_req(target.clone());
        let proof = auth.issue_approval(&req).unwrap();

        let verified = verifier.verify(Some(&proof), NOW + 10, &target).unwrap();
        assert_eq!(verified.approver, "alice");
        assert_eq!(verified.approval_id, "appr-uuid-1");
        assert_eq!(verified.scopes, vec!["cutover", "deploy"]);
        assert_eq!(verified.target, target);
        assert_eq!(verified.issued_at, NOW);
        assert_eq!(verified.expires_at, NOW + 1800);
    }

    #[test]
    fn missing_or_malformed_proof_is_refused() {
        let auth = OperatorAuthority::from_seed("k1", &SEED);
        let verifier = auth.verifier();
        let target = test_target();

        assert_eq!(
            verifier.verify(None, NOW, &target).unwrap_err().reason,
            "missing operator approval proof"
        );
        assert_eq!(
            verifier.verify(Some(""), NOW, &target).unwrap_err().reason,
            "missing operator approval proof"
        );
        assert_eq!(
            verifier
                .verify(Some("a.b.c.d"), NOW, &target)
                .unwrap_err()
                .reason,
            "operator approval proof is malformed"
        );
    }

    #[test]
    fn unknown_key_is_refused() {
        let auth1 = OperatorAuthority::from_seed("k1", &SEED);
        let auth2 = OperatorAuthority::from_seed("k2", &[7u8; 32]);
        let verifier2 = auth2.verifier();
        let target = test_target();
        let proof = auth1.issue_approval(&sample_req(target.clone())).unwrap();

        let err = verifier2.verify(Some(&proof), NOW, &target).unwrap_err();
        assert!(err.reason.contains("unknown authority key"));
    }

    #[test]
    fn expired_proof_is_refused() {
        let auth = OperatorAuthority::from_seed("k1", &SEED);
        let verifier = auth.verifier();
        let target = test_target();
        let req = sample_req(target.clone());
        let proof = auth.issue_approval(&req).unwrap();

        let err = verifier
            .verify(Some(&proof), NOW + 2000, &target)
            .unwrap_err();
        assert_eq!(err.reason, "operator approval has expired");
        assert_eq!(err.verified_principal, Some("alice".into()));
    }

    #[test]
    fn non_human_and_delegated_tokens_are_refused() {
        let auth = OperatorAuthority::from_seed("k1", &SEED);
        let verifier = auth.verifier();
        let target = test_target();

        for kind in [TokenKind::Agent, TokenKind::Worker] {
            let mut req = sample_req(target.clone());
            req.kind = kind;
            let proof = auth.issue_approval(&req).unwrap();
            let err = verifier.verify(Some(&proof), NOW, &target).unwrap_err();
            assert!(
                err.reason.contains("delegated or agent proof refused"),
                "{err:?}"
            );
            assert_eq!(err.verified_principal, Some("alice".into()));
        }

        let mut delegated = sample_req(target.clone());
        delegated.kind = TokenKind::Delegated;
        delegated.token_exp = NOW + 600;
        delegated.approval_exp = NOW + 600;
        delegated.task_id = Some("task-1".into());
        delegated.on_behalf_of = Some("user-9".into());
        let proof = auth.issue_approval(&delegated).unwrap();
        let err = verifier.verify(Some(&proof), NOW, &target).unwrap_err();
        assert!(
            err.reason.contains("delegated or agent proof refused"),
            "{err:?}"
        );

        let mut twin = sample_req(target.clone());
        twin.twin = Some("twin-1".into());
        let proof = auth.issue_approval(&twin).unwrap();
        let err = verifier.verify(Some(&proof), NOW, &target).unwrap_err();
        assert!(err.reason.contains("twin proof refused"), "{err:?}");
    }

    #[test]
    fn target_mismatches_are_refused() {
        let auth = OperatorAuthority::from_seed("k1", &SEED);
        let verifier = auth.verifier();
        let target = test_target();
        let proof = auth.issue_approval(&sample_req(target.clone())).unwrap();

        let mut wrong_action = target.clone();
        wrong_action.action = "step".into();
        assert!(verifier
            .verify(Some(&proof), NOW, &wrong_action)
            .unwrap_err()
            .reason
            .contains("approval action mismatch"));

        let mut wrong_rb = target.clone();
        wrong_rb.runbook = "other-rb".into();
        assert!(verifier
            .verify(Some(&proof), NOW, &wrong_rb)
            .unwrap_err()
            .reason
            .contains("approval runbook mismatch"));

        let mut wrong_digest = target.clone();
        wrong_digest.digest =
            "sha256:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff".into();
        assert!(verifier
            .verify(Some(&proof), NOW, &wrong_digest)
            .unwrap_err()
            .reason
            .contains("foreign artifact approval"));

        let mut wrong_step = target.clone();
        wrong_step.step = "stage:report".into();
        assert!(verifier
            .verify(Some(&proof), NOW, &wrong_step)
            .unwrap_err()
            .reason
            .contains("approval step mismatch"));

        let mut wrong_env = target.clone();
        wrong_env.env = "stage".into();
        assert!(verifier
            .verify(Some(&proof), NOW, &wrong_env)
            .unwrap_err()
            .reason
            .contains("approval environment mismatch"));
    }
}
