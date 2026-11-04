//! Passkeys: WebAuthn registration and assertion. Blueprint: AUTH-D-001, AUTH-C-001, IMPL-AUTH-RS-002.
//!
//! The protocol is bought (`docs/decisions.md`, 2026-11-04). `webauthn_rp` parses the attestation object and
//! the client data and checks the relying-party id hash, the user-present and user-verified flags, the origin,
//! the challenge, the ES256 signature over the authenticator data and the client data hash, and the signature
//! counter. This module writes no CBOR, COSE, attestation, or signature code. It keeps only the glue that the
//! buy-versus-build procedure leaves to Melt (step 2):
//!
//! - The relying-party id and the one allowed origin come from the deploy configuration ([`PasskeyConfig`]).
//!   Nothing here reads the request `Host` header.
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
//! Counter policy: a stored counter above zero must be exceeded. A counter of zero reported again is
//! accepted, because synced passkeys always send zero (`SignatureCounterEnforcement::Fail`).
//!
//! Who may start a registration is the caller's decision: a signed-in session adding a passkey, or an
//! enrollment step the app trusts. A successful assertion returns the subject, and the caller issues the
//! session cookie through [`crate::session::Sessions::issue`], the same path every login takes.

use crate::ratelimit::{Decision, LoginGuard};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use melt_core::{ActorKind, AuditEntry, AuditResult};
use melt_data::audit::{AuditError, AuditLog};
use melt_pg::{PgError, Pool};
use std::fmt;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, Instant};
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

/// Layer-two DDL for passkeys. Include it in the application's master seed.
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
];

pub fn apply(admin: &mut melt_pg::Connection) -> Result<(), PgError> {
    for sql in PASSKEY_DDL {
        admin.batch_execute(sql)?;
    }
    Ok(())
}

/// Longest a registration or assertion challenge lives.
pub const MAX_CEREMONY_SECS: u64 = 300;
/// Largest accepted response body, before any parsing.
pub const MAX_RESPONSE_BYTES: usize = 16 * 1024;

/// Deploy configuration. Both values are fixed for a deployment and never taken from a request.
#[derive(Debug, Clone)]
pub struct PasskeyConfig {
    /// The relying-party id, a registrable domain such as `example.com`.
    pub rp_id: String,
    /// The one origin the browser UI is served from, such as `https://app.example.com`.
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
    /// The subject has no passkey, so no assertion can start.
    NoCredentials,
    /// Another assertion with this credential won the counter write.
    CounterRace,
    /// The bought verifier refused the response. The text is its error, for the log and the audit row.
    Ceremony(String),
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

/// A stored credential, as read for one assertion.
struct StoredCredential {
    subject: String,
    public_key: Vec<u8>,
    dynamic_state: [u8; 7],
    sign_count: i64,
}

/// Passkey registration and assertion against Postgres.
pub struct Passkeys {
    pool: Pool,
    audit: Arc<AuditLog>,
    guard: LoginGuard,
    rp_id: RpId,
    origin: String,
    ceremony_secs: u64,
    clock: Clock,
    wait: Duration,
}

impl Passkeys {
    /// `pool` connects as the app role to the app database. `audit` writes to the audit database.
    pub fn new(
        pool: Pool,
        audit: Arc<AuditLog>,
        guard: LoginGuard,
        config: &PasskeyConfig,
    ) -> Result<Passkeys, PasskeyError> {
        let domain = AsciiDomain::try_from(config.rp_id.clone())
            .map_err(|_| PasskeyError::Config("the relying-party id is not a domain"))?;
        let origin = config.origin.trim_end_matches('/');
        let host = origin
            .strip_prefix("https://")
            .ok_or(PasskeyError::Config("the origin must be https://"))?;
        let host = host.split(':').next().unwrap_or("");
        if host.is_empty() || host.contains('/') {
            return Err(PasskeyError::Config(
                "the origin must be scheme and host only",
            ));
        }
        // The relying-party id must be the origin's host or a registrable suffix of it.
        if host != config.rp_id && !host.ends_with(&format!(".{}", config.rp_id)) {
            return Err(PasskeyError::Config(
                "the relying-party id must be the origin's host or a parent domain of it",
            ));
        }
        Ok(Passkeys {
            pool,
            audit,
            guard,
            rp_id: RpId::Domain(domain),
            origin: origin.to_string(),
            ceremony_secs: MAX_CEREMONY_SECS,
            clock: Arc::new(system_clock),
            wait: Duration::from_secs(5),
        })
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
    ) -> Result<(), PasskeyError> {
        let expires_at = (self.clock)()
            .saturating_add(self.ceremony_secs)
            .to_string();
        self.pool.get(self.wait)?.query(
            "insert into passkey_ceremonies (challenge, kind, subject, state, expires_at) values ($1, $2, $3, $4, $5::bigint)",
            &[Some(&challenge_key(challenge)), Some(kind), Some(subject), Some(&b64(state)), Some(&expires_at)],
        )?;
        Ok(())
    }

    /// Take a ceremony: read and delete its row in one statement, so it works once. Then check that it
    /// belongs to `subject` and has not expired.
    fn take_ceremony(
        &self,
        challenge: u128,
        kind: &str,
        subject: &str,
    ) -> Result<Vec<u8>, PasskeyError> {
        let r = self.pool.get(self.wait)?.query(
            "delete from passkey_ceremonies where challenge = $1 and kind = $2 returning subject, state, expires_at::text",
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
        unb64(field(1)).ok_or(refused(Refusal::UnknownChallenge))
    }

    /// Start registering a passkey for `subject`. Returns the `PublicKeyCredentialCreationOptions` JSON to
    /// hand to `navigator.credentials.create`.
    pub fn begin_registration(&self, subject: &str) -> Result<String, PasskeyError> {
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
        self.store_ceremony(server.sent_challenge().0, "register", subject, &state)?;
        Ok(json)
    }

    /// Finish a registration with the browser's `RegistrationResponseJSON`. Returns the new credential id,
    /// base64url. Every outcome is audited.
    pub fn finish_registration(
        &self,
        subject: &str,
        response: &[u8],
    ) -> Result<String, PasskeyError> {
        let out = self.register(subject, response);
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

    fn register(&self, subject: &str, response: &[u8]) -> Result<String, PasskeyError> {
        if response.len() > MAX_RESPONSE_BYTES {
            return Err(refused(Refusal::Malformed));
        }
        let registration: Registration =
            serde_json::from_slice(response).map_err(|_| refused(Refusal::Malformed))?;
        let challenge = registration
            .challenge()
            .map_err(|_| refused(Refusal::Malformed))?;
        let state = self.take_ceremony(challenge.0, "register", subject)?;
        let server = RegistrationServerState::<16>::decode(state.as_slice())
            .map_err(|e| PasskeyError::Internal(format!("{e:?}")))?;
        let allowed = [self.origin.as_str()];
        let options = RegistrationVerificationOptions::<&str, &str> {
            allowed_origins: &allowed,
            ..RegistrationVerificationOptions::default()
        };
        let credential = server
            .verify(&self.rp_id, &registration, &options)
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
        let r = self.pool.get(self.wait)?.query(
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
    pub fn begin_assertion(&self, subject: &str, ip: &str) -> Result<String, PasskeyError> {
        if let Decision::Denied { retry_after } = self.guard.check(ip, subject, Instant::now()) {
            return Err(PasskeyError::RateLimited(retry_after));
        }
        let mut allowed = AllowedCredentials::new();
        for d in self.descriptors(subject)? {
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
        self.store_ceremony(server.sent_challenge().0, "assert", subject, &state)?;
        Ok(json)
    }

    /// Finish an assertion with the browser's `AuthenticationResponseJSON`. On success returns the verified
    /// subject; the caller then issues the session. Rate limited, and audited on every outcome.
    pub fn finish_assertion(
        &self,
        subject: &str,
        ip: &str,
        response: &[u8],
    ) -> Result<String, PasskeyError> {
        if let Decision::Denied { retry_after } = self.guard.check(ip, subject, Instant::now()) {
            let _ = self.audit_entry(
                "passkey.assert",
                subject,
                AuditResult::Denied,
                Some(format!("rate limited, from {ip}")),
            );
            return Err(PasskeyError::RateLimited(retry_after));
        }
        let out = self.assert(subject, response);
        match &out {
            Ok(()) => self.guard.record_success(ip, subject),
            Err(PasskeyError::Refused(_)) => self.guard.record_failure(ip, subject, Instant::now()),
            Err(_) => {}
        }
        let (result, note) = match &out {
            Ok(()) => (AuditResult::Allowed, format!("from {ip}")),
            Err(e) => (AuditResult::Denied, format!("{}, from {ip}", describe(e))),
        };
        let audited = self.audit_entry("passkey.assert", subject, result, Some(note));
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

    fn assert(&self, subject: &str, response: &[u8]) -> Result<(), PasskeyError> {
        if response.len() > MAX_RESPONSE_BYTES {
            return Err(refused(Refusal::Malformed));
        }
        let authentication: NonDiscoverableAuthentication16 =
            serde_json::from_slice(response).map_err(|_| refused(Refusal::Malformed))?;
        let challenge = authentication
            .challenge()
            .map_err(|_| refused(Refusal::Malformed))?;
        let state = self.take_ceremony(challenge.0, "assert", subject)?;
        let server = NonDiscoverableAuthenticationServerState::decode(state.as_slice())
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
