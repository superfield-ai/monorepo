// SCOUT(melt-http-bearer-auth-checks-revocation) DOC: drop the "middleware that reads roles from a cookie"
// clause from this module doc if cookie_roles is deleted.
//! Cookie helpers: parse a `Cookie` header, build a hardened `Set-Cookie` value, set and clear a browser
//! session cookie (`melt_auth::session`), and a middleware that reads roles from a cookie so a demo can
//! simulate role switching.

use std::sync::Arc;

#[cfg(feature = "auth")]
use melt_auth::session::{Session, Sessions};

use crate::{header, BoxFuture, Middleware, Next, Request, Response};

/// Parse a `Cookie` request header into name and value pairs. Malformed pairs are skipped.
pub fn parse_cookies(header_value: &str) -> Vec<(String, String)> {
    header_value
        .split(';')
        .filter_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            let (k, v) = (k.trim(), v.trim().trim_matches('"'));
            (!k.is_empty()).then(|| (k.to_string(), v.to_string()))
        })
        .collect()
}

/// A cookie name or value is a RFC 6265 token or cookie-octet string. Anything that could
/// split a header or add an attribute (`;`, `,`, space, control characters, `"`, `\`) is refused.
fn valid_octets(s: &str) -> bool {
    s.bytes()
        .all(|b| b > 0x20 && b < 0x7f && !matches!(b, b'"' | b',' | b';' | b'\\'))
}

/// A `Set-Cookie` value that is always `HttpOnly; Secure; SameSite=Strict; Path=/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetCookie {
    name: String,
    value: String,
    max_age: Option<u64>,
}

impl SetCookie {
    /// None when the name is empty or the name or value holds a character that is not allowed.
    pub fn new(name: &str, value: &str) -> Option<SetCookie> {
        (!name.is_empty() && !name.contains('=') && valid_octets(name) && valid_octets(value)).then(
            || SetCookie {
                name: name.to_string(),
                value: value.to_string(),
                max_age: None,
            },
        )
    }

    /// A cookie that tells the browser to drop `name`.
    pub fn clear(name: &str) -> Option<SetCookie> {
        SetCookie::new(name, "").map(|c| c.max_age(0))
    }

    pub fn max_age(mut self, seconds: u64) -> SetCookie {
        self.max_age = Some(seconds);
        self
    }

    pub fn to_header_value(&self) -> String {
        let mut s = format!(
            "{}={}; Path=/; HttpOnly; Secure; SameSite=Strict",
            self.name, self.value
        );
        if let Some(m) = self.max_age {
            s.push_str(&format!("; Max-Age={m}"));
        }
        s
    }

    /// Append this cookie to a response as a `Set-Cookie` header.
    pub fn apply(&self, res: &mut Response) {
        if let Ok(v) = header::HeaderValue::from_str(&self.to_header_value()) {
            res.headers_mut().append(header::SET_COOKIE, v);
        }
    }
}

impl Request {
    /// The value of the named cookie, from any `Cookie` header on the request.
    pub fn cookie(&self, name: &str) -> Option<String> {
        self.head
            .headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(parse_cookies)
            .find(|(k, _)| k == name)
            .map(|(_, v)| v)
    }
}

// SCOUT(melt-http-bearer-auth-checks-revocation) REMOVE: copies an unsigned client cookie into `ctx.roles`, which
// `Router::require` trusts (MELT-N-7). Delete it, or move it behind a `demo` feature that feeds no permission check.
/// Fill `ctx.roles` from a comma-separated cookie such as `role=editor,viewer`. The cookie is
/// not signed, so this is for simulated role switching in demos. A request without the cookie
/// gets no roles.
pub fn cookie_roles(cookie_name: &str) -> Middleware {
    let name = cookie_name.to_string();
    Arc::new(move |mut req: Request, next: Next| -> BoxFuture<Response> {
        if let Some(v) = req.cookie(&name) {
            req.ctx.roles = v
                .split(',')
                .map(str::trim)
                .filter(|r| !r.is_empty())
                .map(str::to_string)
                .collect();
        }
        next.run(req)
    })
}

/// Append the `Set-Cookie` that carries a new browser session: `HttpOnly; Secure; SameSite=Strict; Path=/`
/// with a `Max-Age` no longer than the session token's lifetime. A login handler calls this after it has
/// verified the person and called [`Sessions::issue`].
#[cfg(feature = "auth")]
pub fn set_session_cookie(res: &mut Response, sessions: &Sessions, session: &Session) {
    if let Ok(v) = header::HeaderValue::from_str(&sessions.set_cookie_header(session)) {
        res.headers_mut().append(header::SET_COOKIE, v);
    }
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
}

/// Append the `Set-Cookie` that clears the browser session cookie (`Max-Age=0`).
#[cfg(feature = "auth")]
pub fn clear_session_cookie(res: &mut Response, sessions: &Sessions) {
    if let Ok(v) = header::HeaderValue::from_str(&sessions.clear_cookie_header()) {
        res.headers_mut().append(header::SET_COOKIE, v);
    }
}
