//! ES256 tokens with a pinned algorithm (blueprint AUTH-P-009, AUTH-D-002, AUTH-X-002, AUTH-X-001, IMPL-AUTH-RS-005/006/030).
//!
//! Written here on purpose and small. The blueprint forbids a general JWT library because such libraries
//! read the algorithm from the token and have shipped `alg: none` and HS256-key-confusion bugs. This module
//! has one algorithm, fixed in code. The header's `alg` is never used to choose anything: it must equal
//! `ES256` or the token is refused. The signature primitive is `p256`, a named crypto exception.
//!
//! Wire format: `base64url(header).base64url(payload).base64url(r || s)`, no padding, 64 byte signature.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use p256::ecdsa::signature::{Signer as _, Verifier as _};
use p256::ecdsa::{Signature, SigningKey, VerifyingKey};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fmt;

/// The only algorithm. Not configurable at runtime (AUTH-C-023).
pub const ALG: &str = "ES256";
pub const MAX_TOKEN_BYTES: usize = 8 * 1024;
/// How far in the future an `iat` may be, to allow for clock drift between hosts.
pub const CLOCK_SKEW_SECS: u64 = 30;
pub(crate) const MAX_SCOPES: usize = 64;
/// Twin credentials are short lived whatever their class (AUTH-D-005).
pub const TWIN_MAX_TTL_SECS: u64 = 3600;
const MAX_SCOPE_LEN: usize = 128;

/// The four credential classes. They never merge (AUTH-P-004). Twin access is a scope, not a class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    User,
    Agent,
    Worker,
    Delegated,
}

impl TokenKind {
    pub fn as_str(self) -> &'static str {
        match self {
            TokenKind::User => "user",
            TokenKind::Agent => "agent",
            TokenKind::Worker => "worker",
            TokenKind::Delegated => "delegated",
        }
    }

    fn parse(s: &str) -> Option<TokenKind> {
        Some(match s {
            "user" => TokenKind::User,
            "agent" => TokenKind::Agent,
            "worker" => TokenKind::Worker,
            "delegated" => TokenKind::Delegated,
            _ => return None,
        })
    }

    /// Longest lifetime this class may have, in seconds (AUTH-P-003, AUTH-C-010, WORKER-P-006).
    pub fn max_ttl_secs(self) -> u64 {
        match self {
            TokenKind::User => 3600,
            TokenKind::Agent => 24 * 3600,
            TokenKind::Worker => 24 * 3600,
            TokenKind::Delegated => 15 * 60,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claims {
    /// Subject: a user id, an agent id, or a worker id, as a string.
    pub sub: String,
    /// Unique token id, a UUID. Revocation and single-use track this.
    pub jti: String,
    pub kind: TokenKind,
    pub scopes: Vec<String>,
    pub iat: u64,
    pub exp: u64,
    /// Delegated tokens only: the task this token is bound to (WORKER-D-002).
    pub task_id: Option<String>,
    /// Delegated tokens only: the principal the executing worker acts for (AUTH-D-004).
    pub on_behalf_of: Option<String>,
    /// Set on twin credentials: the digital twin this token is good for, and nothing else (AUTH-D-005).
    pub twin: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum TokenError {
    /// Malformed, wrong algorithm, bad signature, or unreadable claims. Deliberately one bucket so callers
    /// cannot leak which check failed (AUTH-C-032).
    Invalid,
    Expired,
    /// Refused at issue time.
    BadRequest(&'static str),
}

impl fmt::Display for TokenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TokenError::Invalid => write!(f, "invalid token"),
            TokenError::Expired => write!(f, "token expired"),
            TokenError::BadRequest(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for TokenError {}

/// Why [`Verifier::verify_explained`] refused a token, finer than [`TokenError`]. It is for the server's own log.
/// No client answer may differ by it (AUTH-C-032). It holds nothing from the token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenFault {
    /// Not a token this module writes: the size, the encoding, the header (any `alg` but `ES256` included), the
    /// signature's length, or, under a good signature, the claims or their lifetime rules (an `iat` too far ahead
    /// of this clock included).
    Malformed,
    /// The header names a key id the verifier does not hold.
    UnknownKey,
    /// The signature does not verify under the named key, or is not in its one accepted (low `s`) form.
    BadSignature,
    /// Well formed and rightly signed, but past its expiry.
    Expired,
}

impl From<TokenFault> for TokenError {
    fn from(fault: TokenFault) -> TokenError {
        match fault {
            TokenFault::Expired => TokenError::Expired,
            TokenFault::Malformed | TokenFault::UnknownKey | TokenFault::BadSignature => {
                TokenError::Invalid
            }
        }
    }
}

/// The lifetime cap for a class, tightened for twin credentials.
fn max_ttl(kind: TokenKind, twin: bool) -> u64 {
    if twin {
        kind.max_ttl_secs().min(TWIN_MAX_TTL_SECS)
    } else {
        kind.max_ttl_secs()
    }
}

pub(crate) fn valid_twin_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

pub(crate) fn valid_scope(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_SCOPE_LEN
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'.' | b'_' | b'-' | b'*'))
}

/// Everything needed to issue one token. A struct, because two adjacent `Option<&str>` arguments
/// (task and principal) are too easy to swap.
#[derive(Debug, Clone, Copy)]
pub struct IssueRequest<'a> {
    pub kind: TokenKind,
    pub sub: &'a str,
    pub scopes: &'a [&'a str],
    pub ttl_secs: u64,
    pub now: u64,
    /// Delegated tokens only: the task this token is bound to.
    pub task_id: Option<&'a str>,
    /// Delegated tokens only: the principal the worker acts for.
    pub on_behalf_of: Option<&'a str>,
    /// Twin credentials only: the twin this token is for.
    pub twin: Option<&'a str>,
}

impl<'a> IssueRequest<'a> {
    pub fn new(kind: TokenKind, sub: &'a str, ttl_secs: u64, now: u64) -> IssueRequest<'a> {
        IssueRequest {
            kind,
            sub,
            scopes: &[],
            ttl_secs,
            now,
            task_id: None,
            on_behalf_of: None,
            twin: None,
        }
    }

    pub fn scopes(mut self, scopes: &'a [&'a str]) -> Self {
        self.scopes = scopes;
        self
    }

    /// Make this a twin credential: useless outside that twin, and capped at one hour.
    pub fn in_twin(mut self, twin: &'a str) -> Self {
        self.twin = Some(twin);
        self
    }

    /// Bind to a task and the principal the worker acts for. Only meaningful for `Delegated`.
    pub fn bound_to(mut self, task_id: &'a str, on_behalf_of: &'a str) -> Self {
        self.task_id = Some(task_id);
        self.on_behalf_of = Some(on_behalf_of);
        self
    }
}

pub struct KeyHolder {
    key: SigningKey,
    kid: String,
}

/// Signs tokens. Holds one private key.
pub struct Issuer(KeyHolder);

impl Issuer {
    /// `kid` names the key so a verifier holding several can pick the right one. It selects a key, never an algorithm.
    pub fn new(key: SigningKey, kid: &str) -> Issuer {
        Issuer(KeyHolder {
            key,
            kid: kid.to_string(),
        })
    }

    pub fn verifying_key(&self) -> VerifyingKey {
        *self.0.key.verifying_key()
    }

    pub fn kid(&self) -> &str {
        &self.0.kid
    }

    /// Issue a token. The lifetime is capped by class, and delegated tokens must name a task and a principal.
    pub fn issue(&self, req: &IssueRequest<'_>) -> Result<(String, Claims), TokenError> {
        let IssueRequest {
            kind,
            sub,
            scopes,
            ttl_secs,
            now,
            task_id,
            on_behalf_of,
            twin,
        } = *req;
        if sub.is_empty() || sub.len() > 256 {
            return Err(TokenError::BadRequest(
                "subject must be 1 to 256 characters",
            ));
        }
        if twin.is_some_and(|t| !valid_twin_id(t)) {
            return Err(TokenError::BadRequest(
                "twin id must be 1 to 128 characters of letters, digits, and . _ -",
            ));
        }
        if ttl_secs == 0 || ttl_secs > max_ttl(kind, twin.is_some()) {
            return Err(TokenError::BadRequest(
                "lifetime exceeds the maximum for this token class",
            ));
        }
        if scopes.len() > MAX_SCOPES || !scopes.iter().all(|s| valid_scope(s)) {
            return Err(TokenError::BadRequest(
                "scopes must be short strings of letters, digits, and : . _ - *",
            ));
        }
        match (kind, task_id, on_behalf_of) {
            (TokenKind::Delegated, Some(_), Some(_)) => {}
            (TokenKind::Delegated, _, _) => {
                return Err(TokenError::BadRequest(
                    "a delegated token needs a task id and a principal",
                ))
            }
            (_, None, None) => {}
            _ => {
                return Err(TokenError::BadRequest(
                    "only delegated tokens carry a task id or a principal",
                ))
            }
        }
        if task_id.is_some_and(str::is_empty) || on_behalf_of.is_some_and(str::is_empty) {
            return Err(TokenError::BadRequest(
                "a task id and a principal must not be empty",
            ));
        }
        let claims = Claims {
            sub: sub.to_string(),
            jti: uuid::Uuid::new_v4().to_string(),
            kind,
            scopes: scopes.iter().map(|s| s.to_string()).collect(),
            iat: now,
            exp: now.saturating_add(ttl_secs),
            task_id: task_id.map(String::from),
            on_behalf_of: on_behalf_of.map(String::from),
            twin: twin.map(String::from),
        };
        Ok((self.sign(&claims), claims))
    }

    fn sign(&self, c: &Claims) -> String {
        let header = json!({ "alg": ALG, "typ": "JWT", "kid": self.0.kid });
        let mut payload = json!({ "sub": c.sub, "jti": c.jti, "kind": c.kind.as_str(), "scopes": c.scopes, "iat": c.iat, "exp": c.exp });
        if let Some(t) = &c.task_id {
            payload["task_id"] = json!(t);
        }
        if let Some(p) = &c.on_behalf_of {
            payload["on_behalf_of"] = json!(p);
        }
        if let Some(t) = &c.twin {
            payload["twin"] = json!(t);
        }
        let signing_input = format!(
            "{}.{}",
            b64(header.to_string().as_bytes()),
            b64(payload.to_string().as_bytes())
        );
        // Sign in the low-S form. The verifier refuses the other encoding, so a token has exactly one string.
        let sig: Signature = self.0.key.sign(signing_input.as_bytes());
        let sig = sig.normalize_s();
        format!("{signing_input}.{}", b64(&sig.to_bytes()))
    }
}

/// Checks tokens against a set of public keys by `kid`. The algorithm is fixed.
pub struct Verifier {
    keys: BTreeMap<String, VerifyingKey>,
}

impl Verifier {
    pub fn new(keys: Vec<(String, VerifyingKey)>) -> Verifier {
        Verifier {
            keys: keys.into_iter().collect(),
        }
    }

    /// Verify signature, algorithm, structure, and expiry. Does not check revocation or scopes.
    pub fn verify(&self, token: &str, now: u64) -> Result<Claims, TokenError> {
        self.verify_explained(token, now).map_err(TokenError::from)
    }

    /// [`Verifier::verify`], the same checks in the same order, saying which kind of check failed so a server can
    /// log it. The client answer must not depend on it (AUTH-C-032).
    pub fn verify_explained(&self, token: &str, now: u64) -> Result<Claims, TokenFault> {
        if token.len() > MAX_TOKEN_BYTES {
            return Err(TokenFault::Malformed);
        }
        let parts: Vec<&str> = token.split('.').collect();
        let [h, p, s] = parts[..] else {
            return Err(TokenFault::Malformed);
        };
        let header: Value = serde_json::from_slice(
            &URL_SAFE_NO_PAD
                .decode(h)
                .map_err(|_| TokenFault::Malformed)?,
        )
        .map_err(|_| TokenFault::Malformed)?;
        let hobj = header.as_object().ok_or(TokenFault::Malformed)?;
        // The header must say ES256 and only carry the fields we write. Anything else, including `jku`, `jwk`,
        // `x5u`, `crit`, or a second algorithm, is refused rather than interpreted.
        if hobj.get("alg").and_then(Value::as_str) != Some(ALG)
            || hobj.get("typ").and_then(Value::as_str) != Some("JWT")
        {
            return Err(TokenFault::Malformed);
        }
        if hobj
            .keys()
            .any(|k| !matches!(k.as_str(), "alg" | "typ" | "kid"))
        {
            return Err(TokenFault::Malformed);
        }
        let kid = hobj
            .get("kid")
            .and_then(Value::as_str)
            .ok_or(TokenFault::Malformed)?;
        let key = self.keys.get(kid).ok_or(TokenFault::UnknownKey)?;
        let sig_bytes = URL_SAFE_NO_PAD
            .decode(s)
            .map_err(|_| TokenFault::Malformed)?;
        if sig_bytes.len() != 64 {
            return Err(TokenFault::Malformed);
        }
        let sig = Signature::from_slice(&sig_bytes).map_err(|_| TokenFault::Malformed)?;
        // A signature has two valid encodings, `s` and `n - s`. Accept only the low one, so a token has one string.
        if sig.normalize_s() != sig {
            return Err(TokenFault::BadSignature);
        }
        key.verify(format!("{h}.{p}").as_bytes(), &sig)
            .map_err(|_| TokenFault::BadSignature)?;

        // Only now is the payload trusted enough to parse.
        let payload: Value = serde_json::from_slice(
            &URL_SAFE_NO_PAD
                .decode(p)
                .map_err(|_| TokenFault::Malformed)?,
        )
        .map_err(|_| TokenFault::Malformed)?;
        let claims = parse_claims(&payload).ok_or(TokenFault::Malformed)?;
        if claims.iat > now.saturating_add(CLOCK_SKEW_SECS)
            || claims.exp <= claims.iat
            || claims.exp - claims.iat > max_ttl(claims.kind, claims.twin.is_some())
        {
            return Err(TokenFault::Malformed);
        }
        if claims.exp <= now {
            return Err(TokenFault::Expired);
        }
        Ok(claims)
    }
}

fn parse_claims(v: &Value) -> Option<Claims> {
    let o = v.as_object()?;
    let allowed = [
        "sub",
        "jti",
        "kind",
        "scopes",
        "iat",
        "exp",
        "task_id",
        "on_behalf_of",
        "twin",
    ];
    if o.keys().any(|k| !allowed.contains(&k.as_str())) {
        return None;
    }
    let text = |k: &str| o.get(k).and_then(Value::as_str).map(String::from);
    let kind = TokenKind::parse(o.get("kind")?.as_str()?)?;
    let jti = text("jti")?;
    uuid::Uuid::parse_str(&jti).ok()?;
    let scopes: Vec<String> = o
        .get("scopes")?
        .as_array()?
        .iter()
        .map(|s| s.as_str().map(String::from))
        .collect::<Option<_>>()?;
    if scopes.len() > MAX_SCOPES || !scopes.iter().all(|s| valid_scope(s)) {
        return None;
    }
    let (task_id, on_behalf_of) = (text("task_id"), text("on_behalf_of"));
    if task_id.as_deref() == Some("") || on_behalf_of.as_deref() == Some("") {
        return None;
    }
    match (kind, &task_id, &on_behalf_of) {
        (TokenKind::Delegated, Some(_), Some(_))
        | (TokenKind::User | TokenKind::Agent | TokenKind::Worker, None, None) => {}
        _ => return None,
    }
    let twin = match o.get("twin") {
        None => None,
        Some(v) => Some(v.as_str().filter(|t| valid_twin_id(t))?.to_string()),
    };
    Some(Claims {
        sub: text("sub").filter(|s| !s.is_empty())?,
        jti,
        kind,
        scopes,
        iat: o.get("iat")?.as_u64()?,
        exp: o.get("exp")?.as_u64()?,
        task_id,
        on_behalf_of,
        twin,
    })
}

/// A random P-256 private key from the OS. Loop because a random 32 byte string is a valid scalar with probability just under one.
pub fn generate_signing_key() -> Result<SigningKey, getrandom::Error> {
    loop {
        let mut b = [0u8; 32];
        getrandom::fill(&mut b)?;
        if let Ok(k) = SigningKey::from_slice(&b) {
            return Ok(k);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;

    fn pair() -> (Issuer, Verifier) {
        let iss = Issuer::new(generate_signing_key().unwrap(), "k1");
        let ver = Verifier::new(vec![("k1".into(), iss.verifying_key())]);
        (iss, ver)
    }

    fn user_token(iss: &Issuer) -> (String, Claims) {
        iss.issue(&IssueRequest::new(TokenKind::User, "user-1", 3600, NOW).scopes(&["orders:read"]))
            .unwrap()
    }

    /// Re-sign arbitrary header and payload JSON with a key, to build hostile tokens.
    fn forge(key: &SigningKey, header: &Value, payload: &Value) -> String {
        let input = format!(
            "{}.{}",
            b64(header.to_string().as_bytes()),
            b64(payload.to_string().as_bytes())
        );
        let sig: Signature = key.sign(input.as_bytes());
        let sig = sig.normalize_s();
        format!("{input}.{}", b64(&sig.to_bytes()))
    }

    fn good_header() -> Value {
        json!({"alg": "ES256", "typ": "JWT", "kid": "k1"})
    }

    fn good_payload() -> Value {
        json!({"sub": "u", "jti": uuid::Uuid::new_v4().to_string(), "kind": "user", "scopes": [], "iat": NOW, "exp": NOW + 60})
    }

    #[test]
    fn round_trip() {
        let (iss, ver) = pair();
        let (tok, claims) = user_token(&iss);
        assert_eq!(tok.split('.').count(), 3);
        assert_eq!(ver.verify(&tok, NOW + 10).unwrap(), claims);
    }

    #[test]
    fn expiry_is_enforced_at_the_boundary() {
        let (iss, ver) = pair();
        let (tok, c) = user_token(&iss);
        assert!(ver.verify(&tok, c.exp - 1).is_ok());
        assert_eq!(ver.verify(&tok, c.exp), Err(TokenError::Expired));
        assert_eq!(ver.verify(&tok, c.exp + 1), Err(TokenError::Expired));
    }

    #[test]
    fn a_token_from_the_future_is_refused_beyond_the_skew() {
        let (iss, ver) = pair();
        let (tok, _) = user_token(&iss);
        assert!(ver.verify(&tok, NOW - CLOCK_SKEW_SECS).is_ok());
        assert_eq!(
            ver.verify(&tok, NOW - CLOCK_SKEW_SECS - 1),
            Err(TokenError::Invalid)
        );
    }

    #[test]
    fn lifetimes_are_capped_per_class() {
        let (iss, _) = pair();
        assert!(iss
            .issue(&IssueRequest::new(TokenKind::User, "u", 3601, NOW))
            .is_err());
        assert!(iss
            .issue(&IssueRequest::new(TokenKind::Agent, "a", 24 * 3600, NOW))
            .is_ok());
        assert!(iss
            .issue(&IssueRequest::new(
                TokenKind::Agent,
                "a",
                24 * 3600 + 1,
                NOW
            ))
            .is_err());
        assert!(iss
            .issue(&IssueRequest::new(TokenKind::Delegated, "w", 900, NOW).bound_to("task", "user"))
            .is_ok());
        assert!(iss
            .issue(&IssueRequest::new(TokenKind::Delegated, "w", 901, NOW).bound_to("task", "user"))
            .is_err());
        assert!(iss
            .issue(&IssueRequest::new(TokenKind::User, "u", 0, NOW))
            .is_err());
    }

    #[test]
    fn a_verifier_also_enforces_the_cap_against_a_forged_long_lived_token() {
        let key = generate_signing_key().unwrap();
        let ver = Verifier::new(vec![("k1".into(), *key.verifying_key())]);
        let mut p = good_payload();
        p["kind"] = json!("agent");
        p["exp"] = json!(NOW + 25 * 3600);
        assert_eq!(
            ver.verify(&forge(&key, &good_header(), &p), NOW),
            Err(TokenError::Invalid)
        );
    }

    #[test]
    fn delegated_tokens_need_task_and_principal_and_others_must_not_have_them() {
        let (iss, ver) = pair();
        assert!(iss
            .issue(&IssueRequest {
                task_id: None,
                on_behalf_of: Some("u"),
                ..IssueRequest::new(TokenKind::Delegated, "w", 60, NOW)
            })
            .is_err());
        assert!(iss
            .issue(&IssueRequest {
                task_id: Some("t"),
                on_behalf_of: None,
                ..IssueRequest::new(TokenKind::Delegated, "w", 60, NOW)
            })
            .is_err());
        assert!(iss
            .issue(&IssueRequest {
                task_id: Some("t"),
                on_behalf_of: None,
                ..IssueRequest::new(TokenKind::User, "u", 60, NOW)
            })
            .is_err());
        let (tok, c) = iss
            .issue(
                &IssueRequest::new(TokenKind::Delegated, "worker-1", 60, NOW)
                    .scopes(&["task:submit"])
                    .bound_to("task-9", "user-1"),
            )
            .unwrap();
        let got = ver.verify(&tok, NOW).unwrap();
        assert_eq!(
            (got.task_id.as_deref(), got.on_behalf_of.as_deref()),
            (Some("task-9"), Some("user-1"))
        );
        assert_eq!(got, c);
    }

    #[test]
    fn empty_task_ids_and_principals_are_refused_at_issue_and_at_verify() {
        let (iss, ver) = pair();
        for (task, principal) in [("", "user-1"), ("task-9", ""), ("", "")] {
            assert!(
                iss.issue(
                    &IssueRequest::new(TokenKind::Delegated, "worker-1", 60, NOW)
                        .bound_to(task, principal)
                )
                .is_err(),
                "{task:?} {principal:?}"
            );
        }
        // A forged token that carries an empty value is refused by the verifier too.
        let key = generate_signing_key().unwrap();
        let ver_forged = Verifier::new(vec![("k1".into(), *key.verifying_key())]);
        let mut p = good_payload();
        p["kind"] = json!("delegated");
        p["task_id"] = json!("");
        p["on_behalf_of"] = json!("user-1");
        assert_eq!(
            ver_forged.verify(&forge(&key, &good_header(), &p), NOW),
            Err(TokenError::Invalid)
        );
        let _ = ver;
    }

    #[test]
    fn a_high_s_signature_is_refused_so_a_token_has_one_string() {
        let (iss, ver) = pair();
        let (tok, _) = user_token(&iss);
        let parts: Vec<&str> = tok.split('.').collect();
        let sig = Signature::from_slice(&URL_SAFE_NO_PAD.decode(parts[2]).unwrap()).unwrap();
        assert_eq!(sig.normalize_s(), sig, "the issuer signs the low-S form");
        // The same signature with `s` replaced by `n - s` verifies mathematically, and must still be refused.
        let (r, s) = sig.split_scalars();
        let high = Signature::from_scalars(r.to_bytes(), (-*s).to_bytes()).unwrap();
        assert_ne!(high, sig);
        let twin = format!("{}.{}.{}", parts[0], parts[1], b64(&high.to_bytes()));
        assert_eq!(ver.verify(&twin, NOW), Err(TokenError::Invalid));
        assert!(ver.verify(&tok, NOW).is_ok());
    }

    #[test]
    fn extreme_clocks_and_lifetimes_do_not_overflow() {
        let (iss, ver) = pair();
        let near_max = u64::MAX - 10;
        let (tok, c) = iss
            .issue(&IssueRequest::new(TokenKind::User, "u", 3600, near_max))
            .unwrap();
        assert_eq!(c.exp, u64::MAX, "the expiry saturates");
        // Verifying at the largest clock value must not panic.
        let _ = ver.verify(&tok, u64::MAX);
        let _ = ver.verify(&tok, near_max);
    }

    #[test]
    fn alg_none_and_other_algorithms_are_refused() {
        let key = generate_signing_key().unwrap();
        let ver = Verifier::new(vec![("k1".into(), *key.verifying_key())]);
        for alg in ["none", "None", "HS256", "RS256", "ES384", "es256", ""] {
            let mut h = good_header();
            h["alg"] = json!(alg);
            assert_eq!(
                ver.verify(&forge(&key, &h, &good_payload()), NOW),
                Err(TokenError::Invalid),
                "alg {alg:?}"
            );
        }
        // The classic: alg none with an empty signature.
        let unsigned = format!(
            "{}.{}.",
            b64(br#"{"alg":"none","typ":"JWT","kid":"k1"}"#),
            b64(good_payload().to_string().as_bytes())
        );
        assert_eq!(ver.verify(&unsigned, NOW), Err(TokenError::Invalid));
        // HS256 key confusion: a MAC keyed with the public key bytes. No HMAC path exists, so it cannot verify.
        let hs = format!(
            "{}.{}.{}",
            b64(br#"{"alg":"HS256","typ":"JWT","kid":"k1"}"#),
            b64(good_payload().to_string().as_bytes()),
            b64(&[7u8; 32])
        );
        assert_eq!(ver.verify(&hs, NOW), Err(TokenError::Invalid));
    }

    #[test]
    fn extra_or_dangerous_header_fields_are_refused() {
        let key = generate_signing_key().unwrap();
        let ver = Verifier::new(vec![("k1".into(), *key.verifying_key())]);
        for extra in ["jku", "jwk", "x5u", "x5c", "crit", "cty", "zip", "b64"] {
            let mut h = good_header();
            h[extra] = json!("x");
            assert_eq!(
                ver.verify(&forge(&key, &h, &good_payload()), NOW),
                Err(TokenError::Invalid),
                "{extra}"
            );
        }
        let mut h = good_header();
        h["typ"] = json!("JOSE");
        assert!(ver.verify(&forge(&key, &h, &good_payload()), NOW).is_err());
        assert!(
            ver.verify(
                &forge(&key, &json!({"alg":"ES256","typ":"JWT"}), &good_payload()),
                NOW
            )
            .is_err(),
            "kid is required"
        );
    }

    #[test]
    fn signatures_are_checked_and_tampering_fails() {
        let (iss, ver) = pair();
        let (tok, _) = user_token(&iss);
        let parts: Vec<&str> = tok.split('.').collect();
        // Different key.
        let other = generate_signing_key().unwrap();
        assert!(ver
            .verify(&forge(&other, &good_header(), &good_payload()), NOW)
            .is_err());
        // Payload swapped for one with a bigger scope list, signature kept.
        let mut p = good_payload();
        p["scopes"] = json!(["admin:*"]);
        let swapped = format!(
            "{}.{}.{}",
            parts[0],
            b64(p.to_string().as_bytes()),
            parts[2]
        );
        assert_eq!(ver.verify(&swapped, NOW), Err(TokenError::Invalid));
        // Every single-bit flip in the signature fails.
        let sig = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
        for i in [0, 31, 32, 63] {
            let mut s = sig.clone();
            s[i] ^= 1;
            assert!(
                ver.verify(&format!("{}.{}.{}", parts[0], parts[1], b64(&s)), NOW)
                    .is_err(),
                "flip {i}"
            );
        }
        // Truncated and padded signatures.
        assert!(ver
            .verify(
                &format!("{}.{}.{}", parts[0], parts[1], b64(&sig[..63])),
                NOW
            )
            .is_err());
        assert!(ver
            .verify(
                &format!(
                    "{}.{}.{}",
                    parts[0],
                    parts[1],
                    b64(&[sig.clone(), vec![0]].concat())
                ),
                NOW
            )
            .is_err());
    }

    #[test]
    fn unknown_kid_and_key_rotation() {
        let old = Issuer::new(generate_signing_key().unwrap(), "2026-01");
        let new = Issuer::new(generate_signing_key().unwrap(), "2026-07");
        let both = Verifier::new(vec![
            ("2026-01".into(), old.verifying_key()),
            ("2026-07".into(), new.verifying_key()),
        ]);
        let only_new = Verifier::new(vec![("2026-07".into(), new.verifying_key())]);
        let (t_old, _) = user_token(&old);
        let (t_new, _) = user_token(&new);
        assert!(both.verify(&t_old, NOW).is_ok() && both.verify(&t_new, NOW).is_ok());
        assert!(
            only_new.verify(&t_old, NOW).is_err(),
            "a retired key stops verifying"
        );
        assert!(only_new.verify(&t_new, NOW).is_ok());
        // A token claiming one kid but signed by the other key fails.
        let liar = forge(
            &generate_signing_key().unwrap(),
            &json!({"alg":"ES256","typ":"JWT","kid":"2026-07"}),
            &good_payload(),
        );
        assert!(only_new.verify(&liar, NOW).is_err());
    }

    #[test]
    fn structure_and_claims_are_strict() {
        let key = generate_signing_key().unwrap();
        let ver = Verifier::new(vec![("k1".into(), *key.verifying_key())]);
        let ok = |p: Value| ver.verify(&forge(&key, &good_header(), &p), NOW).is_ok();
        assert!(ok(good_payload()));
        for (field, bad) in [
            ("kind", json!("root")),
            ("kind", json!(1)),
            ("jti", json!("not-a-uuid")),
            ("scopes", json!("a")),
            ("scopes", json!([1])),
            ("scopes", json!(["bad scope"])),
            ("sub", json!("")),
            ("exp", json!(-1)),
            ("iat", json!("now")),
        ] {
            let mut p = good_payload();
            p[field] = bad.clone();
            assert!(!ok(p), "{field} = {bad}");
        }
        for missing in ["sub", "jti", "kind", "scopes", "iat", "exp"] {
            let mut p = good_payload();
            p.as_object_mut().unwrap().remove(missing);
            assert!(!ok(p), "missing {missing}");
        }
        let mut extra = good_payload();
        extra["admin"] = json!(true);
        assert!(!ok(extra), "unknown claims are refused");
        let mut inverted = good_payload();
        inverted["exp"] = json!(NOW - 5);
        assert!(!ok(inverted));
        // A user token cannot smuggle delegated fields.
        let mut smuggled = good_payload();
        smuggled["task_id"] = json!("t");
        assert!(!ok(smuggled));
    }

    #[test]
    fn malformed_tokens_are_refused_without_panicking() {
        let (_, ver) = pair();
        for t in [
            "",
            ".",
            "..",
            "a.b",
            "a.b.c.d",
            "!!!.???.***",
            &"x".repeat(MAX_TOKEN_BYTES + 1),
            "e30.e30.e30",
            "eyJ9.e30.AAAA",
        ] {
            assert_eq!(
                ver.verify(t, NOW),
                Err(TokenError::Invalid),
                "{:?}",
                &t[..t.len().min(20)]
            );
        }
    }

    #[test]
    fn scopes_are_validated_at_issue() {
        let (iss, _) = pair();
        for bad in [
            "",
            "has space",
            "semi;colon",
            "quote\"",
            &"x".repeat(MAX_SCOPE_LEN + 1),
        ] {
            assert!(
                iss.issue(&IssueRequest::new(TokenKind::User, "u", 60, NOW).scopes(&[bad]))
                    .is_err(),
                "{bad:?}"
            );
        }
        assert!(iss
            .issue(&IssueRequest::new(TokenKind::User, "u", 60, NOW).scopes(&[
                "analytics:read",
                "orders.write",
                "a-b_c",
                "admin:*"
            ]))
            .is_ok());
        assert!(iss
            .issue(&IssueRequest::new(TokenKind::User, "", 60, NOW))
            .is_err());
    }

    #[test]
    fn token_ids_are_unique() {
        let (iss, _) = pair();
        let a = user_token(&iss).1.jti;
        let b = user_token(&iss).1.jti;
        assert_ne!(a, b);
    }

    #[test]
    fn errors_do_not_say_which_check_failed() {
        let (iss, ver) = pair();
        let (tok, _) = user_token(&iss);
        let mut bad_sig = tok.clone();
        bad_sig.pop();
        bad_sig.push(if tok.ends_with('A') { 'B' } else { 'A' });
        assert_eq!(
            ver.verify(&bad_sig, NOW).unwrap_err().to_string(),
            ver.verify("garbage", NOW).unwrap_err().to_string()
        );
    }

    #[test]
    fn twin_credentials_round_trip_and_carry_the_twin() {
        let (iss, ver) = pair();
        let (tok, c) = iss
            .issue(
                &IssueRequest::new(TokenKind::Agent, "bot", 600, NOW)
                    .scopes(&["sim:run"])
                    .in_twin("twin-7"),
            )
            .unwrap();
        assert_eq!(c.twin.as_deref(), Some("twin-7"));
        assert_eq!(ver.verify(&tok, NOW).unwrap(), c);
        assert_eq!(ver.verify(&user_token(&iss).0, NOW).unwrap().twin, None);
    }

    #[test]
    fn twin_credentials_are_capped_at_an_hour_whatever_the_class() {
        let (iss, _) = pair();
        assert!(iss
            .issue(&IssueRequest::new(TokenKind::Agent, "a", TWIN_MAX_TTL_SECS, NOW).in_twin("t"))
            .is_ok());
        assert!(
            iss.issue(
                &IssueRequest::new(TokenKind::Agent, "a", TWIN_MAX_TTL_SECS + 1, NOW).in_twin("t")
            )
            .is_err(),
            "a day is fine for a real agent, not for a twin"
        );
        assert!(
            iss.issue(
                &IssueRequest::new(TokenKind::Delegated, "w", 901, NOW)
                    .bound_to("t", "u")
                    .in_twin("t")
            )
            .is_err(),
            "delegated keeps its own tighter cap"
        );
        assert!(
            iss.issue(&IssueRequest::new(TokenKind::Agent, "a", 3600 * 2, NOW))
                .is_ok(),
            "no twin, no twin cap"
        );
    }

    #[test]
    fn a_verifier_enforces_the_twin_cap_against_a_forged_long_twin_token() {
        let key = generate_signing_key().unwrap();
        let ver = Verifier::new(vec![("k1".into(), *key.verifying_key())]);
        let mut p = good_payload();
        p["kind"] = json!("agent");
        p["twin"] = json!("t1");
        p["exp"] = json!(NOW + TWIN_MAX_TTL_SECS + 1);
        assert_eq!(
            ver.verify(&forge(&key, &good_header(), &p), NOW),
            Err(TokenError::Invalid)
        );
        p["exp"] = json!(NOW + TWIN_MAX_TTL_SECS);
        assert!(ver.verify(&forge(&key, &good_header(), &p), NOW).is_ok());
    }

    #[test]
    fn twin_ids_are_validated_at_issue_and_at_verify() {
        let (iss, _) = pair();
        for bad in ["", "has space", "semi;colon", "a/b", &"x".repeat(129)] {
            assert!(
                iss.issue(&IssueRequest::new(TokenKind::User, "u", 60, NOW).in_twin(bad))
                    .is_err(),
                "{bad:?}"
            );
        }
        let key = generate_signing_key().unwrap();
        let ver = Verifier::new(vec![("k1".into(), *key.verifying_key())]);
        for bad in [json!(""), json!(7), json!("a b"), json!(null), json!(["t"])] {
            let mut p = good_payload();
            p["twin"] = bad.clone();
            assert!(
                ver.verify(&forge(&key, &good_header(), &p), NOW).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn the_twin_claim_cannot_be_removed_or_added_without_the_key() {
        let (iss, ver) = pair();
        let (tok, _) = iss
            .issue(&IssueRequest::new(TokenKind::User, "u", 60, NOW).in_twin("t1"))
            .unwrap();
        let parts: Vec<&str> = tok.split('.').collect();
        let mut payload: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
        payload.as_object_mut().unwrap().remove("twin");
        let stripped = format!(
            "{}.{}.{}",
            parts[0],
            b64(payload.to_string().as_bytes()),
            parts[2]
        );
        assert_eq!(
            ver.verify(&stripped, NOW),
            Err(TokenError::Invalid),
            "stripping the twin claim to use the token in production breaks the signature"
        );
    }
}
