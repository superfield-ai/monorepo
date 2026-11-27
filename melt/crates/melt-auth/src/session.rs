//! Browser sessions: a signed ES256 user token carried in an HttpOnly cookie.
//! Blueprint: AUTH-D-009, AUTH-C-005, AUTH-C-026, AUTH-C-032.
//!
//! A browser signs in on its own origin. The server verifies the person by some means (a password or a passkey
//! through [`crate::password::Passwords`], or an app's own check that first asks
//! [`crate::password::Passwords::must_rotate`]), then issues a session for that subject here. The token is
//! a `User`-class token from the shared [`Issuer`], so its lifetime is capped at one hour. The cookie is
//! always `HttpOnly; Secure; SameSite=Strict; Path=/` with a `Max-Age` no longer than the token's lifetime,
//! so script cannot read it and a page on another site cannot send it.
//!
//! `SameSite=Strict` is not enough on its own. A sibling subdomain (`evil.example.test` beside
//! `app.example.test`) is the same site, so a page there can send a state-changing request that carries the
//! cookie. An app that serves cookie sessions must therefore put `melt_http::origin_check` in front of
//! `melt_http::session_auth`: it refuses with 403 any request but GET, HEAD, and OPTIONS whose `Origin` is not the
//! app's configured web origin, or whose `Sec-Fetch-Site` is `same-site` or `cross-site`. See "Origin check" in
//! `docs/design/http.md`.
//!
//! Every request with the cookie goes through [`Sessions::authenticate`]: the signature, the class, the
//! expiry, and the revocation table are all checked, every time. The authenticator's cache of user tokens is
//! switched off here, so a logout takes effect on the very next request on every process. If the revocation
//! store cannot be reached the request is denied, never allowed (AUTH-D-009). [`Sessions::revoke`] records a
//! logout, and [`Sessions::clear_cookie_header`] tells the browser to drop the cookie.
//!
//! Every sign-in path issues through this type, so two checks hold on all of them (AUTH-P-001 as amended
//! 7 November 2026, AUTH-D-010):
//!
//! - The pre-issue hook ([`Sessions::with_pre_issue`]) runs before any session is issued, full or restricted.
//!   An app answers [`PreIssue::Refuse`] for a disabled account, and nothing is issued.
//! - A restricted session ([`Sessions::issue_restricted`]) carries [`RESTRICTED_SCOPE`]. A must-rotate subject gets
//!   one on every sign-in path: [`crate::password::Passwords::sign_in`] and
//!   [`crate::password::Passwords::passkey_sign_in`] both issue it while the password is still must-rotate.
//!   [`Sessions::authenticate`], the check every ordinary route runs, refuses it. Only
//!   [`Sessions::authenticate_for`] with a [`RestrictedAction`] accepts it: rotating the password, registering
//!   a passkey on the session's own subject, reading its own identity, and signing out. No caller can put the scope
//!   on a full session. [`Sessions::check`] tells a full session from a restricted one in one lookup, so
//!   `melt_http::session_auth_with` can answer a restricted session 403 on an ordinary route.

use crate::authenticator::{AuthError, Authenticator, Denial, RevocationStore};
use crate::token::{Claims, IssueRequest, Issuer, TokenError, TokenKind, Verifier};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

/// The scope that marks a restricted session. Only [`Sessions::issue_restricted`] puts it on a token.
pub const RESTRICTED_SCOPE: &str = "melt:must-rotate";

/// What a restricted session may still do. Nothing else accepts it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestrictedAction {
    /// Rotate the session subject's own password (`crate::password::Passwords::rotate`).
    RotatePassword,
    /// Register a passkey on the session subject's own subject (`crate::passkey::Passkeys::begin_own_registration`).
    RegisterPasskey,
    /// Read the session subject's own identity, such as a "who am I" route that shows the change-password screen.
    /// The route answers from `claims` only.
    ReadOwnIdentity,
    /// End the session itself ([`Sessions::revoke`] on its own claims, `melt_http::session_logout`).
    SignOut,
}

/// What [`Sessions::check`] found: a full session or a restricted one. Both passed the signature, class, expiry,
/// and revocation checks.
#[derive(Debug, Clone)]
pub enum SessionCheck {
    Full(Claims),
    Restricted(Claims),
}

/// The app's answer before a session is issued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreIssue {
    Allow,
    /// Issue nothing, for example because the account is disabled. An app whose own check fails answers this too.
    Refuse,
}

/// Whether `claims` are a restricted session's.
pub fn is_restricted(claims: &Claims) -> bool {
    claims.scopes.iter().any(|s| s == RESTRICTED_SCOPE)
}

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
    /// The app's pre-issue hook refused the subject, so no session was issued.
    Refused,
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SessionError::Config(m) => write!(f, "session configuration: {m}"),
            SessionError::Issue(e) => write!(f, "session token: {e}"),
            SessionError::Refused => f.write_str("sign-in refused"),
        }
    }
}

impl std::error::Error for SessionError {}

type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;
type Hook = Arc<dyn Fn(&str) -> PreIssue + Send + Sync>;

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
    pre_issue: Hook,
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
            pre_issue: Arc::new(|_| PreIssue::Allow),
        })
    }

    /// The app's pre-issue hook, such as an account-enabled check. It runs before every session this type issues,
    /// full or restricted, so it covers every sign-in path: password, passkey, and rotation.
    pub fn with_pre_issue(
        mut self,
        hook: impl Fn(&str) -> PreIssue + Send + Sync + 'static,
    ) -> Sessions {
        self.pre_issue = Arc::new(hook);
        self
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

    /// Issue a session for `sub`, a subject the caller has already verified. The token is `User` class. The
    /// pre-issue hook runs first. [`RESTRICTED_SCOPE`] is refused here: only [`Sessions::issue_restricted`] sets it.
    pub fn issue(&self, sub: &str, scopes: &[&str]) -> Result<Session, SessionError> {
        if scopes.contains(&RESTRICTED_SCOPE) {
            return Err(SessionError::Config(
                "the restricted scope is issued only by issue_restricted",
            ));
        }
        self.issue_checked(sub, scopes)
    }

    /// Issue a restricted session for `sub`: a must-rotate password sign-in. Only
    /// [`Sessions::authenticate_for`] accepts it. The pre-issue hook runs first.
    pub fn issue_restricted(&self, sub: &str) -> Result<Session, SessionError> {
        self.issue_checked(sub, &[RESTRICTED_SCOPE])
    }

    fn issue_checked(&self, sub: &str, scopes: &[&str]) -> Result<Session, SessionError> {
        if (self.pre_issue)(sub) != PreIssue::Allow {
            return Err(SessionError::Refused);
        }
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
    ///
    /// A restricted session is refused here, like a forged one: every ordinary route refuses it.
    pub fn authenticate(&self, token: &str) -> Result<Claims, AuthError> {
        let claims = self.authenticate_any(token).map_err(|d| d.error)?;
        if is_restricted(&claims) {
            return Err(AuthError::Unauthenticated);
        }
        Ok(claims)
    }

    /// As [`Sessions::authenticate`], for a route that does `action`. It accepts a full session, and also a
    /// restricted one, because rotating the password and registering a passkey are what a restricted session is for.
    /// The route must act on `claims.sub` only.
    pub fn authenticate_for(
        &self,
        token: &str,
        action: RestrictedAction,
    ) -> Result<Claims, AuthError> {
        match action {
            RestrictedAction::RotatePassword
            | RestrictedAction::RegisterPasskey
            | RestrictedAction::ReadOwnIdentity
            | RestrictedAction::SignOut => self.authenticate_any(token).map_err(|d| d.error),
        }
    }

    /// Check a cookie's token once, as [`Sessions::authenticate`] does, and say whether the session is full or
    /// restricted, so a caller can refuse a restricted session with its own answer (`melt_http::session_auth_with`
    /// answers 403) without a second revocation lookup. A caller that acts on a `Restricted` answer must act only as
    /// a [`RestrictedAction`] allows, on `claims.sub` only.
    pub fn check(&self, token: &str) -> Result<SessionCheck, AuthError> {
        self.check_explained(token).map_err(|d| d.error)
    }

    /// [`Sessions::check`], the same single check, whose refusal also says why the verifier refused the token
    /// ([`Denial::fault`]), so a server can log it. The client answer must not depend on it (AUTH-C-032).
    pub fn check_explained(&self, token: &str) -> Result<SessionCheck, Denial> {
        let claims = self.authenticate_any(token)?;
        Ok(if is_restricted(&claims) {
            SessionCheck::Restricted(claims)
        } else {
            SessionCheck::Full(claims)
        })
    }

    fn authenticate_any(&self, token: &str) -> Result<Claims, Denial> {
        let claims = self.authenticator.authenticate_claims_explained(token)?;
        if claims.kind != TokenKind::User {
            return Err(AuthError::Unauthenticated.into());
        }
        Ok(claims)
    }

    /// End a session: record its token as revoked until it would have expired anyway.
    pub fn revoke(&self, claims: &Claims) -> Result<(), AuthError> {
        self.authenticator.revoke(claims, "sign out")
    }

    /// The `Set-Cookie` value that carries `session`. `SameSite=Strict` still lets a sibling subdomain send it, so
    /// the routes it reaches need `melt_http::origin_check` (module docs).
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
