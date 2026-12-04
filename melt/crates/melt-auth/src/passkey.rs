//! Passkeys: WebAuthn registration and assertion. Blueprint: AUTH-D-001, AUTH-C-001, IMPL-AUTH-RS-002.
//!
//! The protocol is bought (`docs/decisions.md`, 2026-11-04). `webauthn_rp` parses the attestation object and
//! the client data and checks the relying-party id hash, the user-present and user-verified flags, the origin,
//! the challenge, the ES256 signature over the authenticator data and the client data hash, and the signature
//! counter. This module writes no CBOR, COSE, attestation, or signature code. It keeps only the glue that the
//! buy-versus-build procedure leaves to Melt (step 2):
//!
//! - The relying-party id and the one allowed origin come from the deploy configuration ([`PasskeyConfig`]).
//!   Nothing here reads the request `Host` header. The origin is `https://`, with one exception: `http://localhost`
//!   or `http://localhost:<port>` under the relying-party id `localhost` ([`PasskeyConfig::origin`]).
//! - Every ceremony is a row in `passkey_ceremonies`, bound to one subject, living at most
//!   [`MAX_CEREMONY_SECS`]. Finishing a ceremony deletes its row in the same statement that reads it, so a
//!   challenge works once across every process, however many race.
//! - Credentials live in `passkey_credentials`: the credential id, its owner, the public key (the library's
//!   encoding of the credential's static state), and the signature counter. A credential id belongs to one
//!   subject. The counter is written back after each assertion with a compare-and-set, so two racing
//!   assertions with the same counter cannot both win.
//! - Assertions go through the existing [`LoginGuard`] and write an audit row for every success and failure.
//!   A success that cannot be audited is refused.
//!
//! Public keys only on the old curve generation (RUSTSEC-2026-0387, `docs/decisions.md`, 2026-11-04, amended
//! 13 November 2026). `webauthn_rp` 0.3.0 brings `p256` and `p384` 0.13 on `crypto-bigint` 0.5.5, which may branch
//! on secret data and has no fixed release. This module hands that generation only the public keys stored in
//! `passkey_credentials` and the signatures a client sends, to verify ES256 and ES384 assertions. It never creates,
//! loads, or holds a private key, so no secret reaches the variable-time code. The only private keys in `melt-auth`
//! are ES256 signing keys (`crate::token`, `crate::recovery_flow`) on `p256` 0.14, with `crypto-bigint` 0.7.6 or
//! later.
//!
//! Counter policy: a stored counter above zero must be exceeded. A counter of zero reported again is
//! accepted, because synced passkeys always send zero (`SignatureCounterEnforcement::Fail`).
//!
//! Who may start a registration is the caller's decision: a signed-in session adding a passkey uses
//! [`Passkeys::begin_own_registration`] and [`Passkeys::finish_own_registration`], which take the session's claims
//! and refuse any subject but the session's own (AUTH-P-001 as amended 7 November 2026). A restricted session from a
//! must-rotate password sign-in may do this too: its route checks it with
//! [`crate::session::Sessions::authenticate_for`] and [`crate::session::RestrictedAction::RegisterPasskey`].
//! [`Passkeys::begin_registration`] and [`Passkeys::finish_registration`] take a bare subject, for a caller that has
//! already bound it to the request's own session. A provisioned user with no session
//! and no passkey enrolls through a first-enrollment grant instead ([`Passkeys::begin_enrollment`] and
//! [`Passkeys::finish_enrollment`]).
//!
//! Step-up (`docs/decisions.md`, 2026-11-12, passkey step-up, list, and remove). A session alone cannot add or remove
//! a passkey on a subject that has a password: a stolen session would otherwise leave a lasting credential behind.
//! The route first checks the current password again with [`crate::password::Passwords::step_up`], which returns a
//! [`StepUp`] bound to the subject and the session. [`Passkeys::begin_own_registration`] takes it and records its
//! time on the ceremony row (`passkey_ceremonies.step_up_at`). [`Passkeys::finish_own_registration`] refuses a
//! ceremony whose step-up is missing or older than the step-up window. [`Passkeys::remove`] takes a step-up the same
//! way. The window is [`STEP_UP_WINDOW_SECS`] (five minutes) by default, product policy set with
//! [`Passkeys::with_step_up_secs`], never more than [`MAX_STEP_UP_WINDOW_SECS`]. A passkey-only
//! subject steps up with a passkey instead: [`Passkeys::begin_step_up`] and [`Passkeys::finish_step_up`] run an
//! assertion over the subject's own passkeys, bound to the session, and return the same [`StepUp`]. Either kind is
//! accepted, and the outcome is audited as `passkey.step_up`. Only a subject with no password and no passkey (its
//! first enrolment) needs none, and that ends when it holds one credential. Removing the last passkey of a subject
//! with no password is refused ([`Refusal::LastCredential`]). A restricted session registers its first passkey through the same step-up, with its one-time password.
//!
//! [`Passkeys::list`] shows the signed-in subject its own passkeys: credential id, created time, and last use.
//! [`Passkeys::remove`] removes one of them. Both refuse a restricted session. Every registration and every removal
//! writes an audit row, refusals included. A removal that cannot be audited is rolled back. An administrator removes
//! another subject's passkeys, one or all, with [`crate::password::Passwords::remove_passkeys_of`], under the
//! administrator rule and the administrator's own step-up, audited as `passkey.admin_remove`.
//!
//! Passkey sign-in is [`crate::password::Passwords::passkey_sign_in`], never [`Passkeys::finish_assertion`] followed
//! by [`crate::session::Sessions::issue`]. It finishes the assertion here, then issues the session through
//! [`crate::session::Sessions`], so the app's pre-issue hook runs on it too. While the subject's password is still
//! must-rotate the session is restricted ([`crate::session::Sessions::issue_restricted`]), exactly as a password
//! sign-in is: every sign-in path gives a must-rotate subject only a restricted session until the password is rotated
//! (`docs/decisions.md`, 2026-11-07, passkey sign-in honors must-rotate). Without it, a person could sign in with the
//! one-time password, register a passkey in the restricted session, sign in with the passkey, and get a full session
//! while the administrator-known password stays valid. The [`LoginGuard`] may be shared with
//! [`crate::password::Passwords`] (pass the same `Arc`), so password and passkey sign-in count against one limit per
//! address and per account.
//!
//! First-enrollment grants (`melt/docs/design/http.md`, First passkey enrollment):
//!
//! - An operator path issues one with [`Passkeys::issue_enrollment_grant`]. It is bound to one subject and
//!   lives at most [`MAX_ENROLLMENT_GRANT_SECS`].
//! - The grant is `<id>.<secret>`: a random 128-bit id that selects the row, and a random 256-bit secret.
//!   `passkey_enrollment_grants` keeps only the SHA-256 of the secret, and the check compares it in constant
//!   time. The grant text is returned once, inside [`Redacted`], and never reaches a log or an audit row.
//! - Finishing an enrollment runs in one transaction: lock the grant row, check it, lock the subject, take the
//!   ceremony, verify the response, store the credential, and mark the grant used. Two racing finishes with one
//!   grant serialize on the row lock, so exactly one stores a credential.
//! - A subject that already holds a passkey is refused unless the operator issued the grant with
//!   `allow_existing`.

use crate::password::StepUp;
use crate::ratelimit::{Decision, LoginGuard};
use crate::session::is_restricted;
use crate::token::{Claims, TokenKind};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use melt_core::{ActorKind, AuditEntry, AuditResult, Redacted};
use melt_data::audit::{AuditError, AuditLog};
use melt_pg::{Connection, PgError, Pool, Rows, Transaction};
use sha2::{Digest, Sha256};
use std::fmt;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;
use webauthn_rp::bin::{Decode, Encode};
use webauthn_rp::request::auth::{
    AllowedCredentials, AuthenticationVerificationOptions, SignatureCounterEnforcement,
};
use webauthn_rp::request::register::{
    PublicKeyCredentialUserEntity, RegistrationVerificationOptions, UserHandle16, Username,
};
use webauthn_rp::request::{
    AsciiDomain, Credentials as _, PublicKeyCredentialDescriptor, RpId, TimedCeremony as _,
    UserVerificationRequirement,
};
use webauthn_rp::response::register::{DynamicState, StaticState};
use webauthn_rp::response::{AuthTransports, CredentialId};
use webauthn_rp::{
    AuthenticatedCredential, NonDiscoverableAuthentication16,
    NonDiscoverableAuthenticationServerState, NonDiscoverableCredentialRequestOptions,
    PublicKeyCredentialCreationOptions, Registration, RegistrationServerState,
};

/// Layer-two DDL for passkeys. Name it in the master seed: `"include": ["melt-auth/passkey"]` (`melt migrate`).
pub const PASSKEY_DDL: &[&str] = &[
    // One random WebAuthn user handle per subject, so the subject string never reaches an authenticator.
    "CREATE TABLE IF NOT EXISTS passkey_users (
        subject      TEXT PRIMARY KEY,
        user_handle  TEXT NOT NULL UNIQUE
    )",
    "CREATE TABLE IF NOT EXISTS passkey_credentials (
        credential_id  TEXT PRIMARY KEY,
        subject        TEXT NOT NULL REFERENCES passkey_users (subject),
        transports     SMALLINT NOT NULL,
        public_key     TEXT NOT NULL,
        dynamic_state  TEXT NOT NULL,
        sign_count     BIGINT NOT NULL,
        created_at     BIGINT NOT NULL,
        last_used_at   BIGINT
    )",
    "CREATE INDEX IF NOT EXISTS passkey_credentials_subject ON passkey_credentials (subject)",
    "CREATE TABLE IF NOT EXISTS passkey_ceremonies (
        challenge   TEXT PRIMARY KEY,
        kind        TEXT NOT NULL CHECK (kind IN ('register', 'assert')),
        subject     TEXT NOT NULL,
        state       TEXT NOT NULL,
        expires_at  BIGINT NOT NULL
    )",
    "CREATE INDEX IF NOT EXISTS passkey_ceremonies_expires ON passkey_ceremonies (expires_at)",
    // When the password step-up that started an own registration was checked. Null for a ceremony with none.
    "ALTER TABLE passkey_ceremonies ADD COLUMN IF NOT EXISTS step_up_at BIGINT",
    // The session (`jti`) a passkey step-up assertion was begun in. Null for every other ceremony.
    "ALTER TABLE passkey_ceremonies ADD COLUMN IF NOT EXISTS session TEXT",
    // First-enrollment grants. `verifier` is the SHA-256 of the secret, in hex. The secret itself is never stored.
    "CREATE TABLE IF NOT EXISTS passkey_enrollment_grants (
        grant_id        TEXT PRIMARY KEY,
        verifier        TEXT NOT NULL,
        subject         TEXT NOT NULL,
        allow_existing  BOOLEAN NOT NULL,
        issued_by       TEXT NOT NULL,
        expires_at      BIGINT NOT NULL,
        used_at         BIGINT
    )",
    "CREATE INDEX IF NOT EXISTS passkey_enrollment_grants_expires ON passkey_enrollment_grants (expires_at)",
];

pub fn apply(admin: &mut melt_pg::Connection) -> Result<(), PgError> {
    for sql in PASSKEY_DDL {
        admin.batch_execute(sql)?;
    }
    Ok(())
}

/// Longest a registration or assertion challenge lives.
pub const MAX_CEREMONY_SECS: u64 = 300;
/// Longest a first-enrollment grant lives. An operator may ask for less, never more.
pub const MAX_ENROLLMENT_GRANT_SECS: u64 = 900;
/// Largest accepted response body, before any parsing.
pub const MAX_RESPONSE_BYTES: usize = 16 * 1024;
/// Default step-up window: how old a password step-up may be when an own registration starts or finishes, or a
/// passkey is removed. Five minutes, so the person types the password and finishes the browser prompt in one sitting.
pub const STEP_UP_WINDOW_SECS: u64 = 300;
/// Longest step-up window a product may set.
pub const MAX_STEP_UP_WINDOW_SECS: u64 = 900;

/// Deploy configuration. Both values are fixed for a deployment and never taken from a request.
#[derive(Debug, Clone)]
pub struct PasskeyConfig {
    /// The relying-party id, a registrable domain such as `example.com`, or `localhost`.
    pub rp_id: String,
    /// The one origin the browser UI is served from, such as `https://app.example.com`.
    ///
    /// One plain-http origin is also accepted, for an app reached only through a local port forward: exactly
    /// `http://localhost` or `http://localhost:<port>`, and only when `rp_id` is exactly `localhost`. `<port>` is
    /// a decimal number from 1 to 65535 with no leading zero. Nothing may follow it, not even a `/`. Every other
    /// `http://` origin is refused. A ceremony compares the client data origin with the configured origin byte for
    /// byte (an `https://` origin loses its trailing slashes first). A browser leaves the default port out, so write
    /// port 80 as `http://localhost`.
    pub origin: String,
}

/// Why a ceremony was refused. The server logs and audits it. A client sees only "unauthorized".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The response did not parse, or was too large.
    Malformed,
    /// No ceremony has this challenge: never issued, already used, or swept.
    UnknownChallenge,
    /// The ceremony is past its expiry.
    ChallengeExpired,
    /// The ceremony was issued to another subject.
    ChallengeForAnotherUser,
    /// No credential has this id.
    UnknownCredential,
    /// The credential belongs to another subject.
    CredentialOfAnotherUser,
    /// The credential id is already registered.
    DuplicateCredential,
    /// No credential could be offered. A subject with no passkey gets decoy options instead, so this is not
    /// answered for one.
    NoCredentials,
    /// Another assertion with this credential won the counter write.
    CounterRace,
    /// The bought verifier refused the response. The text is its error, for the log and the audit row.
    Ceremony(String),
    /// An enrollment presented no first-enrollment grant.
    GrantMissing,
    /// The grant is malformed, was never issued, or its secret does not match.
    GrantUnknown,
    /// The grant was already used to enroll a passkey.
    GrantUsed,
    /// The grant is past its expiry.
    GrantExpired,
    /// The grant was issued for another subject.
    GrantForAnotherUser,
    /// The subject already holds a passkey, and the grant does not allow another.
    AlreadyEnrolled,
    /// A signed-in session asked to register a passkey on a subject other than its own, or the claims are not a
    /// user session's.
    NotOwnSubject,
    /// The subject holds a password or a passkey, and no step-up was presented.
    StepUpRequired,
    /// The step-up is older than the step-up window.
    StepUpStale,
    /// The step-up was made for another subject or in another session.
    StepUpNotThisSession,
    /// A restricted session asked to list or remove passkeys.
    RestrictedSession,
    /// The subject has no password, and the passkey is its last: removing it would leave no way to sign in.
    /// A step-up assertion was begun in another session, or a sign-in assertion is used as a step-up (or the
    /// reverse).
    ChallengeForAnotherSession,
    LastCredential,
}

#[derive(Debug)]
pub enum PasskeyError {
    /// The ceremony failed. Callers answer 401 and never say why.
    Refused(Refusal),
    RateLimited(Duration),
    /// The deploy configuration is invalid.
    Config(&'static str),
    /// The audit entry for a success could not be written, so nothing was granted.
    AuditUnavailable(AuditError),
    /// The store could not be reached. Nothing was granted.
    Store(PgError),
    /// The library could not start or encode a ceremony.
    Internal(String),
}

impl fmt::Display for PasskeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // What a client may see. The variant, not this text, tells the server how to log it.
        match self {
            PasskeyError::Refused(_) => f.write_str("unauthorized"),
            PasskeyError::RateLimited(d) => {
                write!(f, "too many attempts, retry in {} s", d.as_secs() + 1)
            }
            PasskeyError::Config(m) => write!(f, "passkey configuration: {m}"),
            PasskeyError::AuditUnavailable(_)
            | PasskeyError::Store(_)
            | PasskeyError::Internal(_) => f.write_str("authentication unavailable"),
        }
    }
}

impl std::error::Error for PasskeyError {}

impl From<PgError> for PasskeyError {
    fn from(e: PgError) -> Self {
        PasskeyError::Store(e)
    }
}

fn refused(r: Refusal) -> PasskeyError {
    PasskeyError::Refused(r)
}

type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

fn system_clock() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

fn unb64(text: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(text).ok()
}

/// A ceremony row's key: the challenge as 32 lowercase hex digits.
fn challenge_key(challenge: u128) -> String {
    format!("{challenge:032x}")
}

/// One statement runner over a plain connection or an open transaction, so a ceremony can be taken in either.
trait Exec {
    fn run(&mut self, sql: &str, params: &[Option<&str>]) -> Result<Rows, PgError>;
}

impl Exec for Connection {
    fn run(&mut self, sql: &str, params: &[Option<&str>]) -> Result<Rows, PgError> {
        self.query(sql, params)
    }
}

impl Exec for Transaction<'_> {
    fn run(&mut self, sql: &str, params: &[Option<&str>]) -> Result<Rows, PgError> {
        self.query(sql, params)
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The stored verifier of a grant secret: SHA-256, in hex.
fn grant_verifier(secret: &[u8]) -> String {
    hex(&Sha256::digest(secret))
}

/// What an operator path asks for when it issues a first-enrollment grant.
#[derive(Debug, Clone)]
pub struct GrantRequest<'a> {
    /// The provisioned subject the grant enrolls a passkey for.
    pub subject: &'a str,
    /// The authenticated operator who issues it, for the audit row.
    pub operator: &'a str,
    /// How long the grant lives. Zero is refused. More than [`MAX_ENROLLMENT_GRANT_SECS`] is clamped.
    pub ttl_secs: u64,
    /// Accept the enrollment even when the subject already holds a passkey.
    pub allow_existing: bool,
}

/// A first-enrollment grant, as issued. Hand [`EnrollmentGrant::expose`] to the person once, out of band. The
/// grant text never appears in `Debug` output.
pub struct EnrollmentGrant {
    token: Redacted<String>,
    subject: String,
    expires_at: u64,
    allow_existing: bool,
}

impl EnrollmentGrant {
    /// The grant text the enrollment routes take. Never log it.
    pub fn expose(&self) -> &str {
        self.token.expose()
    }

    /// The subject the grant is bound to.
    pub fn subject(&self) -> &str {
        &self.subject
    }

    /// When the grant expires, in seconds since the Unix epoch.
    pub fn expires_at(&self) -> u64 {
        self.expires_at
    }

    /// Whether the grant enrolls a subject that already holds a passkey.
    pub fn allows_existing(&self) -> bool {
        self.allow_existing
    }
}

impl fmt::Debug for EnrollmentGrant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnrollmentGrant")
            .field("token", &self.token)
            .field("subject", &self.subject)
            .field("expires_at", &self.expires_at)
            .field("allow_existing", &self.allow_existing)
            .finish()
    }
}

/// A presented grant, split into its row id and its secret.
struct PresentedGrant {
    id: String,
    secret: Vec<u8>,
}

/// Split a presented grant. Nothing, or only spaces, is missing. Anything else that is not `<32 hex>.<secret>`
/// is unknown, so a malformed grant and a forged one look the same.
fn parse_grant(grant: Option<&str>) -> Result<PresentedGrant, PasskeyError> {
    let Some(text) = grant.map(str::trim).filter(|t| !t.is_empty()) else {
        return Err(refused(Refusal::GrantMissing));
    };
    let (id, secret) = text.split_once('.').ok_or(refused(Refusal::GrantUnknown))?;
    if id.len() != 32
        || !id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(refused(Refusal::GrantUnknown));
    }
    let secret = unb64(secret)
        .filter(|s| s.len() == 32)
        .ok_or(refused(Refusal::GrantUnknown))?;
    Ok(PresentedGrant {
        id: id.to_string(),
        secret,
    })
}

/// A stored credential, as read for one assertion.
struct StoredCredential {
    subject: String,
    public_key: Vec<u8>,
    dynamic_state: [u8; 7],
    sign_count: i64,
}

/// A taken ceremony row.
struct Ceremony {
    state: Vec<u8>,
    /// The step-up time an own registration recorded, if any.
    step_up_at: Option<u64>,
    /// The session a passkey step-up assertion was begun in, if this is one.
    session: Option<String>,
}

/// One of the signed-in subject's passkeys, as [`Passkeys::list`] shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasskeySummary {
    /// The credential id, base64url, as [`Passkeys::remove`] takes it.
    pub credential_id: String,
    /// When it was registered, in seconds since the Unix epoch.
    pub created_at: u64,
    /// When it last signed in, in seconds since the Unix epoch. `None` if never.
    pub last_used_at: Option<u64>,
}

/// Passkey registration and assertion against Postgres.
pub struct Passkeys {
    pool: Pool,
    audit: Arc<AuditLog>,
    guard: Arc<LoginGuard>,
    rp_id: RpId,
    origin: String,
    ceremony_secs: u64,
    step_up_secs: u64,
    clock: Clock,
    wait: Duration,
    decoy_key: zeroize::Zeroizing<[u8; 32]>,
}

/// Whether `origin` under `rp_id` is the one plain-http origin allowed ([`PasskeyConfig::origin`]). It matches the
/// whole string against that shape and parses no URL, so a look-alike has nothing to slip through.
fn is_local_http_origin(rp_id: &str, origin: &str) -> bool {
    let port_is_valid = |port: &str| {
        // `u16::from_str` also takes a leading `+`, so the digits are checked first.
        port.bytes().all(|b| b.is_ascii_digit())
            && !port.starts_with('0')
            && port.parse::<u16>().is_ok()
    };
    rp_id == "localhost"
        && match origin.strip_prefix("http://localhost") {
            Some("") => true,
            Some(rest) => rest.strip_prefix(':').is_some_and(port_is_valid),
            None => false,
        }
}

/// Check the configured origin against the relying-party id, and return the origin a ceremony allows.
fn allowed_origin<'a>(rp_id: &str, configured: &'a str) -> Result<&'a str, PasskeyError> {
    // The local origin is matched as configured, before any trimming.
    if is_local_http_origin(rp_id, configured) {
        return Ok(configured);
    }
    let origin = configured.trim_end_matches('/');
    let host = origin
        .strip_prefix("https://")
        .ok_or(PasskeyError::Config(
            "the origin must be https://, or http://localhost[:port] with the relying-party id localhost",
        ))?;
    let host = host.split(':').next().unwrap_or("");
    if host.is_empty() || host.contains('/') {
        return Err(PasskeyError::Config(
            "the origin must be scheme and host only",
        ));
    }
    // The relying-party id must be the origin's host or a registrable suffix of it.
    if host != rp_id && !host.ends_with(&format!(".{rp_id}")) {
        return Err(PasskeyError::Config(
            "the relying-party id must be the origin's host or a parent domain of it",
        ));
    }
    Ok(origin)
}

/// Length of a decoy credential id: the WebAuthn minimum, and the length many platform passkeys use.
const DECOY_ID_LEN: usize = 16;

impl Passkeys {
    /// `pool` connects as the app role to the app database. `audit` writes to the audit database. `guard` is a
    /// [`LoginGuard`], or an `Arc` of one shared with the password path.
    pub fn new(
        pool: Pool,
        audit: Arc<AuditLog>,
        guard: impl Into<Arc<LoginGuard>>,
        config: &PasskeyConfig,
    ) -> Result<Passkeys, PasskeyError> {
        let domain = AsciiDomain::try_from(config.rp_id.clone())
            .map_err(|_| PasskeyError::Config("the relying-party id is not a domain"))?;
        let origin = allowed_origin(&config.rp_id, &config.origin)?;
        let mut decoy_key = zeroize::Zeroizing::new([0u8; 32]);
        getrandom::fill(&mut decoy_key[..])
            .map_err(|_| PasskeyError::Internal("no randomness".into()))?;
        Ok(Passkeys {
            pool,
            audit,
            guard: guard.into(),
            rp_id: RpId::Domain(domain),
            origin: origin.to_string(),
            ceremony_secs: MAX_CEREMONY_SECS,
            step_up_secs: STEP_UP_WINDOW_SECS,
            clock: Arc::new(system_clock),
            wait: Duration::from_secs(5),
            decoy_key,
        })
    }

    /// The secret that derives the decoy credential a subject with no passkey is offered ([`Passkeys::begin_assertion`]).
    /// [`Passkeys::new`] draws a random one, so one process answers one subject with the same decoy every time. An
    /// app that runs more than one process gives each the same key, such as a secret CCSD releases, so every process
    /// offers one subject the same decoy. Never log it.
    pub fn with_decoy_key(mut self, key: [u8; 32]) -> Passkeys {
        self.decoy_key = zeroize::Zeroizing::new(key);
        self
    }

    /// Shorten the ceremony lifetime. Longer than [`MAX_CEREMONY_SECS`] is clamped. Zero is refused.
    pub fn with_ceremony_secs(mut self, secs: u64) -> Result<Passkeys, PasskeyError> {
        if secs == 0 {
            return Err(PasskeyError::Config(
                "a ceremony must live at least one second",
            ));
        }
        self.ceremony_secs = secs.min(MAX_CEREMONY_SECS);
        Ok(self)
    }

    /// Set the step-up window, product policy. Longer than [`MAX_STEP_UP_WINDOW_SECS`] is clamped. Zero is refused.
    pub fn with_step_up_secs(mut self, secs: u64) -> Result<Passkeys, PasskeyError> {
        if secs == 0 {
            return Err(PasskeyError::Config(
                "a step-up window must be at least one second",
            ));
        }
        self.step_up_secs = secs.min(MAX_STEP_UP_WINDOW_SECS);
        Ok(self)
    }

    /// The step-up window in force, in seconds.
    pub fn step_up_secs(&self) -> u64 {
        self.step_up_secs
    }

    /// Replace the clock, in seconds since the Unix epoch. Ceremony expiry reads it. For tests.
    pub fn with_clock(mut self, clock: impl Fn() -> u64 + Send + Sync + 'static) -> Passkeys {
        self.clock = Arc::new(clock);
        self
    }

    /// The configured relying-party id.
    pub fn rp_id(&self) -> &str {
        self.rp_id.as_ref()
    }

    /// The configured allowed origin.
    pub fn origin(&self) -> &str {
        &self.origin
    }

    fn timeout_ms(&self) -> NonZeroU32 {
        NonZeroU32::new((self.ceremony_secs * 1000) as u32).unwrap_or(NonZeroU32::MIN)
    }

    fn audit_entry(
        &self,
        action: &str,
        subject: &str,
        result: AuditResult,
        note: Option<String>,
    ) -> Result<(), AuditError> {
        self.audit.record(&AuditEntry {
            action: action.into(),
            actor_id: subject.into(),
            actor_kind: ActorKind::User,
            resource_type: "passkey".into(),
            resource_id: subject.into(),
            result,
            justification: note,
            on_behalf_of: None,
        })
    }

    /// The subject's user handle, created on first use.
    fn user_handle(&self, subject: &str) -> Result<UserHandle16, PasskeyError> {
        let fresh = UserHandle16::new();
        let fresh = b64(&fresh.encode().unwrap_or_else(|e| match e {}));
        let mut c = self.pool.get(self.wait)?;
        c.query(
            "insert into passkey_users (subject, user_handle) values ($1, $2) on conflict (subject) do nothing",
            &[Some(subject), Some(&fresh)],
        )?;
        let r = c.query(
            "select user_handle from passkey_users where subject = $1",
            &[Some(subject)],
        )?;
        let text = r
            .rows
            .first()
            .and_then(|row| row[0].clone())
            .ok_or_else(|| PasskeyError::Internal("user handle missing".into()))?;
        let bytes: [u8; 16] = unb64(&text)
            .and_then(|b| b.try_into().ok())
            .ok_or_else(|| PasskeyError::Internal("stored user handle is malformed".into()))?;
        Ok(UserHandle16::decode(bytes).unwrap_or_else(|e| match e {}))
    }

    /// The decoy credential for `subject`: SHA-256 over the decoy key and the subject, cut to [`DECOY_ID_LEN`] bytes,
    /// with the `internal` transport a platform passkey reports.
    fn decoy(&self, subject: &str) -> Result<PublicKeyCredentialDescriptor<Vec<u8>>, PasskeyError> {
        let mut h = Sha256::new();
        h.update(b"melt-passkey-decoy-v1\0");
        h.update(&self.decoy_key[..]);
        h.update((subject.len() as u64).to_be_bytes());
        h.update(subject.as_bytes());
        let id = h.finalize()[..DECOY_ID_LEN].to_vec();
        let id = CredentialId::<Vec<u8>>::decode(id)
            .map_err(|e| PasskeyError::Internal(format!("{e:?}")))?;
        let transports =
            AuthTransports::decode(0x4).map_err(|e| PasskeyError::Internal(format!("{e:?}")))?;
        Ok(PublicKeyCredentialDescriptor { id, transports })
    }

    /// The subject's credentials, as descriptors for `excludeCredentials` or `allowCredentials`.
    fn descriptors(
        &self,
        subject: &str,
    ) -> Result<Vec<PublicKeyCredentialDescriptor<Vec<u8>>>, PasskeyError> {
        let r = self.pool.get(self.wait)?.query(
            "select credential_id, transports::text from passkey_credentials where subject = $1 order by created_at",
            &[Some(subject)],
        )?;
        let mut out = Vec::new();
        for row in &r.rows {
            let field = |i: usize| row.get(i).and_then(|v| v.as_deref()).unwrap_or("");
            let id = unb64(field(0)).and_then(|b| CredentialId::<Vec<u8>>::decode(b).ok());
            let transports = field(1)
                .parse::<u8>()
                .ok()
                .and_then(|t| AuthTransports::decode(t).ok());
            if let (Some(id), Some(transports)) = (id, transports) {
                out.push(PublicKeyCredentialDescriptor { id, transports });
            }
        }
        Ok(out)
    }

    fn store_ceremony(
        &self,
        challenge: u128,
        kind: &str,
        subject: &str,
        state: &[u8],
        step_up_at: Option<u64>,
        session: Option<&str>,
    ) -> Result<(), PasskeyError> {
        let expires_at = (self.clock)()
            .saturating_add(self.ceremony_secs)
            .to_string();
        let step_up_at = step_up_at.map(|t| t.to_string());
        self.pool.get(self.wait)?.query(
            "insert into passkey_ceremonies (challenge, kind, subject, state, expires_at, step_up_at, session) values ($1, $2, $3, $4, $5::bigint, $6::bigint, $7)",
            &[Some(&challenge_key(challenge)), Some(kind), Some(subject), Some(&b64(state)), Some(&expires_at), step_up_at.as_deref(), session],
        )?;
        Ok(())
    }

    /// Take a ceremony: read and delete its row in one statement, so it works once. Then check that it
    /// belongs to `subject` and has not expired.
    fn take_ceremony(
        &self,
        db: &mut impl Exec,
        challenge: u128,
        kind: &str,
        subject: &str,
    ) -> Result<Ceremony, PasskeyError> {
        let r = db.run(
            "delete from passkey_ceremonies where challenge = $1 and kind = $2 returning subject, state, expires_at::text, step_up_at::text, session",
            &[Some(&challenge_key(challenge)), Some(kind)],
        )?;
        let row = r.rows.first().ok_or(refused(Refusal::UnknownChallenge))?;
        let field = |i: usize| row.get(i).and_then(|v| v.as_deref()).unwrap_or("");
        if field(0) != subject {
            return Err(refused(Refusal::ChallengeForAnotherUser));
        }
        let expires_at: u64 = field(2)
            .parse()
            .map_err(|_| refused(Refusal::UnknownChallenge))?;
        if (self.clock)() >= expires_at {
            return Err(refused(Refusal::ChallengeExpired));
        }
        let step_up_at = match row.get(3).and_then(|v| v.as_deref()) {
            None => None,
            Some(t) => Some(t.parse().map_err(|_| refused(Refusal::UnknownChallenge))?),
        };
        Ok(Ceremony {
            state: unb64(field(1)).ok_or(refused(Refusal::UnknownChallenge))?,
            step_up_at,
            session: row.get(4).and_then(|v| v.as_deref()).map(str::to_string),
        })
    }

    /// Start registering a passkey for `subject`. Returns the `PublicKeyCredentialCreationOptions` JSON to
    /// hand to `navigator.credentials.create`.
    pub fn begin_registration(&self, subject: &str) -> Result<String, PasskeyError> {
        self.start_registration(subject, None)
    }

    fn start_registration(
        &self,
        subject: &str,
        step_up_at: Option<u64>,
    ) -> Result<String, PasskeyError> {
        let name = Username::try_from(subject)
            .map_err(|_| PasskeyError::Config("the subject is not a valid WebAuthn user name"))?;
        let handle = self.user_handle(subject)?;
        let exclude = self.descriptors(subject)?;
        let mut options = PublicKeyCredentialCreationOptions::passkey(
            &self.rp_id,
            PublicKeyCredentialUserEntity {
                name,
                id: &handle,
                display_name: None,
            },
            exclude,
        );
        options.timeout = self.timeout_ms();
        let (server, client) = options
            .start_ceremony()
            .map_err(|e| PasskeyError::Internal(format!("{e:?}")))?;
        let json =
            serde_json::to_string(&client).map_err(|e| PasskeyError::Internal(e.to_string()))?;
        let state = server
            .encode()
            .map_err(|e| PasskeyError::Internal(format!("{e:?}")))?;
        self.store_ceremony(
            server.sent_challenge().0,
            "register",
            subject,
            &state,
            step_up_at,
            None,
        )?;
        Ok(json)
    }

    /// Start registering a passkey on the signed-in subject's own subject. `claims` are the request's session, from
    /// [`crate::session::Sessions::authenticate`] or, for a restricted session,
    /// [`crate::session::Sessions::authenticate_for`]. `subject` is the subject the request names. Any subject but
    /// `claims.sub` is refused with [`Refusal::NotOwnSubject`]. When the subject has a password, `step_up` must be a
    /// [`crate::password::Passwords::step_up`] of this session within the step-up window, and its time is recorded
    /// on the ceremony. Every refusal is audited.
    pub fn begin_own_registration(
        &self,
        claims: &Claims,
        subject: &str,
        step_up: Option<&StepUp>,
    ) -> Result<String, PasskeyError> {
        self.own_subject(claims, subject)?;
        let step_up_at = self
            .check_step_up(claims, step_up)
            .map_err(|e| self.deny("passkey.register", claims, subject, e))?;
        self.start_registration(subject, step_up_at)
    }

    /// Finish a registration started by [`Passkeys::begin_own_registration`], with the same own-subject check. When
    /// the subject has a password, the ceremony must carry a step-up still within the window.
    pub fn finish_own_registration(
        &self,
        claims: &Claims,
        subject: &str,
        response: &[u8],
    ) -> Result<String, PasskeyError> {
        self.own_subject(claims, subject)?;
        self.audited_registration(subject, self.register(subject, response, true))
    }

    fn own_subject(&self, claims: &Claims, subject: &str) -> Result<(), PasskeyError> {
        if claims.kind == TokenKind::User && claims.sub == subject {
            return Ok(());
        }
        Err(self.deny(
            "passkey.register",
            claims,
            subject,
            refused(Refusal::NotOwnSubject),
        ))
    }

    /// Audit a refusal of `claims.sub` acting on `resource`, best effort, and hand the error back. Nothing was
    /// granted, so a lost audit row refuses nothing more.
    fn deny(&self, action: &str, claims: &Claims, resource: &str, e: PasskeyError) -> PasskeyError {
        self.deny_note(action, claims, resource, describe(&e));
        e
    }

    /// Audit a refusal of `claims.sub` acting on `resource` with the note `why`, best effort.
    pub(crate) fn deny_note(&self, action: &str, claims: &Claims, resource: &str, why: String) {
        let _ = self.audit.record(&AuditEntry {
            action: action.into(),
            actor_id: claims.sub.clone(),
            actor_kind: ActorKind::User,
            resource_type: "passkey".into(),
            resource_id: resource.into(),
            result: AuditResult::Denied,
            justification: Some(why),
            on_behalf_of: None,
        });
    }

    /// Whether `subject` has a password credential. An app that never applied the password DDL has none.
    fn has_password(&self, subject: &str) -> Result<bool, PasskeyError> {
        let mut c = self.pool.get(self.wait)?;
        let table = c.query(
            "select (to_regclass('password_credentials') is not null)::text",
            &[],
        )?;
        if table.rows.first().and_then(|r| r[0].as_deref()) != Some("true") {
            return Ok(false);
        }
        let r = c.query(
            "select exists (select 1 from password_credentials where subject = $1)::text",
            &[Some(subject)],
        )?;
        Ok(r.rows.first().and_then(|r| r[0].as_deref()) == Some("true"))
    }

    /// A step-up time no older than the window.
    fn fresh(&self, verified_at: u64) -> Result<(), PasskeyError> {
        if (self.clock)().saturating_sub(verified_at) > self.step_up_secs {
            return Err(refused(Refusal::StepUpStale));
        }
        Ok(())
    }

    /// Whether `subject` holds a credential to step up with: a password or at least one passkey.
    fn holds_credential(&self, subject: &str) -> Result<bool, PasskeyError> {
        if self.has_password(subject)? {
            return Ok(true);
        }
        let r = self.pool.get(self.wait)?.query(
            "select exists (select 1 from passkey_credentials where subject = $1)::text",
            &[Some(subject)],
        )?;
        Ok(r.rows.first().and_then(|r| r[0].as_deref()) == Some("true"))
    }

    /// Check the step-up a sensitive change presents. The one subject that needs none is a subject with no
    /// password and no passkey, which has nothing to step up with (its first enrolment), and `None` is returned.
    /// Otherwise the step-up, from a password or a passkey, must exist, belong to `claims`' subject and session,
    /// and be fresh. Its time is returned.
    pub(crate) fn check_step_up(
        &self,
        claims: &Claims,
        step_up: Option<&StepUp>,
    ) -> Result<Option<u64>, PasskeyError> {
        if !self.holds_credential(&claims.sub)? {
            return Ok(None);
        }
        let s = step_up.ok_or(refused(Refusal::StepUpRequired))?;
        if s.subject() != claims.sub || s.session() != claims.jti {
            return Err(refused(Refusal::StepUpNotThisSession));
        }
        self.fresh(s.verified_at())?;
        Ok(Some(s.verified_at()))
    }

    /// Finish a registration with the browser's `RegistrationResponseJSON`. Returns the new credential id,
    /// base64url. Every outcome is audited.
    pub fn finish_registration(
        &self,
        subject: &str,
        response: &[u8],
    ) -> Result<String, PasskeyError> {
        self.audited_registration(subject, self.register(subject, response, false))
    }

    fn audited_registration(
        &self,
        subject: &str,
        out: Result<String, PasskeyError>,
    ) -> Result<String, PasskeyError> {
        let (result, note) = match &out {
            Ok(id) => (AuditResult::Allowed, Some(format!("credential {id}"))),
            Err(e) => (AuditResult::Denied, Some(describe(e))),
        };
        let audited = self.audit_entry("passkey.register", subject, result, note);
        match (out, audited) {
            (Ok(id), Ok(())) => Ok(id),
            (Ok(_), Err(e)) => Err(PasskeyError::AuditUnavailable(e)),
            (Err(e), _) => Err(e),
        }
    }

    /// `own`: the ceremony must carry a fresh step-up when the subject holds a password or a passkey.
    fn register(&self, subject: &str, response: &[u8], own: bool) -> Result<String, PasskeyError> {
        if response.len() > MAX_RESPONSE_BYTES {
            return Err(refused(Refusal::Malformed));
        }
        let registration: Registration =
            serde_json::from_slice(response).map_err(|_| refused(Refusal::Malformed))?;
        let challenge = registration
            .challenge()
            .map_err(|_| refused(Refusal::Malformed))?;
        let ceremony = {
            let mut db = self.pool.get(self.wait)?;
            self.take_ceremony(&mut *db, challenge.0, "register", subject)?
        };
        if own && self.holds_credential(subject)? {
            let at = ceremony
                .step_up_at
                .ok_or(refused(Refusal::StepUpRequired))?;
            self.fresh(at)?;
        }
        let mut db = self.pool.get(self.wait)?;
        self.store_credential(&mut *db, subject, &registration, &ceremony.state)
    }

    /// Verify a registration against its taken ceremony state and store the credential. Returns its id.
    fn store_credential(
        &self,
        db: &mut impl Exec,
        subject: &str,
        registration: &Registration,
        state: &[u8],
    ) -> Result<String, PasskeyError> {
        let server = RegistrationServerState::<16>::decode(state)
            .map_err(|e| PasskeyError::Internal(format!("{e:?}")))?;
        let allowed = [self.origin.as_str()];
        let options = RegistrationVerificationOptions::<&str, &str> {
            allowed_origins: &allowed,
            ..RegistrationVerificationOptions::default()
        };
        let credential = server
            .verify(&self.rp_id, registration, &options)
            .map_err(|e| refused(Refusal::Ceremony(format!("{e:?}"))))?;
        let (id, transports, _user, static_state, dynamic_state, _metadata) =
            credential.into_parts();
        let id_text = b64(id.encode().unwrap_or_else(|e| match e {}));
        let transports = transports
            .encode()
            .unwrap_or_else(|e| match e {})
            .to_string();
        let public_key = b64(&static_state.encode().unwrap_or_else(|e| match e {}));
        let dynamic = b64(&dynamic_state.encode().unwrap_or_else(|e| match e {}));
        let count = dynamic_state.sign_count.to_string();
        let now = (self.clock)().to_string();
        let r = db.run(
            "insert into passkey_credentials (credential_id, subject, transports, public_key, dynamic_state, sign_count, created_at) values ($1, $2, $3::smallint, $4, $5, $6::bigint, $7::bigint) on conflict (credential_id) do nothing",
            &[Some(&id_text), Some(subject), Some(&transports), Some(&public_key), Some(&dynamic), Some(&count), Some(&now)],
        )?;
        if r.affected() != Some(1) {
            return Err(refused(Refusal::DuplicateCredential));
        }
        Ok(id_text)
    }

    /// Start an assertion for `subject`. `ip` is the caller's address, for the rate limiter. Returns the
    /// `PublicKeyCredentialRequestOptions` JSON to hand to `navigator.credentials.get`.
    ///
    /// A subject with no passkey, known or not, gets decoy options (decided 7 November 2026, `docs/decisions.md`):
    /// one credential of [`DECOY_ID_LEN`] bytes derived from the decoy key and the subject, so the same subject gets
    /// the same decoy every time, and a ceremony row like any other. No authenticator holds the decoy, so the finish
    /// is refused like a wrong passkey. The passkey path never reveals whether a username has a passkey, as the
    /// password path never reveals whether it exists.
    pub fn begin_assertion(&self, subject: &str, ip: &str) -> Result<String, PasskeyError> {
        self.begin_assertion_in(subject, ip, None)
    }

    /// `session` is the session a step-up assertion is begun in, and `None` for a sign-in assertion. A step-up
    /// assertion gets no decoy: the subject is signed in and the answer reveals nothing it does not know.
    fn begin_assertion_in(
        &self,
        subject: &str,
        ip: &str,
        session: Option<&str>,
    ) -> Result<String, PasskeyError> {
        if let Decision::Denied { retry_after } = self.guard.check(ip, subject, Instant::now()) {
            return Err(PasskeyError::RateLimited(retry_after));
        }
        let mut descriptors = self.descriptors(subject)?;
        if descriptors.is_empty() {
            if session.is_some() {
                return Err(refused(Refusal::NoCredentials));
            }
            descriptors.push(self.decoy(subject)?);
        }
        let mut allowed = AllowedCredentials::new();
        for d in descriptors {
            allowed.push(d.into());
        }
        let mut options =
            NonDiscoverableCredentialRequestOptions::second_factor(&self.rp_id, allowed)
                .map_err(|_| refused(Refusal::NoCredentials))?;
        options.options().user_verification = UserVerificationRequirement::Required;
        options.options().timeout = self.timeout_ms();
        let (server, client) = options
            .start_ceremony()
            .map_err(|e| PasskeyError::Internal(format!("{e:?}")))?;
        let json =
            serde_json::to_string(&client).map_err(|e| PasskeyError::Internal(e.to_string()))?;
        let state = server
            .encode()
            .map_err(|e| PasskeyError::Internal(format!("{e:?}")))?;
        self.store_ceremony(
            server.sent_challenge().0,
            "assert",
            subject,
            &state,
            None,
            session,
        )?;
        Ok(json)
    }

    /// Finish an assertion with the browser's `AuthenticationResponseJSON`. On success returns the verified
    /// subject. Rate limited, and audited on every outcome. It issues no session: a sign-in route calls
    /// [`crate::password::Passwords::passkey_sign_in`], which calls this and then issues a restricted session while
    /// the subject's password is must-rotate. Issuing a full session on this subject with
    /// [`crate::session::Sessions::issue`] would skip that rule.
    pub fn finish_assertion(
        &self,
        subject: &str,
        ip: &str,
        response: &[u8],
    ) -> Result<String, PasskeyError> {
        self.finish_assertion_in(subject, ip, response, None, "passkey.assert")
    }

    /// `session` is the session the ceremony must have been begun in, `None` for a sign-in assertion. An assertion
    /// begun in one kind or one session is refused in another.
    fn finish_assertion_in(
        &self,
        subject: &str,
        ip: &str,
        response: &[u8],
        session: Option<&str>,
        action: &str,
    ) -> Result<String, PasskeyError> {
        if let Decision::Denied { retry_after } = self.guard.check(ip, subject, Instant::now()) {
            let _ = self.audit_entry(
                action,
                subject,
                AuditResult::Denied,
                Some(format!("rate limited, from {ip}")),
            );
            return Err(PasskeyError::RateLimited(retry_after));
        }
        let out = self.assert(subject, response, session);
        match &out {
            Ok(()) => self.guard.record_success(ip, subject),
            Err(PasskeyError::Refused(_)) => self.guard.record_failure(ip, subject, Instant::now()),
            Err(_) => {}
        }
        let (result, note) = match &out {
            Ok(()) => (AuditResult::Allowed, format!("from {ip}")),
            Err(e) => (AuditResult::Denied, format!("{}, from {ip}", describe(e))),
        };
        let audited = self.audit_entry(action, subject, result, Some(note));
        match (out, audited) {
            (Ok(()), Ok(())) => Ok(subject.to_string()),
            (Ok(()), Err(e)) => Err(PasskeyError::AuditUnavailable(e)),
            (Err(e), _) => Err(e),
        }
    }

    fn credential(&self, id: &str) -> Result<Option<StoredCredential>, PasskeyError> {
        let r = self.pool.get(self.wait)?.query(
            "select subject, public_key, dynamic_state, sign_count::text from passkey_credentials where credential_id = $1",
            &[Some(id)],
        )?;
        let Some(row) = r.rows.first() else {
            return Ok(None);
        };
        let field = |i: usize| row.get(i).and_then(|v| v.as_deref()).unwrap_or("");
        let bad = || PasskeyError::Internal("stored credential is malformed".into());
        Ok(Some(StoredCredential {
            subject: field(0).to_string(),
            public_key: unb64(field(1)).ok_or_else(bad)?,
            dynamic_state: unb64(field(2))
                .and_then(|b| b.try_into().ok())
                .ok_or_else(bad)?,
            sign_count: field(3).parse().map_err(|_| bad())?,
        }))
    }

    fn assert(
        &self,
        subject: &str,
        response: &[u8],
        session: Option<&str>,
    ) -> Result<(), PasskeyError> {
        if response.len() > MAX_RESPONSE_BYTES {
            return Err(refused(Refusal::Malformed));
        }
        let authentication: NonDiscoverableAuthentication16 =
            serde_json::from_slice(response).map_err(|_| refused(Refusal::Malformed))?;
        let challenge = authentication
            .challenge()
            .map_err(|_| refused(Refusal::Malformed))?;
        let ceremony = self.take_ceremony(
            &mut *self.pool.get(self.wait)?,
            challenge.0,
            "assert",
            subject,
        )?;
        if ceremony.session.as_deref() != session {
            return Err(refused(Refusal::ChallengeForAnotherSession));
        }
        let server = NonDiscoverableAuthenticationServerState::decode(ceremony.state.as_slice())
            .map_err(|e| PasskeyError::Internal(format!("{e:?}")))?;
        let id_text = b64(authentication
            .raw_id()
            .encode()
            .unwrap_or_else(|e| match e {}));
        let stored = self
            .credential(&id_text)?
            .ok_or(refused(Refusal::UnknownCredential))?;
        if stored.subject != subject {
            return Err(refused(Refusal::CredentialOfAnotherUser));
        }
        let handle = self.user_handle(subject)?;
        let static_state = StaticState::decode(stored.public_key.as_slice())
            .map_err(|e| PasskeyError::Internal(format!("{e:?}")))?;
        let dynamic_state = DynamicState::decode(stored.dynamic_state)
            .map_err(|e| PasskeyError::Internal(format!("{e:?}")))?;
        let mut credential = AuthenticatedCredential::new(
            authentication.raw_id(),
            &handle,
            static_state,
            dynamic_state,
        )
        .map_err(|e| PasskeyError::Internal(format!("{e:?}")))?;
        let allowed = [self.origin.as_str()];
        let options = AuthenticationVerificationOptions::<&str, &str> {
            allowed_origins: &allowed,
            sig_counter_enforcement: SignatureCounterEnforcement::Fail,
            ..AuthenticationVerificationOptions::default()
        };
        let changed = server
            .verify(&self.rp_id, &authentication, &mut credential, &options)
            .map_err(|e| refused(Refusal::Ceremony(format!("{e:?}"))))?;
        let now = (self.clock)().to_string();
        let old_count = stored.sign_count.to_string();
        let (dynamic, count) = if changed {
            let d = credential.dynamic_state();
            (
                b64(&d.encode().unwrap_or_else(|e| match e {})),
                d.sign_count.to_string(),
            )
        } else {
            (b64(&stored.dynamic_state), old_count.clone())
        };
        // Compare-and-set on the counter, so two assertions that both read the old counter cannot both win.
        let r = self.pool.get(self.wait)?.query(
            "update passkey_credentials set dynamic_state = $2, sign_count = $3::bigint, last_used_at = $4::bigint where credential_id = $1 and sign_count = $5::bigint",
            &[Some(&id_text), Some(&dynamic), Some(&count), Some(&now), Some(&old_count)],
        )?;
        if r.affected() != Some(1) {
            return Err(refused(Refusal::CounterRace));
        }
        Ok(())
    }

    // ---- list and remove ----

    /// The claims list and remove act for: a full user session's.
    fn full_session(&self, claims: &Claims) -> Result<(), PasskeyError> {
        if claims.kind != TokenKind::User {
            return Err(refused(Refusal::NotOwnSubject));
        }
        if is_restricted(claims) {
            return Err(refused(Refusal::RestrictedSession));
        }
        Ok(())
    }

    /// Start a passkey step-up: an assertion over `claims.sub`'s own passkeys, bound to the session `claims.jti`.
    /// Returns the `PublicKeyCredentialRequestOptions` JSON. A subject with no passkey is refused
    /// ([`Refusal::NoCredentials`]). Rate limited like any assertion, and a refusal is audited as `passkey.step_up`.
    pub fn begin_step_up(&self, claims: &Claims, ip: &str) -> Result<String, PasskeyError> {
        if claims.kind != TokenKind::User {
            return Err(self.deny(
                "passkey.step_up",
                claims,
                &claims.sub,
                refused(Refusal::NotOwnSubject),
            ));
        }
        self.begin_assertion_in(&claims.sub, ip, Some(&claims.jti))
            .map_err(|e| self.deny("passkey.step_up", claims, &claims.sub, e))
    }

    /// Finish a passkey step-up begun by [`Passkeys::begin_step_up`] in this session. The assertion is verified by
    /// the same code as [`Passkeys::finish_assertion`] (user verification required, counter enforced). Returns the
    /// [`StepUp`], bound to the subject, the session and the verification time. Every outcome is audited as
    /// `passkey.step_up`, and a success that cannot be audited is refused.
    pub fn finish_step_up(
        &self,
        claims: &Claims,
        ip: &str,
        response: &[u8],
    ) -> Result<StepUp, PasskeyError> {
        if claims.kind != TokenKind::User {
            return Err(self.deny(
                "passkey.step_up",
                claims,
                &claims.sub,
                refused(Refusal::NotOwnSubject),
            ));
        }
        self.finish_assertion_in(
            &claims.sub,
            ip,
            response,
            Some(&claims.jti),
            "passkey.step_up",
        )?;
        Ok(StepUp::new(
            claims.sub.clone(),
            claims.jti.clone(),
            (self.clock)(),
        ))
    }

    /// The signed-in subject's own passkeys, oldest first. `claims` are a full session's, from
    /// [`crate::session::Sessions::authenticate`]. Only `claims.sub`'s passkeys are read.
    pub fn list(&self, claims: &Claims) -> Result<Vec<PasskeySummary>, PasskeyError> {
        self.full_session(claims)?;
        let r = self.pool.get(self.wait)?.query(
            "select credential_id, created_at::text, last_used_at::text from passkey_credentials where subject = $1 order by created_at, credential_id",
            &[Some(&claims.sub)],
        )?;
        let bad = || PasskeyError::Internal("stored credential is malformed".into());
        r.rows
            .iter()
            .map(|row| {
                let field = |i: usize| row.get(i).and_then(|v| v.as_deref());
                Ok(PasskeySummary {
                    credential_id: field(0).ok_or_else(bad)?.to_string(),
                    created_at: field(1).and_then(|t| t.parse().ok()).ok_or_else(bad)?,
                    last_used_at: match field(2) {
                        None => None,
                        Some(t) => Some(t.parse().map_err(|_| bad())?),
                    },
                })
            })
            .collect()
    }

    /// Remove one of the signed-in subject's own passkeys. `claims` are a full session's. When the subject has a
    /// password, `step_up` must be a [`crate::password::Passwords::step_up`] of this session within the step-up
    /// window. A passkey of another subject is refused ([`Refusal::CredentialOfAnotherUser`]) and left in place.
    /// Every outcome is audited as `passkey.remove` on the credential id. The removal and its audit row commit
    /// together: a removal that cannot be audited is rolled back.
    pub fn remove(
        &self,
        claims: &Claims,
        credential_id: &str,
        step_up: Option<&StepUp>,
    ) -> Result<(), PasskeyError> {
        let out = self
            .full_session(claims)
            .and_then(|()| self.check_step_up(claims, step_up))
            .and_then(|_| self.remove_inner(claims, credential_id));
        out.map_err(|e| match e {
            // The audit row is what failed, so there is nothing more to write.
            PasskeyError::AuditUnavailable(_) => e,
            e => self.deny("passkey.remove", claims, credential_id, e),
        })
    }

    fn remove_inner(&self, claims: &Claims, credential_id: &str) -> Result<(), PasskeyError> {
        let subject = claims.sub.as_str();
        let mut db = self.pool.get(self.wait)?;
        db.transaction(|tx| {
            let r = tx.query(
                "delete from passkey_credentials where credential_id = $1 and subject = $2",
                &[Some(credential_id), Some(subject)],
            )?;
            if r.affected() != Some(1) {
                let held = tx.query(
                    "select exists (select 1 from passkey_credentials where credential_id = $1)::text",
                    &[Some(credential_id)],
                )?;
                return Err(refused(
                    if held.rows.first().and_then(|r| r[0].as_deref()) == Some("true") {
                        Refusal::CredentialOfAnotherUser
                    } else {
                        Refusal::UnknownCredential
                    },
                ));
            }
            // The last credential of a subject with no password stays: a stolen session must not lock the owner out.
            let left = tx.query(
                "select exists (select 1 from passkey_credentials where subject = $1)::text",
                &[Some(subject)],
            )?;
            if left.rows.first().and_then(|r| r[0].as_deref()) != Some("true") {
                let table = tx.query(
                    "select (to_regclass('password_credentials') is not null)::text",
                    &[],
                )?;
                let mut has_password = false;
                if table.rows.first().and_then(|r| r[0].as_deref()) == Some("true") {
                    let r = tx.query(
                        "select exists (select 1 from password_credentials where subject = $1)::text",
                        &[Some(subject)],
                    )?;
                    has_password = r.rows.first().and_then(|r| r[0].as_deref()) == Some("true");
                }
                if !has_password {
                    return Err(refused(Refusal::LastCredential));
                }
            }
            self.audit
                .record(&AuditEntry {
                    action: "passkey.remove".into(),
                    actor_id: subject.into(),
                    actor_kind: ActorKind::User,
                    resource_type: "passkey".into(),
                    resource_id: credential_id.into(),
                    result: AuditResult::Allowed,
                    justification: Some(format!("subject {subject}")),
                    on_behalf_of: None,
                })
                .map_err(PasskeyError::AuditUnavailable)
        })
    }

    /// The administrator half of [`crate::password::Passwords::remove_passkeys_of`], which has already checked that
    /// `admin` is an administrator with a fresh step-up. Removes `credential_id` of `subject`, or every passkey of
    /// `subject` when it is `None`, and returns the removed credential ids. A credential id of another subject is
    /// refused ([`Refusal::CredentialOfAnotherUser`]) and left in place. The removal and its `passkey.admin_remove`
    /// audit row, with the administrator as actor and the subject and credential ids as resource, commit together.
    pub(crate) fn remove_of_subject(
        &self,
        admin: &Claims,
        subject: &str,
        credential_id: Option<&str>,
    ) -> Result<Vec<String>, PasskeyError> {
        let mut db = self.pool.get(self.wait)?;
        db.transaction(|tx| {
            let removed: Vec<String> = match credential_id {
                Some(id) => {
                    let r = tx.query(
                        "delete from passkey_credentials where credential_id = $1 and subject = $2",
                        &[Some(id), Some(subject)],
                    )?;
                    if r.affected() != Some(1) {
                        let held = tx.query(
                            "select exists (select 1 from passkey_credentials where credential_id = $1)::text",
                            &[Some(id)],
                        )?;
                        return Err(refused(
                            if held.rows.first().and_then(|r| r[0].as_deref()) == Some("true") {
                                Refusal::CredentialOfAnotherUser
                            } else {
                                Refusal::UnknownCredential
                            },
                        ));
                    }
                    vec![id.to_string()]
                }
                None => tx
                    .query(
                        "delete from passkey_credentials where subject = $1 returning credential_id",
                        &[Some(subject)],
                    )?
                    .rows
                    .iter()
                    .filter_map(|row| row.first().and_then(|v| v.clone()))
                    .collect(),
            };
            self.audit
                .record(&AuditEntry {
                    action: "passkey.admin_remove".into(),
                    actor_id: admin.sub.clone(),
                    actor_kind: ActorKind::User,
                    resource_type: "passkey".into(),
                    resource_id: admin_resource(subject, &removed.join(",")),
                    result: AuditResult::Allowed,
                    justification: Some(format!(
                        "administrator {} removed {} passkey(s) of subject {subject}",
                        admin.sub,
                        removed.len()
                    )),
                    on_behalf_of: None,
                })
                .map_err(PasskeyError::AuditUnavailable)?;
            Ok(removed)
        })
    }

    // ---- first-enrollment grants ----

    /// Issue a first-enrollment grant for `req.subject`. Call it only from an operator path that has already
    /// authenticated `req.operator`, such as `melt_runbook::auth::issue_enrollment_grant`. The issue is audited
    /// without the grant text. A grant that cannot be audited is withdrawn and refused.
    pub fn issue_enrollment_grant(
        &self,
        req: &GrantRequest<'_>,
    ) -> Result<EnrollmentGrant, PasskeyError> {
        Username::try_from(req.subject)
            .map_err(|_| PasskeyError::Config("the subject is not a valid WebAuthn user name"))?;
        if req.operator.trim().is_empty() {
            return Err(PasskeyError::Config(
                "a grant needs the operator who issues it",
            ));
        }
        if req.ttl_secs == 0 {
            return Err(PasskeyError::Config(
                "a grant must live at least one second",
            ));
        }
        let ttl = req.ttl_secs.min(MAX_ENROLLMENT_GRANT_SECS);
        let mut id = [0u8; 16];
        let mut secret = zeroize::Zeroizing::new([0u8; 32]);
        getrandom::fill(&mut id)
            .and_then(|()| getrandom::fill(&mut secret[..]))
            .map_err(|_| PasskeyError::Internal("no randomness for a grant".into()))?;
        let id = hex(&id);
        let expires_at = (self.clock)().saturating_add(ttl);
        let expires_text = expires_at.to_string();
        let allow = if req.allow_existing { "true" } else { "false" };
        self.pool.get(self.wait)?.query(
            "insert into passkey_enrollment_grants (grant_id, verifier, subject, allow_existing, issued_by, expires_at) values ($1, $2, $3, $4::boolean, $5, $6::bigint)",
            &[Some(&id), Some(&grant_verifier(&secret[..])), Some(req.subject), Some(allow), Some(req.operator), Some(&expires_text)],
        )?;
        let audited = self.audit.record(&AuditEntry {
            action: "passkey.enrollment_grant".into(),
            actor_id: req.operator.into(),
            actor_kind: ActorKind::User,
            resource_type: "passkey".into(),
            resource_id: req.subject.into(),
            result: AuditResult::Allowed,
            justification: Some(format!(
                "expires at {expires_at}, existing passkeys {}",
                if req.allow_existing {
                    "allowed"
                } else {
                    "refused"
                }
            )),
            on_behalf_of: None,
        });
        if let Err(e) = audited {
            self.pool.get(self.wait)?.query(
                "delete from passkey_enrollment_grants where grant_id = $1",
                &[Some(&id)],
            )?;
            return Err(PasskeyError::AuditUnavailable(e));
        }
        Ok(EnrollmentGrant {
            token: Redacted::new(format!("{id}.{}", b64(&secret[..]))),
            subject: req.subject.to_string(),
            expires_at,
            allow_existing: req.allow_existing,
        })
    }

    /// Check a presented grant for `subject` at `now`. `lock` holds the grant row until the transaction ends.
    /// The secret is checked first, in constant time, so nothing about a grant leaks to a caller without it.
    fn check_grant(
        &self,
        db: &mut impl Exec,
        grant: &PresentedGrant,
        subject: &str,
        now: u64,
        lock: bool,
    ) -> Result<(), PasskeyError> {
        let sql = if lock {
            "select verifier, subject, allow_existing::text, expires_at::text, used_at::text from passkey_enrollment_grants where grant_id = $1 for update"
        } else {
            "select verifier, subject, allow_existing::text, expires_at::text, used_at::text from passkey_enrollment_grants where grant_id = $1"
        };
        let r = db.run(sql, &[Some(&grant.id)])?;
        let row = r.rows.first().ok_or(refused(Refusal::GrantUnknown))?;
        let field = |i: usize| row.get(i).and_then(|v| v.as_deref());
        let stored = field(0).unwrap_or("");
        let presented = grant_verifier(&grant.secret);
        if !bool::from(presented.as_bytes().ct_eq(stored.as_bytes())) {
            return Err(refused(Refusal::GrantUnknown));
        }
        if field(4).is_some() {
            return Err(refused(Refusal::GrantUsed));
        }
        let expires_at: u64 = field(3)
            .and_then(|t| t.parse().ok())
            .ok_or(refused(Refusal::GrantUnknown))?;
        if now >= expires_at {
            return Err(refused(Refusal::GrantExpired));
        }
        if field(1) != Some(subject) {
            return Err(refused(Refusal::GrantForAnotherUser));
        }
        if field(2) != Some("true") {
            let held = db.run(
                "select exists (select 1 from passkey_credentials where subject = $1)::text",
                &[Some(subject)],
            )?;
            if held.rows.first().and_then(|r| r[0].as_deref()) == Some("true") {
                return Err(refused(Refusal::AlreadyEnrolled));
            }
        }
        Ok(())
    }

    fn audit_enrollment(
        &self,
        subject: &str,
        out: &Result<String, PasskeyError>,
    ) -> Result<(), AuditError> {
        let (result, note) = match out {
            Ok(id) => (AuditResult::Allowed, Some(format!("credential {id}"))),
            Err(e) => (AuditResult::Denied, Some(describe(e))),
        };
        self.audit_entry("passkey.enroll", subject, result, note)
    }

    /// Start a first enrollment for `subject` with the grant an operator issued. The grant is checked, not used.
    /// Returns the `PublicKeyCredentialCreationOptions` JSON. A refusal is audited.
    pub fn begin_enrollment(
        &self,
        subject: &str,
        grant: Option<&str>,
    ) -> Result<String, PasskeyError> {
        let out = parse_grant(grant).and_then(|g| {
            let mut db = self.pool.get(self.wait)?;
            self.check_grant(&mut *db, &g, subject, (self.clock)(), false)
        });
        if let Err(e) = out {
            let refusal: Result<String, PasskeyError> = Err(e);
            // A refused start is audited best effort: nothing was granted, so a lost audit row refuses nothing more.
            let _ = self.audit_enrollment(subject, &refusal);
            return refusal;
        }
        self.begin_registration(subject)
    }

    /// Finish a first enrollment. The grant is checked and used in the same transaction that stores the
    /// credential, so it enrolls one passkey, once, for its subject. Returns the new credential id. Every
    /// outcome is audited.
    pub fn finish_enrollment(
        &self,
        subject: &str,
        grant: Option<&str>,
        response: &[u8],
    ) -> Result<String, PasskeyError> {
        let out = self.enroll(subject, grant, response);
        let audited = self.audit_enrollment(subject, &out);
        match (out, audited) {
            (Ok(id), Ok(())) => Ok(id),
            (Ok(_), Err(e)) => Err(PasskeyError::AuditUnavailable(e)),
            (Err(e), _) => Err(e),
        }
    }

    fn enroll(
        &self,
        subject: &str,
        grant: Option<&str>,
        response: &[u8],
    ) -> Result<String, PasskeyError> {
        let grant = parse_grant(grant)?;
        if response.len() > MAX_RESPONSE_BYTES {
            return Err(refused(Refusal::Malformed));
        }
        let registration: Registration =
            serde_json::from_slice(response).map_err(|_| refused(Refusal::Malformed))?;
        let challenge = registration
            .challenge()
            .map_err(|_| refused(Refusal::Malformed))?;
        let now = (self.clock)();
        let used_at = now.to_string();
        let mut db = self.pool.get(self.wait)?;
        db.transaction(|tx| {
            self.check_grant(tx, &grant, subject, now, true)?;
            // One enrollment per subject at a time, so two grants cannot both pass the existing-passkey check.
            tx.query(
                "select 1 from passkey_users where subject = $1 for update",
                &[Some(subject)],
            )?;
            let ceremony = self.take_ceremony(tx, challenge.0, "register", subject)?;
            let id = self.store_credential(tx, subject, &registration, &ceremony.state)?;
            let used = tx.query(
                "update passkey_enrollment_grants set used_at = $2::bigint where grant_id = $1 and used_at is null",
                &[Some(&grant.id), Some(&used_at)],
            )?;
            if used.affected() != Some(1) {
                return Err(refused(Refusal::GrantUsed));
            }
            Ok(id)
        })
    }

    /// Remove grants that expired before `now`. An expired grant can never enroll, so nothing is lost.
    pub fn purge_expired_grants(&self, now: u64) -> Result<usize, PgError> {
        let n = now.to_string();
        Ok(self
            .pool
            .get(self.wait)?
            .query(
                "delete from passkey_enrollment_grants where expires_at < $1::bigint",
                &[Some(&n)],
            )?
            .affected()
            .unwrap_or(0) as usize)
    }

    /// Remove ceremonies that expired before `now`. They can no longer finish, so nothing is lost.
    pub fn purge_expired(&self, now: u64) -> Result<usize, PgError> {
        let n = now.to_string();
        Ok(self
            .pool
            .get(self.wait)?
            .query(
                "delete from passkey_ceremonies where expires_at < $1::bigint",
                &[Some(&n)],
            )?
            .affected()
            .unwrap_or(0) as usize)
    }
}

/// One line for the audit justification and the log. Never sent to a client.
/// The audit resource of an administrator's removal: the subject, then the credential ids (`*` for all of them).
pub(crate) fn admin_resource(subject: &str, credentials: &str) -> String {
    format!("{subject}/{credentials}")
}

fn describe(e: &PasskeyError) -> String {
    match e {
        PasskeyError::Refused(r) => format!("refused: {r:?}"),
        PasskeyError::RateLimited(_) => "rate limited".into(),
        PasskeyError::Config(m) => format!("configuration: {m}"),
        PasskeyError::AuditUnavailable(_) => "audit unavailable".into(),
        PasskeyError::Store(_) => "store unavailable".into(),
        PasskeyError::Internal(m) => format!("internal: {m}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn challenge_keys_are_fixed_width_hex() {
        assert_eq!(challenge_key(0), "0".repeat(32));
        assert_eq!(challenge_key(u128::MAX), "f".repeat(32));
    }
}
