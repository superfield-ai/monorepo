//! Browser sessions: a signed ES256 user token carried in an HttpOnly cookie.
//! Blueprint: AUTH-D-009, AUTH-C-005, AUTH-C-026, AUTH-C-032.
//!
//! A browser signs in on its own origin. The server verifies the person by some means (a passkey through
//! [`crate::passkey`], or an app's own check), then calls [`Sessions::issue`] for that subject. The token is
//! a `User`-class token from the shared [`Issuer`], so its lifetime is capped at one hour. The cookie is
//! always `HttpOnly; Secure; SameSite=Strict; Path=/` with a `Max-Age` no longer than the token's lifetime,
//! so script cannot read it and another site cannot send it.
//!
//! Every request with the cookie goes through [`Sessions::authenticate`]: the signature, the class, the
//! expiry, and the revocation table are all checked, every time. The authenticator's cache of user tokens is
//! switched off here, so a logout takes effect on the very next request on every process. If the revocation
//! store cannot be reached the request is denied, never allowed (AUTH-D-009). [`Sessions::revoke`] records a
//! logout, and [`Sessions::clear_cookie_header`] tells the browser to drop the cookie.

use crate::authenticator::{AuthError, Authenticator, RevocationStore};
use crate::token::{Claims, IssueRequest, Issuer, TokenError, TokenKind, Verifier};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

/// Longest a browser session lives. It is the `User` token cap.
pub const SESSION_MAX_TTL_SECS: u64 = 3600;
/// The default cookie name. The `__Host-` prefix makes a browser refuse the cookie unless it is `Secure`,
/// has `Path=/`, and names no `Domain`, which is exactly the cookie this module builds.
pub const DEFAULT_COOKIE_NAME: &str = "__Host-melt-session";

/// An issued session: the token to put in the cookie, its claims, and the cookie's lifetime.
#[derive(Debug, Clone)]
pub struct Session {
    pub token: String,
    pub claims: Claims,
    pub max_age_secs: u64,
}

#[derive(Debug)]
pub enum SessionError {
    /// The lifetime is zero or longer than [`SESSION_MAX_TTL_SECS`], or the cookie name is not a cookie token.
    Config(&'static str),
    /// The token could not be issued, for example a malformed scope.
    Issue(TokenError),
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SessionError::Config(m) => write!(f, "session configuration: {m}"),
            SessionError::Issue(e) => write!(f, "session token: {e}"),
        }
    }
}

impl std::error::Error for SessionError {}

type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

fn system_clock() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// A cookie name is an RFC 6265 token: visible ASCII with no separators.
fn valid_cookie_name(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|b| {
            b > 0x20
                && b < 0x7f
                && !matches!(
                    b,
                    b'(' | b')'
                        | b'<'
                        | b'>'
                        | b'@'
                        | b','
                        | b';'
                        | b':'
                        | b'\\'
                        | b'"'
                        | b'/'
                        | b'['
                        | b']'
                        | b'?'
                        | b'='
                        | b'{'
                        | b'}'
                )
        })
}

/// Issues, checks, and ends browser sessions.
pub struct Sessions {
    issuer: Issuer,
    authenticator: Authenticator,
    ttl_secs: u64,
    cookie_name: String,
    clock: Clock,
}

impl Sessions {
    /// `issuer` signs session tokens. `verifier` holds the keys that may have signed them. `store` is the
    /// revocation table, reached as the app role. `ttl_secs` is the session lifetime, at most one hour.
    pub fn new(
        issuer: Issuer,
        verifier: Verifier,
        store: RevocationStore,
        ttl_secs: u64,
    ) -> Result<Sessions, SessionError> {
        if ttl_secs == 0 || ttl_secs > SESSION_MAX_TTL_SECS {
            return Err(SessionError::Config(
                "the session lifetime must be between 1 and 3600 seconds",
            ));
        }
        Ok(Sessions {
            issuer,
            // Revocation is checked on every request: a logout must end the session at once.
            authenticator: Authenticator::new(verifier, store).with_cache_ttl(Duration::ZERO),
            ttl_secs,
            cookie_name: DEFAULT_COOKIE_NAME.to_string(),
            clock: Arc::new(system_clock),
        })
    }

    /// Use another cookie name, such as an app's existing one.
    pub fn with_cookie_name(mut self, name: &str) -> Result<Sessions, SessionError> {
        if !valid_cookie_name(name) {
            return Err(SessionError::Config(
                "the cookie name is not a cookie token",
            ));
        }
        self.cookie_name = name.to_string();
        Ok(self)
    }

    /// Replace the clock, in seconds since the Unix epoch. Issue and verification both read it. For tests.
    pub fn with_clock(mut self, clock: impl Fn() -> u64 + Send + Sync + 'static) -> Sessions {
        let clock: Clock = Arc::new(clock);
        let c = clock.clone();
        self.authenticator = self.authenticator.with_clock(move || c());
        self.clock = clock;
        self
    }

    pub fn cookie_name(&self) -> &str {
        &self.cookie_name
    }

    pub fn ttl_secs(&self) -> u64 {
        self.ttl_secs
    }

    /// Issue a session for `sub`, a subject the caller has already verified. The token is `User` class.
    pub fn issue(&self, sub: &str, scopes: &[&str]) -> Result<Session, SessionError> {
        let req =
            IssueRequest::new(TokenKind::User, sub, self.ttl_secs, (self.clock)()).scopes(scopes);
        let (token, claims) = self.issuer.issue(&req).map_err(SessionError::Issue)?;
        let max_age_secs = claims.exp.saturating_sub(claims.iat).min(self.ttl_secs);
        Ok(Session {
            token,
            claims,
            max_age_secs,
        })
    }

    /// Check a cookie's token: signature, expiry, class, and revocation, every time. Only a `User` token is a
    /// session. Every refusal but a store outage is `Unauthenticated`, `Expired`, or `Revoked`; callers answer
    /// 401 to all three alike.
    pub fn authenticate(&self, token: &str) -> Result<Claims, AuthError> {
        let claims = self.authenticator.authenticate_claims(token)?;
        if claims.kind != TokenKind::User {
            return Err(AuthError::Unauthenticated);
        }
        Ok(claims)
    }

    /// End a session: record its token as revoked until it would have expired anyway.
    pub fn revoke(&self, claims: &Claims) -> Result<(), AuthError> {
        self.authenticator.revoke(claims, "sign out")
    }

    /// The `Set-Cookie` value that carries `session`.
    pub fn set_cookie_header(&self, session: &Session) -> String {
        format!(
            "{}={}; Path=/; HttpOnly; Secure; SameSite=Strict; Max-Age={}",
            self.cookie_name, session.token, session.max_age_secs
        )
    }

    /// The `Set-Cookie` value that tells the browser to drop the session cookie.
    pub fn clear_cookie_header(&self) -> String {
        format!(
            "{}=; Path=/; HttpOnly; Secure; SameSite=Strict; Max-Age=0",
            self.cookie_name
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookie_names_are_tokens() {
        assert!(valid_cookie_name("__Host-melt-session"));
        assert!(valid_cookie_name("sid"));
        for bad in ["", "a b", "a;b", "a=b", "a,b", "a\"b"] {
            assert!(!valid_cookie_name(bad), "{bad:?}");
        }
    }
}
