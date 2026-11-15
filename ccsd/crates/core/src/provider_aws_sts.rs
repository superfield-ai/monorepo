//! An AWS STS AssumeRole adapter behind the provider interface (ADR 0002,
//! "AWS STS AssumeRole", the second provider contract spike of milestone M3).
//!
//! It is a [`ProviderAdapter`] for a provider broker process. Honest scope.
//! Built against an in-process fixture STS only:
//!
//! * No real AWS account, role, key or endpoint was used. The fixture answers
//!   the JSON form of the `AssumeRole` query. Whether real STS answers this
//!   way for the headers sent here is not proven.
//! * The SigV4 signer is a trait ([`StsSigner`]). ADR 0002 says core signs only
//!   the configured STS request and exposes no general AWS signer. That core
//!   operation is not built, so no signer here holds an AWS key and no
//!   production signer exists.
//! * STS has no individual revocation. [`ProviderAdapter::revoke`] sends no
//!   request and reports [`RevokeOutcome::Unsupported`]. A copied credential
//!   stays valid until the provider expiry, and core labels the lease so. The
//!   adapter never reports `Confirmed`.
//! * STS does not list what a session may do. The adapter sends a session
//!   policy built from the scopes it keeps, so the grant it reports is the
//!   policy it sent. It reports [`ScopeAssurance::Verified`] only when STS
//!   answers that a policy was packed (`PackedPolicySize` above zero). A
//!   missing or zero size means the role's own permissions may apply, so the
//!   grant is reported empty and unverified and core rejects it.
//! * Scopes outside the role's configured ceiling are dropped before the call.
//!   The grant is then narrower than the request. The report says so and core
//!   accepts a subset. A request with nothing inside the ceiling sends nothing.
//! * `inspect` stays the default (`Unsupported`): STS has no lookup of a lost
//!   session by name short of CloudTrail, which is not used.
//! * Scope strings are `service:Action`. A wildcard is refused, so a scope can
//!   never widen into a family of actions.

use std::collections::BTreeSet;

use serde_json::{json, Value};
use zeroize::Zeroizing;

use crate::provider::{
    MintIntent, ProviderAdapter, ProviderCapabilities, ProviderError, ProviderGrant,
    RevocationMode, RevokeOutcome, ScopeAssurance,
};
use crate::provider_github::{parse_utc, HttpRequest, HttpTransport, TransportError};

/// STS refuses an AssumeRole duration under fifteen minutes.
pub const STS_MIN_DURATION_SECS: u64 = 900;

/// Signs one STS request (SigV4 in production) and returns the headers to add.
/// The real signer is core's typed operation. The adapter holds no AWS key.
pub trait StsSigner {
    fn sign(&self, method: &str, path: &str, body: &[u8]) -> Option<Vec<(String, String)>>;
}

pub struct AwsSts<T, S> {
    pub transport: T,
    pub signer: S,
    pub role_arn: String,
    /// Scopes this role may be asked for, as `service:Action`.
    pub scopes: BTreeSet<String>,
    /// The role's configured maximum session length (STS allows up to 43200).
    pub max_duration_secs: u64,
}

/// `s3:GetObject` is valid. A wildcard, a space or a missing part is not.
fn action_of(scope: &str) -> Option<&str> {
    let (svc, act) = scope.split_once(':')?;
    let ok_svc = !svc.is_empty()
        && svc
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    let ok_act = !act.is_empty() && act.bytes().all(|b| b.is_ascii_alphanumeric());
    (ok_svc && ok_act).then_some(scope)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn pct(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

impl<T: HttpTransport, S: StsSigner> ProviderAdapter for AwsSts<T, S> {
    fn capabilities(&self, _identity: &str) -> Option<ProviderCapabilities> {
        Some(ProviderCapabilities {
            scopes: self.scopes.clone(),
            min_lifetime_secs: STS_MIN_DURATION_SECS,
            max_lifetime_secs: self.max_duration_secs.min(43_200),
            revocation: RevocationMode::Unsupported,
        })
    }

    fn mint(&self, intent: &MintIntent) -> Result<ProviderGrant, ProviderError> {
        let secs = intent.requested_upstream_secs;
        if secs < STS_MIN_DURATION_SECS || secs > self.max_duration_secs.min(43_200) {
            return Err(ProviderError::NotIssued);
        }
        // Any malformed scope refuses the whole request. A scope outside the
        // role's ceiling is dropped and the grant is reported narrower.
        let mut keep = BTreeSet::new();
        for s in &intent.scopes {
            action_of(s).ok_or(ProviderError::NotIssued)?;
            if self.scopes.contains(s) {
                keep.insert(s.clone());
            }
        }
        if keep.is_empty() {
            return Err(ProviderError::NotIssued);
        }
        let policy = json!({
            "Version": "2012-10-17",
            "Statement": [{
                "Effect": "Allow",
                "Action": keep.iter().collect::<Vec<_>>(),
                "Resource": "*",
            }],
        })
        .to_string();
        let body = format!(
            "Action=AssumeRole&Version=2011-06-15&RoleArn={}&RoleSessionName=ccsd-{}&DurationSeconds={}&Policy={}",
            pct(&self.role_arn),
            hex(&intent.operation_id),
            secs,
            pct(&policy)
        )
        .into_bytes();
        let mut headers = self
            .signer
            .sign("POST", "/", &body)
            .ok_or(ProviderError::NotIssued)?;
        headers.push((
            "Content-Type".into(),
            "application/x-www-form-urlencoded".into(),
        ));
        headers.push(("Accept".into(), "application/json".into()));
        let req = HttpRequest {
            method: "POST",
            path: "/".into(),
            headers,
            body,
        };
        let resp = self.transport.send(&req).map_err(|e| match e {
            TransportError::NotSent => ProviderError::NotIssued,
            TransportError::Ambiguous => ProviderError::Ambiguous,
        })?;
        match resp.status {
            200 => {}
            // A server fault may have created the session before it failed.
            500..=599 => return Err(ProviderError::Ambiguous),
            // Understood and refused (AccessDenied, a bad duration): nothing issued.
            _ => return Err(ProviderError::NotIssued),
        }
        let v: Value = serde_json::from_slice(&resp.body).map_err(|_| ProviderError::Ambiguous)?;
        let c = &v["Credentials"];
        let key = c["AccessKeyId"].as_str().ok_or(ProviderError::Ambiguous)?;
        let secret = c["SecretAccessKey"]
            .as_str()
            .ok_or(ProviderError::Ambiguous)?;
        let token = c["SessionToken"].as_str().ok_or(ProviderError::Ambiguous)?;
        let expires = c["Expiration"]
            .as_str()
            .and_then(parse_utc)
            .ok_or(ProviderError::Ambiguous)?;
        let packed = v["PackedPolicySize"].as_u64().unwrap_or(0) > 0;
        let (granted, assurance) = if packed {
            (keep, ScopeAssurance::Verified)
        } else {
            (BTreeSet::new(), ScopeAssurance::Unverified)
        };
        // The three values together are the credential. The key id is the
        // handle: it names the session but cannot revoke it.
        let secret = json!({
            "AccessKeyId": key, "SecretAccessKey": secret, "SessionToken": token,
        })
        .to_string();
        Ok(ProviderGrant {
            secret: Zeroizing::new(secret.into_bytes()),
            handle: Zeroizing::new(key.as_bytes().to_vec()),
            granted_scopes: granted,
            provider_expires_at: expires,
            scope_assurance: assurance,
        })
    }

    fn revoke(&self, _handle: &[u8], _operation_id: &[u8; 16]) -> RevokeOutcome {
        // STS cannot revoke one session. Never claim otherwise.
        RevokeOutcome::Unsupported
    }
}

#[cfg(test)]
#[path = "provider_aws_sts_tests.rs"]
mod provider_aws_sts_tests;
