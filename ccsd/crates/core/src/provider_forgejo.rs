//! A Forgejo personal access token adapter behind the provider interface
//! (ADR 0002), the real provider of the M2 evidence at the tier
//! local-forge-provider (`ccsd-m2-working-execution-path`, `ccsd/docs/plan.md`).
//!
//! This is a [`ProviderAdapter`], so it runs in a provider broker process and
//! talks to core only through the provider wire. Core sees the scopes Forgejo
//! says it granted, the expiry and a digest of the handle. The token is the
//! credential. The handle is the token's numeric id at Forgejo, which revokes
//! it by `DELETE /api/v1/users/USER/tokens/ID` with the administrator's
//! credential.
//!
//! What Forgejo enforces and what ccsd enforces (Forgejo 11):
//!
//! * Scope: Forgejo. A token carries Forgejo's own scopes (`read:repository`,
//!   `write:issue`, ...) and Forgejo answers 403 for a call outside them. The
//!   adapter reports the scopes in Forgejo's reply, never the ones it asked for.
//! * Repository: Forgejo, through the account. A Forgejo 11 token cannot name
//!   a repository, so the token is minted for one account (`user`) whose only
//!   private repository is the reserved one. Forgejo answers 404 for another
//!   account's private repository.
//! * Revocation: Forgejo. After the delete Forgejo answers 401 for the token.
//! * Expiry: ccsd. A Forgejo 11 access token has no expiry field and never
//!   expires. The adapter reports `provider_expires_at` as the mint time plus
//!   the reserved lifetime, and the broker revokes the token at Forgejo by that
//!   time (`provider_broker::Expiry::Broker`). A broker that dies before then
//!   leaves the token valid at Forgejo until someone deletes it. This is the
//!   difference to a provider that expires its own credentials.
//!
//! The administrator's credential is the broker's root for this provider. It
//! is read from a file outside the repository by the broker
//! (`ccsd-provider-broker --forgejo-admin-file`), held in a zeroizing buffer
//! and never formatted. Unlike the GitHub App key, core does not hold it.

use std::collections::BTreeSet;

use base64::Engine;
use serde_json::{json, Value};
use zeroize::Zeroizing;

use crate::provider::{
    MintIntent, ProviderAdapter, ProviderCapabilities, ProviderError, ProviderGrant,
    RevocationMode, RevokeOutcome, ScopeAssurance,
};
use crate::provider_github::{HttpRequest, HttpTransport, TransportError};
use crate::runtime::Clock;

/// The prefix of the name of every token the adapter mints. The name also
/// holds the operation id and the expiry, so an operator can find a token a
/// dead broker left behind.
pub const TOKEN_NAME_PREFIX: &str = "ccsd-";

/// True for a Forgejo token scope the adapter may ask for: `read:NAME` or
/// `write:NAME` with a lowercase name. `all` and `sudo`-like scopes are never
/// asked for.
pub fn forgejo_scope(s: &str) -> bool {
    match s.split_once(':') {
        Some((level, name)) => {
            matches!(level, "read" | "write")
                && !name.is_empty()
                && name.len() <= 32
                && name.bytes().all(|b| b.is_ascii_lowercase())
        }
        None => false,
    }
}

/// True for a Forgejo account name the adapter puts in a path.
pub fn valid_user(u: &str) -> bool {
    !u.is_empty()
        && u.len() <= 40
        && u.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        && !u.starts_with('.')
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// The `Authorization` value for HTTP basic authentication of `user:password`.
pub fn basic_auth(user_password: &[u8]) -> Zeroizing<String> {
    let mut out = Zeroizing::new(String::from("Basic "));
    out.push_str(&base64::engine::general_purpose::STANDARD.encode(user_password));
    out
}

pub struct Forgejo<T> {
    pub transport: T,
    pub clock: Clock,
    /// `Basic ...` of the site administrator ([`basic_auth`]). Never printed.
    pub admin_auth: Zeroizing<String>,
    /// The account every token is minted for.
    pub user: String,
    /// Scopes this account may be asked for.
    pub scopes: BTreeSet<String>,
    pub min_lifetime_secs: u64,
    pub max_lifetime_secs: u64,
}

impl<T> std::fmt::Debug for Forgejo<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Forgejo")
            .field("admin_auth", &"<redacted>")
            .field("user", &self.user)
            .field("scopes", &self.scopes)
            .finish()
    }
}

impl<T: HttpTransport> Forgejo<T> {
    fn headers(&self) -> Vec<(String, String)> {
        vec![
            ("Authorization".into(), self.admin_auth.to_string()),
            ("Accept".into(), "application/json".into()),
            ("User-Agent".into(), "ccsd-provider-broker".into()),
        ]
    }
}

impl<T: HttpTransport> ProviderAdapter for Forgejo<T> {
    fn capabilities(&self, _identity: &str) -> Option<ProviderCapabilities> {
        Some(ProviderCapabilities {
            scopes: self.scopes.clone(),
            min_lifetime_secs: self.min_lifetime_secs,
            max_lifetime_secs: self.max_lifetime_secs,
            revocation: RevocationMode::Supported,
        })
    }

    fn mint(&self, intent: &MintIntent) -> Result<ProviderGrant, ProviderError> {
        if !valid_user(&self.user)
            || intent.scopes.is_empty()
            || !intent.scopes.iter().all(|s| forgejo_scope(s))
        {
            return Err(ProviderError::NotIssued);
        }
        // Forgejo keeps no expiry, so ccsd's deadline is the mint time plus
        // the reserved lifetime, never more.
        let expires = (self.clock)().saturating_add(intent.requested_upstream_secs);
        let mut headers = self.headers();
        headers.push(("Content-Type".into(), "application/json".into()));
        let req = HttpRequest {
            method: "POST",
            path: format!("/api/v1/users/{}/tokens", self.user),
            headers,
            body: json!({
                "name": format!("{TOKEN_NAME_PREFIX}{}-{expires}", hex(&intent.operation_id)),
                "scopes": intent.scopes.iter().collect::<Vec<_>>(),
            })
            .to_string()
            .into_bytes(),
        };
        let resp = self.transport.send(&req).map_err(|e| match e {
            TransportError::NotSent => ProviderError::NotIssued,
            TransportError::Ambiguous => ProviderError::Ambiguous,
        })?;
        match resp.status {
            201 => {}
            // A server error may have stored a token before it failed.
            500..=599 => return Err(ProviderError::Ambiguous),
            // Refused (bad credential, unknown account, bad scope, a name
            // already taken): nothing was issued.
            _ => return Err(ProviderError::NotIssued),
        }
        let body: Value =
            serde_json::from_slice(&resp.body).map_err(|_| ProviderError::Ambiguous)?;
        let token = body["sha1"]
            .as_str()
            .filter(|t| !t.is_empty())
            .ok_or(ProviderError::Ambiguous)?;
        let id = body["id"].as_u64().ok_or(ProviderError::Ambiguous)?;
        // The scopes Forgejo says the token carries, never the ones asked for.
        let (granted, assurance) = match body["scopes"].as_array() {
            Some(a) if !a.is_empty() && a.iter().all(Value::is_string) => (
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect::<BTreeSet<_>>(),
                ScopeAssurance::Verified,
            ),
            _ => (BTreeSet::new(), ScopeAssurance::Unverified),
        };
        Ok(ProviderGrant {
            secret: Zeroizing::new(token.as_bytes().to_vec()),
            handle: Zeroizing::new(id.to_string().into_bytes()),
            granted_scopes: granted,
            provider_expires_at: expires,
            scope_assurance: assurance,
        })
    }

    fn revoke(&self, handle: &[u8], _operation_id: &[u8; 16]) -> RevokeOutcome {
        let id = match std::str::from_utf8(handle).ok().map(str::parse::<u64>) {
            Some(Ok(id)) if id > 0 => id,
            _ => return RevokeOutcome::Failed,
        };
        if !valid_user(&self.user) {
            return RevokeOutcome::Failed;
        }
        let req = HttpRequest {
            method: "DELETE",
            path: format!("/api/v1/users/{}/tokens/{id}", self.user),
            headers: self.headers(),
            body: Vec::new(),
        };
        match self.transport.send(&req) {
            // Deleted now, or already gone: either way Forgejo refuses it.
            Ok(r) if r.status == 204 || r.status == 404 => RevokeOutcome::Confirmed,
            Ok(r) if r.status >= 500 => RevokeOutcome::Pending,
            Ok(_) => RevokeOutcome::Failed,
            Err(TransportError::NotSent) => RevokeOutcome::Failed,
            Err(TransportError::Ambiguous) => RevokeOutcome::Pending,
        }
    }
}

#[cfg(test)]
#[path = "provider_forgejo_tests.rs"]
mod provider_forgejo_tests;
