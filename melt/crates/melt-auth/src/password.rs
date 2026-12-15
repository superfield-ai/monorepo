//! Passwords, the primary credential. Blueprint: AUTH-P-001 (as amended 7 November 2026), AUTH-D-010,
//! IMPL-AUTH-RS-033, AUTH-C-014.
//!
//! Owner decision, 7 November 2026, verbatim: "Yes, replace passkeys-first: passwords become the primary credential
//! for every Melt app, and passkeys become optional." The flow (`docs/decisions.md`, 2026-11-07):
//!
//! - At startup the system has one administrator. [`Passwords::bootstrap_admin`] creates it once, with the Argon2id
//!   PHC string CCSD derives from the first password the operator stored there (ccsd ADR 0012, "The administrator's
//!   hash release"). The plaintext never leaves CCSD, so it never reaches this process, a file, an argument, or an
//!   environment variable: the call takes a [`CcsdClient`] and nothing else that could carry it. A PHC string that
//!   is not Argon2id at or above the cost floor is refused by name. The socket release of the plaintext, the
//!   Tier 0 weak path (ccsd ADR 0008), is not used here (`docs/decisions.md`, 2026-11-07, the
//!   first administrator's hash release).
//! - The administrator creates each subject with a one-time password ([`Passwords::create_user`], or
//!   [`Passwords::create_user_in`] on the app's own transaction). Nothing else creates a subject: there is no self
//!   sign-up. An administrator makes another subject an administrator with [`Passwords::grant_admin`] and takes it
//!   back with [`Passwords::revoke_admin`], which refuses to demote the last administrator who can act
//!   ([`Refusal::LastAdmin`]). An app checks [`Passwords::refuse_if_last_admin`] before it disables an account.
//! - A deploy seed job, with no session, creates a non-administrator subject from a CCSD hash release with
//!   [`Passwords::create_user_from_released_hash_in`], as [`Passwords::bootstrap_admin`] does for the first
//!   administrator: it never receives the password, it checks [`released_hash_admissible`], and an existing credential
//!   is kept (`docs/decisions.md`, 2026-12-15, seeded people from a hash release).
//! - Every created password, the administrator's first one included, is flagged must-rotate. Signing in with it
//!   ([`Passwords::sign_in`]) issues a restricted session ([`Sessions::issue_restricted`]) that every ordinary route
//!   refuses. It can only rotate the password ([`Passwords::rotate`]) and register a passkey on its own subject
//!   ([`crate::passkey::Passkeys::begin_own_registration`]). Rotation ends the restricted session and issues a full one.
//! - Every sign-in path honors must-rotate, not only the password one (`docs/decisions.md`, 2026-11-07, passkey
//!   sign-in honors must-rotate). Passkey sign-in goes through [`Passwords::passkey_sign_in`], which verifies the
//!   assertion and then issues a restricted session while the subject's password is still must-rotate, so a passkey
//!   registered in the restricted session cannot skip the rotation. [`Passwords::must_rotate`] answers the same
//!   question for any other sign-in path an app adds.
//!
//! Storage. Hashing is bought (`docs/deps.md`, `argon2`, steps 4 and 5 of "Buy versus build"): Argon2id, at no less
//! than the OWASP minimum ([`KdfParams::FLOOR`]), a random 16-byte salt per user, kept as the PHC string in
//! `password_credentials.phc`. Verification goes through the crate's `verify_password`, whose compare is constant
//! time. A stored hash below the floor never verifies. An unknown subject is checked against a dummy hash of the same
//! cost, so it takes as long as a wrong password.
//!
//! The plaintext is taken only inside [`Redacted`], whose `Debug` and `Display` never show it. It is never stored,
//! never written to an audit row, and never put in an error: every error's text is fixed or names a rule, a subject,
//! or an address.
//!
//! Every call's `ip` is the client address, `melt_http::Ctx::client` over melt-http (see [`LoginGuard`]).
//!
//! Every sign-in path is rate limited by the [`LoginGuard`] (share one `Arc` with [`crate::passkey::Passkeys`]) and
//! issues through [`Sessions`], so the app's pre-issue hook ([`Sessions::with_pre_issue`]) runs on all of them.
//! Every outcome writes an audit row. A success that cannot be audited is refused.

use crate::passkey::{PasskeyError, Passkeys};
use crate::ratelimit::{Decision, LoginGuard};
use crate::recovery::KdfParams;
use crate::session::{is_restricted, Session, SessionError, Sessions};
use crate::token::{Claims, TokenKind};
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use melt_core::{ActorKind, AuditEntry, AuditResult, Redacted};
use melt_cred::ccsd::{CcsdClient, CcsdError};
use melt_data::audit::{AuditError, AuditLog};
use melt_pg::{Connection, PgError, Pool, Transaction};
use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Layer-two DDL for passwords. Name it in the master seed: `"include": ["melt-auth/password"]` (`melt migrate`).
pub const PASSWORD_DDL: &[&str] = &[
    // `phc` is the Argon2id PHC string: algorithm, cost, the per-user salt, and the hash. Never the password.
    // `bootstrap` marks the one administrator `bootstrap_admin` created; the partial index allows only one.
    "CREATE TABLE IF NOT EXISTS password_credentials (
        subject      TEXT PRIMARY KEY,
        phc          TEXT NOT NULL CHECK (phc LIKE '$argon2id$%'),
        must_rotate  BOOLEAN NOT NULL,
        admin        BOOLEAN NOT NULL,
        bootstrap    BOOLEAN NOT NULL DEFAULT FALSE,
        created_by   TEXT NOT NULL,
        created_at   BIGINT NOT NULL,
        rotated_at   BIGINT
    )",
    "CREATE UNIQUE INDEX IF NOT EXISTS password_credentials_one_bootstrap
        ON password_credentials (bootstrap) WHERE bootstrap",
];

pub fn apply(admin: &mut Connection) -> Result<(), PgError> {
    for sql in PASSWORD_DDL {
        admin.batch_execute(sql)?;
    }
    Ok(())
}

/// The lowest minimum length a policy may set. NIST SP 800-63B's absolute minimum.
pub const MIN_LENGTH_FLOOR: usize = 8;
/// The default minimum length. NIST SP 800-63B rev. 4 asks for 15 when the password is the only factor, as here.
pub const DEFAULT_MIN_LENGTH: usize = 15;
/// The highest maximum length a policy may set. It bounds the work one request can ask of the hash.
pub const MAX_LENGTH_CEILING: usize = 1024;
/// The default maximum length, in characters.
pub const DEFAULT_MAX_LENGTH: usize = 256;
/// Longest subject accepted, in bytes.
pub const MAX_SUBJECT_LEN: usize = 256;

/// Password rules. Configuration: an app sets them once and [`Passwords::new`] checks them.
#[derive(Clone)]
pub struct PasswordPolicy {
    /// Fewest characters (Unicode scalar values). At least [`MIN_LENGTH_FLOOR`].
    pub min_length: usize,
    /// Most characters. At most [`MAX_LENGTH_CEILING`].
    pub max_length: usize,
    /// Known-breached passwords, lowercase. A password whose lowercase form is in the set is refused. `None` turns
    /// the check off. The app supplies the list.
    pub breached: Option<Arc<HashSet<String>>>,
    /// Argon2id cost for new hashes. At least [`KdfParams::FLOOR`].
    pub cost: KdfParams,
}

impl Default for PasswordPolicy {
    fn default() -> Self {
        PasswordPolicy {
            min_length: DEFAULT_MIN_LENGTH,
            max_length: DEFAULT_MAX_LENGTH,
            breached: None,
            cost: KdfParams::DEFAULT,
        }
    }
}

impl fmt::Debug for PasswordPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PasswordPolicy")
            .field("min_length", &self.min_length)
            .field("max_length", &self.max_length)
            .field("breached", &self.breached.as_ref().map(|b| b.len()))
            .field("cost", &self.cost)
            .finish()
    }
}

fn cost_ok(memory_kib: u32, passes: u32, lanes: u32) -> bool {
    memory_kib >= KdfParams::FLOOR.memory_kib
        && passes >= KdfParams::FLOOR.passes
        && lanes >= 1
        && memory_kib <= 1 << 21
        && passes <= 16
        && lanes <= 16
}

impl PasswordPolicy {
    /// Refuse a policy below the floors.
    pub fn validate(&self) -> Result<(), PasswordError> {
        if self.min_length < MIN_LENGTH_FLOOR {
            return Err(PasswordError::Config(
                "the minimum password length is below 8",
            ));
        }
        if self.max_length > MAX_LENGTH_CEILING || self.max_length < self.min_length {
            return Err(PasswordError::Config(
                "the maximum password length must be at least the minimum and at most 1024",
            ));
        }
        if !cost_ok(self.cost.memory_kib, self.cost.passes, self.cost.lanes) {
            return Err(PasswordError::Config(
                "the Argon2id cost is below the OWASP minimum or out of range",
            ));
        }
        Ok(())
    }

    /// Check a new password for `subject` against the rules.
    pub fn check(&self, subject: &str, password: &str) -> Result<(), Weakness> {
        let length = password.chars().count();
        if length < self.min_length {
            return Err(Weakness::TooShort {
                min: self.min_length,
            });
        }
        if length > self.max_length {
            return Err(Weakness::TooLong {
                max: self.max_length,
            });
        }
        let lower = password.to_lowercase();
        if lower == subject.to_lowercase() {
            return Err(Weakness::SameAsSubject);
        }
        if let Some(list) = &self.breached {
            if list.contains(&lower) {
                return Err(Weakness::Breached);
            }
        }
        Ok(())
    }
}

/// Why a new password breaks the rules. The text names the rule, never the password.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Weakness {
    TooShort {
        min: usize,
    },
    TooLong {
        max: usize,
    },
    /// The password is on the configured breach list.
    Breached,
    /// The password is the subject's own name.
    SameAsSubject,
    /// The new password is the current one.
    Unchanged,
}

impl fmt::Display for Weakness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Weakness::TooShort { min } => {
                write!(f, "the password must have at least {min} characters")
            }
            Weakness::TooLong { max } => {
                write!(f, "the password must have at most {max} characters")
            }
            Weakness::Breached => f.write_str("the password is on a list of breached passwords"),
            Weakness::SameAsSubject => f.write_str("the password must not be the account name"),
            Weakness::Unchanged => f.write_str("the new password must differ from the current one"),
        }
    }
}

/// Why a password action was refused. The server logs and audits it. A client sees only "unauthorized".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// No password credential for this subject.
    UnknownSubject,
    /// The password does not match.
    WrongPassword,
    /// The actor is not a signed-in administrator with a full session and a rotated password.
    NotAdmin,
    /// The subject exists already.
    SubjectExists,
    /// The subject name is empty, too long, or holds control characters or edge spaces.
    BadSubject,
    /// The claims are not a user session's.
    NotAUserSession,
    /// Another rotation of this password won.
    RotationRace,
    /// The subject is the last administrator who has rotated, so it may not be demoted or disabled.
    LastAdmin,
}

#[derive(Debug)]
pub enum PasswordError {
    /// Callers answer 401 and never say why.
    Refused(Refusal),
    RateLimited(Duration),
    /// A new password breaks the rules. Safe to show the person setting it.
    Weak(Weakness),
    /// The session could not be issued; [`SessionError::Refused`] is the app's pre-issue hook refusing.
    Session(SessionError),
    /// The passkey assertion of [`Passwords::passkey_sign_in`] failed. Its text is the passkey error's, which is
    /// safe for a client.
    Passkey(PasskeyError),
    /// The password was rotated, and the old session could not be revoked.
    Revoke(crate::authenticator::AuthError),
    /// The configuration is invalid.
    Config(&'static str),
    /// CCSD did not release the first administrator's password. Its text never holds a secret.
    Ccsd(CcsdError),
    /// The audit entry for a success could not be written, so nothing was granted.
    AuditUnavailable(AuditError),
    /// The store could not be reached. Nothing was granted.
    Store(PgError),
    Internal(&'static str),
}

impl fmt::Display for PasswordError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // What a client may see. The variant, not this text, tells the server how to log it.
        match self {
            PasswordError::Refused(_) => f.write_str("unauthorized"),
            PasswordError::RateLimited(d) => {
                write!(f, "too many attempts, retry in {} s", d.as_secs() + 1)
            }
            PasswordError::Weak(w) => write!(f, "{w}"),
            PasswordError::Session(SessionError::Refused) => f.write_str("sign-in refused"),
            PasswordError::Passkey(e) => write!(f, "{e}"),
            PasswordError::Config(m) => write!(f, "password configuration: {m}"),
            PasswordError::Session(_)
            | PasswordError::Revoke(_)
            | PasswordError::Ccsd(_)
            | PasswordError::AuditUnavailable(_)
            | PasswordError::Store(_)
            | PasswordError::Internal(_) => f.write_str("authentication unavailable"),
        }
    }
}

impl std::error::Error for PasswordError {}

impl From<PgError> for PasswordError {
    fn from(e: PgError) -> Self {
        PasswordError::Store(e)
    }
}

/// One line for the audit justification and the log. Never sent to a client, and never holds a password.
fn describe(e: &PasswordError) -> String {
    match e {
        PasswordError::Refused(r) => format!("refused: {r:?}"),
        PasswordError::RateLimited(_) => "rate limited".into(),
        PasswordError::Weak(w) => format!("weak: {w:?}"),
        PasswordError::Session(SessionError::Refused) => "pre-issue check refused".into(),
        PasswordError::Session(_) => "session not issued".into(),
        PasswordError::Passkey(e) => format!("passkey: {e}"),
        PasswordError::Revoke(_) => "old session not revoked".into(),
        PasswordError::Config(m) => format!("configuration: {m}"),
        PasswordError::Ccsd(e) => format!("ccsd: {e}"),
        PasswordError::AuditUnavailable(_) => "audit unavailable".into(),
        PasswordError::Store(_) => "store unavailable".into(),
        PasswordError::Internal(m) => format!("internal: {m}"),
    }
}

fn refused(r: Refusal) -> PasswordError {
    PasswordError::Refused(r)
}

type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

fn system_clock() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn valid_subject(subject: &str) -> bool {
    !subject.is_empty()
        && subject.len() <= MAX_SUBJECT_LEN
        && subject.trim() == subject
        && !subject.chars().any(char::is_control)
}

/// A random one-time password for an administrator to hand out: 144 random bits, 24 base64url characters.
pub fn generate_one_time() -> Result<Redacted<String>, PasswordError> {
    let mut raw = zeroize::Zeroizing::new([0u8; 18]);
    getrandom::fill(&mut raw[..]).map_err(|_| PasswordError::Internal("no randomness"))?;
    Ok(Redacted::new(URL_SAFE_NO_PAD.encode(&raw[..])))
}

/// Whether `phc` is a well-formed Argon2id hash at or above the cost floor, and `password` matches it. The compare
/// is the bought crate's, in constant time.
fn verify(phc: &str, password: &[u8]) -> bool {
    let Ok(parsed) = PasswordHash::new(phc) else {
        return false;
    };
    if parsed.algorithm != argon2::ARGON2ID_IDENT {
        return false;
    }
    let Ok(params) = Params::try_from(&parsed) else {
        return false;
    };
    if !cost_ok(params.m_cost(), params.t_cost(), params.p_cost()) {
        return false;
    }
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .verify_password(password, &parsed)
        .is_ok()
}

fn hash(cost: KdfParams, password: &[u8]) -> Result<String, PasswordError> {
    let mut salt = [0u8; 16];
    getrandom::fill(&mut salt).map_err(|_| PasswordError::Internal("no randomness"))?;
    let salt =
        SaltString::encode_b64(&salt).map_err(|_| PasswordError::Internal("salt encoding"))?;
    let params = Params::new(cost.memory_kib, cost.passes, cost.lanes, None)
        .map_err(|_| PasswordError::Config("the Argon2id cost is out of range"))?;
    let out = Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password(password, &salt)
        .map_err(|_| PasswordError::Internal("hashing failed"))?;
    Ok(out.to_string())
}

/// A stored credential.
struct Stored {
    phc: String,
    must_rotate: bool,
    admin: bool,
}

/// Why [`Passwords::bootstrap_admin`] refuses a PHC string CCSD released. It names the rule, never the string.
pub const RELEASED_HASH_REFUSED: &str =
    "the administrator hash from CCSD is not an Argon2id PHC string at or above the cost floor";

/// Why [`Passwords::create_user_from_released_hash_in`] refuses a PHC string CCSD released. It names the rule, never
/// the string.
pub const RELEASED_SEED_HASH_REFUSED: &str =
    "the seeded person's hash from CCSD is not an Argon2id PHC string at or above the cost floor";

/// Why [`Passwords::create_user_from_released_hash_in`] refuses its system actor: empty, too long, padded, or holding a
/// control character, the rules a subject follows.
pub const SEED_ACTOR_REFUSED: &str = "the seed's system actor is empty or malformed";

/// What [`Passwords::create_user_from_released_hash_in`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seeded {
    /// The subject was created, not an administrator, with a must-rotate credential: the Argon2id hash CCSD released.
    Created,
    /// The subject has a credential already. CCSD was not asked, and nothing changed.
    AlreadyExists,
}

/// Whether `phc`, as CCSD released it, is one [`Passwords::bootstrap_admin`] or
/// [`Passwords::create_user_from_released_hash_in`] may store: a well-formed Argon2id version
/// 19 PHC string with a salt and a hash, at or above the cost floor ([`KdfParams::FLOOR`]). A stored hash below the
/// floor would never verify, so it is refused before it is stored.
pub fn released_hash_admissible(phc: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(phc) else {
        return false;
    };
    if parsed.algorithm != argon2::ARGON2ID_IDENT
        || parsed.version != Some(Version::V0x13 as u32)
        || parsed.salt.is_none()
        || parsed.hash.is_none_or(|h| h.len() < 16)
    {
        return false;
    }
    let Ok(params) = Params::try_from(&parsed) else {
        return false;
    };
    cost_ok(params.m_cost(), params.t_cost(), params.p_cost())
}

/// What [`Passwords::bootstrap_admin`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bootstrap {
    /// The first administrator was created, with a must-rotate credential: the Argon2id hash CCSD released.
    Created,
    /// A bootstrap administrator exists already. CCSD was not asked.
    AlreadyDone,
}

/// A successful sign-in, by password ([`Passwords::sign_in`]) or passkey ([`Passwords::passkey_sign_in`]).
#[derive(Debug)]
pub struct SignedIn {
    /// The session to set as the cookie with [`Sessions::set_cookie_header`], as passkey sign-in does.
    pub session: Session,
    /// The password must be rotated: the session is restricted to rotation and passkey registration.
    pub restricted: bool,
}

/// Proof that a signed-in subject typed its current password again, in one session, at a known time. Only
/// [`Passwords::step_up`] makes one, and it is never serialized, so it lives only for the request that checked the
/// password. [`crate::passkey::Passkeys::begin_own_registration`] and [`crate::passkey::Passkeys::remove`] take it
/// and accept it only for the same subject and session, within the passkey step-up window
/// ([`crate::passkey::STEP_UP_WINDOW_SECS`] by default).
#[derive(Debug, Clone)]
pub struct StepUp {
    subject: String,
    session: String,
    verified_at: u64,
}

impl StepUp {
    /// Only melt-auth makes one: [`Passwords::step_up`] and [`crate::passkey::Passkeys::finish_step_up`].
    pub(crate) fn new(subject: String, session: String, verified_at: u64) -> Self {
        Self {
            subject,
            session,
            verified_at,
        }
    }

    /// The subject whose password was checked.
    pub fn subject(&self) -> &str {
        &self.subject
    }

    /// When the password was checked, in seconds since the Unix epoch, by the [`Passwords`] clock.
    pub fn verified_at(&self) -> u64 {
        self.verified_at
    }

    /// The session (`jti`) the password was typed in.
    pub(crate) fn session(&self) -> &str {
        &self.session
    }
}

/// Issue the session a verified `subject` gets: restricted while its password is must-rotate, else full with
/// `scopes`. Every sign-in path in this module issues through here.
fn issue_for(
    sessions: &Sessions,
    subject: &str,
    must_rotate: bool,
    scopes: &[&str],
) -> Result<SignedIn, PasswordError> {
    let issued = if must_rotate {
        sessions.issue_restricted(subject)
    } else {
        sessions.issue(subject, scopes)
    };
    issued
        .map(|session| SignedIn {
            session,
            restricted: must_rotate,
        })
        .map_err(PasswordError::Session)
}

/// The audit note of a created subject.
const CREATED_NOTE: &str = "one-time password, must rotate";

/// Insert `subject`'s must-rotate, non-administrator credential on `tx`. A subject that exists is refused, and `tx`
/// stays usable.
fn insert_credential(
    tx: &mut Transaction<'_>,
    admin: &Claims,
    subject: &str,
    phc: &str,
    now: &str,
) -> Result<(), PasswordError> {
    let r = tx.query(
        "insert into password_credentials (subject, phc, must_rotate, admin, created_by, created_at) \
         values ($1, $2, true, false, $3, $4::bigint) on conflict (subject) do nothing",
        &[Some(subject), Some(phc), Some(&admin.sub), Some(now)],
    )?;
    if r.affected() != Some(1) {
        return Err(refused(Refusal::SubjectExists));
    }
    Ok(())
}

/// The last-administrator check on the caller's own transaction `tx` on the app database, with no audit log, no audit
/// pool, no KMS and no master key. It is for a caller that holds only the app role's settings, such as an operator
/// command that disables an account in the app's own table and stages its audit entry with
/// [`melt_data::audit::AuditStager`]. An app that holds a [`Passwords`] may call [`Passwords::refuse_if_last_admin`],
/// which runs this same check with no disabled subjects on a transaction of its own.
///
/// It refuses ([`Refusal::LastAdmin`]) when `subject` is an administrator who has rotated and no other able one is
/// left. A subject that is not an administrator, or has not rotated, passes. It writes nothing and audits nothing.
///
/// It first locks every administrator row (`for update`) until `tx` ends, the same lock [`Passwords::revoke_admin`]
/// takes. Then it calls `disabled` on `tx`, and the caller returns the subjects it holds disabled in its own table.
/// Those do not count as able, since melt-auth reads only `password_credentials` and the app holds the enabled flag.
/// The caller must disable `subject` on the same `tx`, after this call and before it commits: the lock then makes a
/// second disable wait for the first to commit, and its `disabled` read sees it. So of two rotated administrators, the
/// second is refused, one at a time or at once. A caller with no disabled flag passes `|_| Ok(Vec::new())`.
pub fn refuse_if_last_admin_in(
    tx: &mut Transaction<'_>,
    subject: &str,
    disabled: impl FnOnce(&mut Transaction<'_>) -> Result<Vec<String>, PasswordError>,
) -> Result<(), PasswordError> {
    let r = tx.query(
        "select subject, must_rotate::text from password_credentials where admin order by subject for update",
        &[],
    )?;
    let disabled = disabled(tx)?;
    let able: Vec<&str> = r
        .rows
        .iter()
        .filter(|row| row.get(1).and_then(|v| v.as_deref()) == Some("false"))
        .filter_map(|row| row.first().and_then(|v| v.as_deref()))
        .filter(|s| !disabled.iter().any(|d| d == s))
        .collect();
    if able.contains(&subject) && able.len() == 1 {
        return Err(refused(Refusal::LastAdmin));
    }
    Ok(())
}

/// [`refuse_if_last_admin_in`] with no disabled subjects: the check [`Passwords::refuse_if_last_admin`] and
/// [`Passwords::revoke_admin`] run.
fn last_admin_check(tx: &mut Transaction<'_>, subject: &str) -> Result<(), PasswordError> {
    refuse_if_last_admin_in(tx, subject, |_| Ok(Vec::new()))
}

/// Password credentials against Postgres.
pub struct Passwords {
    pool: Pool,
    audit: Arc<AuditLog>,
    guard: Arc<LoginGuard>,
    policy: PasswordPolicy,
    dummy: String,
    clock: Clock,
    wait: Duration,
}

impl Passwords {
    /// `pool` connects as the app role to the app database. `audit` writes to the audit database. `guard` is the
    /// login guard, best the same `Arc` the passkey path uses. `policy` is checked here.
    pub fn new(
        pool: Pool,
        audit: Arc<AuditLog>,
        guard: impl Into<Arc<LoginGuard>>,
        policy: PasswordPolicy,
    ) -> Result<Passwords, PasswordError> {
        policy.validate()?;
        let mut filler = zeroize::Zeroizing::new([0u8; 32]);
        getrandom::fill(&mut filler[..]).map_err(|_| PasswordError::Internal("no randomness"))?;
        let dummy = hash(policy.cost, &filler[..])?;
        Ok(Passwords {
            pool,
            audit,
            guard: guard.into(),
            policy,
            dummy,
            clock: Arc::new(system_clock),
            wait: Duration::from_secs(5),
        })
    }

    /// Replace the clock, in seconds since the Unix epoch. For tests.
    pub fn with_clock(mut self, clock: impl Fn() -> u64 + Send + Sync + 'static) -> Passwords {
        self.clock = Arc::new(clock);
        self
    }

    pub fn policy(&self) -> &PasswordPolicy {
        &self.policy
    }

    fn entry(
        &self,
        action: &str,
        actor: &str,
        subject: &str,
        result: AuditResult,
        note: String,
    ) -> AuditEntry {
        AuditEntry {
            action: action.into(),
            actor_id: actor.into(),
            actor_kind: ActorKind::User,
            resource_type: "password".into(),
            resource_id: subject.into(),
            result,
            justification: Some(note),
            on_behalf_of: None,
        }
    }

    fn audit_entry(
        &self,
        action: &str,
        actor: &str,
        subject: &str,
        result: AuditResult,
        note: String,
    ) -> Result<(), AuditError> {
        self.audit
            .record(&self.entry(action, actor, subject, result, note))
    }

    fn load(&self, subject: &str) -> Result<Option<Stored>, PasswordError> {
        let r = self.pool.get(self.wait)?.query(
            "select phc, must_rotate::text, admin::text from password_credentials where subject = $1",
            &[Some(subject)],
        )?;
        let Some(row) = r.rows.first() else {
            return Ok(None);
        };
        let field = |i: usize| row.get(i).and_then(|v| v.as_deref()).unwrap_or("");
        Ok(Some(Stored {
            phc: field(0).to_string(),
            must_rotate: field(1) == "true",
            admin: field(2) == "true",
        }))
    }

    fn rate_check(&self, ip: &str, subject: &str) -> Result<(), PasswordError> {
        match self.guard.check(ip, subject, Instant::now()) {
            Decision::Allowed => Ok(()),
            Decision::Denied { retry_after } => Err(PasswordError::RateLimited(retry_after)),
        }
    }

    /// Check `password` for `subject` under the login guard: the stored hash if there is one, else the dummy, so
    /// an unknown subject costs the same. Records the failure or the success with the guard.
    fn check_password(
        &self,
        ip: &str,
        subject: &str,
        password: &Redacted<String>,
    ) -> Result<Stored, PasswordError> {
        self.rate_check(ip, subject)?;
        let stored = self.load(subject)?;
        let phc = stored
            .as_ref()
            .map_or(self.dummy.as_str(), |s| s.phc.as_str());
        let matched = verify(phc, password.expose().as_bytes());
        match stored {
            Some(s) if matched => {
                self.guard.record_success(ip, subject);
                Ok(s)
            }
            other => {
                self.guard.record_failure(ip, subject, Instant::now());
                Err(refused(if other.is_none() {
                    Refusal::UnknownSubject
                } else {
                    Refusal::WrongPassword
                }))
            }
        }
    }

    /// Create the first administrator, `subject`, once. Its credential is the Argon2id PHC string CCSD derives from
    /// the password entry `path` and releases to this process over `ccsd` (wire type 73, ccsd ADR 0012, "The
    /// administrator's hash release"). This process never receives the password. The string is stored as it came,
    /// after [`released_hash_admissible`] accepts it, and flagged must-rotate. When a bootstrap administrator exists
    /// already, CCSD is not asked and nothing changes. The creation is audited without the hash.
    ///
    /// The policy's length and breach checks need the plaintext, so they do not run on the first password. It is the
    /// operator's, it is must-rotate, and the rotation checks the next one.
    pub fn bootstrap_admin(
        &self,
        subject: &str,
        ccsd: &mut CcsdClient,
        path: &str,
    ) -> Result<Bootstrap, PasswordError> {
        if !valid_subject(subject) {
            return Err(refused(Refusal::BadSubject));
        }
        let done = self
            .pool
            .get(self.wait)?
            .query("select 1 from password_credentials where bootstrap", &[])?;
        if !done.rows.is_empty() {
            return Ok(Bootstrap::AlreadyDone);
        }
        let (phc, version) = ccsd
            .password_hash_release(path)
            .map_err(PasswordError::Ccsd)?;
        if !released_hash_admissible(&phc) {
            return Err(PasswordError::Config(RELEASED_HASH_REFUSED));
        }
        let phc: &str = &phc;
        let now = (self.clock)().to_string();
        let created_by = format!("ccsd:{path}");
        let mut db = self.pool.get(self.wait)?;
        db.transaction(|tx| {
            let r = tx.query(
                "insert into password_credentials (subject, phc, must_rotate, admin, bootstrap, created_by, created_at) \
                 values ($1, $2, true, true, true, $3, $4::bigint) on conflict do nothing",
                &[Some(subject), Some(phc), Some(&created_by), Some(&now)],
            )?;
            if r.affected() != Some(1) {
                return Ok(Bootstrap::AlreadyDone);
            }
            self.audit_entry(
                "password.bootstrap",
                subject,
                subject,
                AuditResult::Allowed,
                format!("first administrator, Argon2id hash from ccsd {path} version {version}"),
            )
            .map_err(PasswordError::AuditUnavailable)?;
            Ok(Bootstrap::Created)
        })
    }

    /// Whether `claims` are a full session of an administrator who has rotated their password.
    fn require_admin(&self, claims: &Claims) -> Result<(), PasswordError> {
        if claims.kind != TokenKind::User || is_restricted(claims) {
            return Err(refused(Refusal::NotAdmin));
        }
        match self.load(&claims.sub)? {
            Some(s) if s.admin && !s.must_rotate => Ok(()),
            _ => Err(refused(Refusal::NotAdmin)),
        }
    }

    /// The administrator's action: create `subject` with the one-time password `one_time`, flagged must-rotate.
    /// `admin` are the request's session claims, from [`Sessions::authenticate`]. This is the only way a subject
    /// gets a password: there is no self sign-up. Every outcome is audited, never with the password.
    pub fn create_user(
        &self,
        admin: &Claims,
        subject: &str,
        one_time: &Redacted<String>,
    ) -> Result<(), PasswordError> {
        let out = self.create(admin, subject, one_time);
        if let Err(e) = &out {
            // Nothing was granted, so a lost audit row refuses nothing more.
            let _ = self.audit_entry(
                "password.create",
                &admin.sub,
                subject,
                AuditResult::Denied,
                describe(e),
            );
        }
        out
    }

    fn create(
        &self,
        admin: &Claims,
        subject: &str,
        one_time: &Redacted<String>,
    ) -> Result<(), PasswordError> {
        self.require_admin(admin)?;
        if !valid_subject(subject) {
            return Err(refused(Refusal::BadSubject));
        }
        self.policy
            .check(subject, one_time.expose())
            .map_err(PasswordError::Weak)?;
        let phc = hash(self.policy.cost, one_time.expose().as_bytes())?;
        let now = (self.clock)().to_string();
        let mut db = self.pool.get(self.wait)?;
        db.transaction(|tx| {
            insert_credential(tx, admin, subject, &phc, &now)?;
            self.audit_entry(
                "password.create",
                &admin.sub,
                subject,
                AuditResult::Allowed,
                CREATED_NOTE.into(),
            )
            .map_err(PasswordError::AuditUnavailable)
        })
    }

    /// [`Passwords::create_user`] on the caller's open transaction `tx` on the app database, with the same checks.
    /// The credential and its audit entry ([`AuditLog::stage`], so the app database needs melt-data's
    /// `audit_outbox`) commit or roll back with `tx`, so an app's own user row and audit entry land with the
    /// credential or not at all. A refusal is audited directly, since nothing was granted. On a refusal `tx` is
    /// still usable; on a store error the caller rolls it back.
    pub fn create_user_in(
        &self,
        tx: &mut Transaction<'_>,
        admin: &Claims,
        subject: &str,
        one_time: &Redacted<String>,
    ) -> Result<(), PasswordError> {
        let out = self.create_in(tx, admin, subject, one_time);
        if let Err(e) = &out {
            let _ = self.audit_entry(
                "password.create",
                &admin.sub,
                subject,
                AuditResult::Denied,
                describe(e),
            );
        }
        out
    }

    fn create_in(
        &self,
        tx: &mut Transaction<'_>,
        admin: &Claims,
        subject: &str,
        one_time: &Redacted<String>,
    ) -> Result<(), PasswordError> {
        self.require_admin(admin)?;
        if !valid_subject(subject) {
            return Err(refused(Refusal::BadSubject));
        }
        self.policy
            .check(subject, one_time.expose())
            .map_err(PasswordError::Weak)?;
        let phc = hash(self.policy.cost, one_time.expose().as_bytes())?;
        let now = (self.clock)().to_string();
        insert_credential(tx, admin, subject, &phc, &now)?;
        self.audit
            .stage(
                tx,
                &self.entry(
                    "password.create",
                    &admin.sub,
                    subject,
                    AuditResult::Allowed,
                    CREATED_NOTE.into(),
                ),
                None,
            )
            .map_err(PasswordError::AuditUnavailable)
    }

    /// Create the non-administrator `subject` on the caller's open transaction `tx` on the app database, with no
    /// session, from the Argon2id PHC string CCSD derives from the password entry `path` and releases to this process
    /// over `ccsd` (wire type 73, ccsd ADR 0012, "The administrator's hash release"). It is for a deploy seed job that
    /// creates the first people from a seed file (`docs/decisions.md`, 2026-12-15, seeded people from a hash release).
    /// This process never receives the password. The string is stored as it came, after [`released_hash_admissible`]
    /// accepts it, and flagged must-rotate, as [`Passwords::bootstrap_admin`] stores the first administrator's.
    ///
    /// `actor` is the caller's named system actor, such as `seed:release`. The audit entry names it with
    /// [`ActorKind::System`] and is staged on `tx` ([`AuditLog::stage`], so the app database needs melt-data's
    /// `audit_outbox`). It holds the path and the entry version, never the hash. The credential and its audit entry
    /// commit or roll back with `tx`.
    ///
    /// It is idempotent: when `subject` has a credential already, CCSD is not asked, nothing changes, nothing is
    /// audited, and it returns [`Seeded::AlreadyExists`]. A refusal (a malformed subject or actor, a CCSD refusal, or
    /// a released string that is not admissible, [`RELEASED_SEED_HASH_REFUSED`]) stores nothing and is audited
    /// directly as denied, since nothing was granted. On a refusal `tx` is still usable; on a store error the caller
    /// rolls it back. The policy's length and breach checks need the plaintext, so they run at the first rotation.
    pub fn create_user_from_released_hash_in(
        &self,
        tx: &mut Transaction<'_>,
        actor: &str,
        subject: &str,
        ccsd: &mut CcsdClient,
        path: &str,
    ) -> Result<Seeded, PasswordError> {
        let out = self.seed_in(tx, actor, subject, ccsd, path);
        if let Err(e) = &out {
            if valid_subject(actor) {
                // Nothing was granted, so a lost audit row refuses nothing more.
                let _ = self.audit.record(&self.system_entry(
                    actor,
                    subject,
                    AuditResult::Denied,
                    describe(e),
                ));
            }
        }
        out
    }

    fn seed_in(
        &self,
        tx: &mut Transaction<'_>,
        actor: &str,
        subject: &str,
        ccsd: &mut CcsdClient,
        path: &str,
    ) -> Result<Seeded, PasswordError> {
        if !valid_subject(actor) {
            return Err(PasswordError::Config(SEED_ACTOR_REFUSED));
        }
        if !valid_subject(subject) {
            return Err(refused(Refusal::BadSubject));
        }
        let exists = tx.query(
            "select 1 from password_credentials where subject = $1",
            &[Some(subject)],
        )?;
        if !exists.rows.is_empty() {
            return Ok(Seeded::AlreadyExists);
        }
        let (phc, version) = ccsd
            .password_hash_release(path)
            .map_err(PasswordError::Ccsd)?;
        if !released_hash_admissible(&phc) {
            return Err(PasswordError::Config(RELEASED_SEED_HASH_REFUSED));
        }
        let phc: &str = &phc;
        let now = (self.clock)().to_string();
        let r = tx.query(
            "insert into password_credentials (subject, phc, must_rotate, admin, created_by, created_at) \
             values ($1, $2, true, false, $3, $4::bigint) on conflict (subject) do nothing",
            &[Some(subject), Some(phc), Some(actor), Some(&now)],
        )?;
        if r.affected() != Some(1) {
            return Ok(Seeded::AlreadyExists);
        }
        self.audit
            .stage(
                tx,
                &self.system_entry(
                    actor,
                    subject,
                    AuditResult::Allowed,
                    format!("seeded person, must rotate, Argon2id hash from ccsd {path} version {version}"),
                ),
                None,
            )
            .map_err(PasswordError::AuditUnavailable)?;
        Ok(Seeded::Created)
    }

    /// The `password.seed` audit entry of [`Passwords::create_user_from_released_hash_in`], by the system `actor`.
    fn system_entry(
        &self,
        actor: &str,
        subject: &str,
        result: AuditResult,
        note: String,
    ) -> AuditEntry {
        AuditEntry {
            actor_kind: ActorKind::System,
            ..self.entry("password.seed", actor, subject, result, note)
        }
    }

    /// Make the existing subject `subject` an administrator. `admin` are the request's session claims: a full
    /// session of an administrator who has rotated. The new administrator acts as one only once its own password
    /// is rotated. Every outcome is audited as `password.grant_admin`.
    pub fn grant_admin(&self, admin: &Claims, subject: &str) -> Result<(), PasswordError> {
        let out = self.set_admin(admin, subject, true);
        self.audited_admin_change("password.grant_admin", admin, subject, out)
    }

    /// Take administrator rights from `subject`, which keeps its password. `admin` as for
    /// [`Passwords::grant_admin`]. Demoting the last administrator who has rotated is refused
    /// ([`Refusal::LastAdmin`]), so melt-auth never leaves no one able to create a subject. Every outcome is
    /// audited as `password.revoke_admin`.
    pub fn revoke_admin(&self, admin: &Claims, subject: &str) -> Result<(), PasswordError> {
        let out = self.set_admin(admin, subject, false);
        self.audited_admin_change("password.revoke_admin", admin, subject, out)
    }

    /// The administrator's action: remove `subject`'s passkeys, the one named `credential_id`, or all of them when it
    /// is `None`, so a person who lost a passkey device can enroll a new one. Returns the removed credential ids.
    /// `admin` are the request's session claims: a full session of an administrator who has rotated, the rule
    /// [`Passwords::create_user`] uses ([`Refusal::NotAdmin`]). `step_up` must be a [`Passwords::step_up`] of that
    /// administrator session within the passkey step-up window, checked as [`Passkeys::remove`] checks one
    /// (`StepUpRequired`, `StepUpStale`, `StepUpNotThisSession`, inside [`PasswordError::Passkey`]). A credential id
    /// of another subject is refused (`CredentialOfAnotherUser`) and left in place. Every outcome is audited as
    /// `passkey.admin_remove`, with the administrator as actor and `<subject>/<credential ids>` as resource (`*` on
    /// a refusal that named none). The removal and its audit row commit together, so a removal that cannot be
    /// audited is rolled back.
    pub fn remove_passkeys_of(
        &self,
        passkeys: &Passkeys,
        admin: &Claims,
        subject: &str,
        credential_id: Option<&str>,
        step_up: Option<&StepUp>,
    ) -> Result<Vec<String>, PasswordError> {
        let out = self
            .require_admin(admin)
            .and_then(|()| {
                passkeys
                    .check_step_up(admin, step_up)
                    .map_err(PasswordError::Passkey)
            })
            .and_then(|_| {
                passkeys
                    .remove_of_subject(admin, subject, credential_id)
                    .map_err(PasswordError::Passkey)
            });
        match out {
            // The audit row is what failed, so there is nothing more to write.
            Err(PasswordError::Passkey(PasskeyError::AuditUnavailable(e))) => {
                Err(PasswordError::Passkey(PasskeyError::AuditUnavailable(e)))
            }
            Err(e) => {
                let resource =
                    crate::passkey::admin_resource(subject, credential_id.unwrap_or("*"));
                passkeys.deny_note("passkey.admin_remove", admin, &resource, describe(&e));
                Err(e)
            }
            ok => ok,
        }
    }

    /// Refuse ([`Refusal::LastAdmin`]) when `subject` is the last administrator who has rotated. An app calls it
    /// before it disables an account in its own table, since the pre-issue hook, not melt-auth, holds that flag.
    /// A subject that is not an administrator, or has not rotated, passes. It counts no subject as disabled and runs
    /// on its own transaction, so its locks end before the app's disable commits: a caller that disables accounts
    /// uses [`refuse_if_last_admin_in`] on the disabling transaction instead.
    pub fn refuse_if_last_admin(&self, subject: &str) -> Result<(), PasswordError> {
        let mut db = self.pool.get(self.wait)?;
        db.transaction(|tx| last_admin_check(tx, subject))
    }

    fn audited_admin_change(
        &self,
        action: &str,
        admin: &Claims,
        subject: &str,
        out: Result<(), PasswordError>,
    ) -> Result<(), PasswordError> {
        if let Err(e) = &out {
            let _ = self.audit_entry(
                action,
                &admin.sub,
                subject,
                AuditResult::Denied,
                describe(e),
            );
        }
        out
    }

    fn set_admin(&self, admin: &Claims, subject: &str, grant: bool) -> Result<(), PasswordError> {
        self.require_admin(admin)?;
        if !valid_subject(subject) {
            return Err(refused(Refusal::BadSubject));
        }
        let mut db = self.pool.get(self.wait)?;
        db.transaction(|tx| {
            if !grant {
                last_admin_check(tx, subject)?;
            }
            let flag = if grant { "true" } else { "false" };
            let r = tx.query(
                "update password_credentials set admin = $2::boolean where subject = $1",
                &[Some(subject), Some(flag)],
            )?;
            if r.affected() != Some(1) {
                return Err(refused(Refusal::UnknownSubject));
            }
            let (action, note) = if grant {
                ("password.grant_admin", "administrator granted")
            } else {
                ("password.revoke_admin", "administrator revoked")
            };
            self.audit_entry(
                action,
                &admin.sub,
                subject,
                AuditResult::Allowed,
                note.into(),
            )
            .map_err(PasswordError::AuditUnavailable)
        })
    }

    /// Sign `subject` in with `password`, from client address `ip`. Rate limited, and audited on every outcome. A
    /// must-rotate password gets a restricted session ([`Sessions::issue_restricted`]). Any other gets a full
    /// session with `scopes`. Both go through `sessions`, so the cookie is the one passkey sign-in sets and the app's
    /// pre-issue hook runs first.
    pub fn sign_in(
        &self,
        sessions: &Sessions,
        subject: &str,
        password: &Redacted<String>,
        ip: &str,
        scopes: &[&str],
    ) -> Result<SignedIn, PasswordError> {
        let out = self
            .check_password(ip, subject, password)
            .and_then(|s| issue_for(sessions, subject, s.must_rotate, scopes));
        self.audited_sign_in("password.sign_in", sessions, subject, ip, out)
    }

    /// Check the signed-in subject's current password again, for a sensitive change such as adding or removing a
    /// passkey. `claims` are the request's session, full or restricted (a restricted session registers its first
    /// passkey this way, with its one-time password). The password is checked under the login guard, as a sign-in
    /// is, and every outcome is audited as `password.step_up`. A success that cannot be audited is refused.
    pub fn step_up(
        &self,
        claims: &Claims,
        password: &Redacted<String>,
        ip: &str,
    ) -> Result<StepUp, PasswordError> {
        let subject = claims.sub.as_str();
        let out = if claims.kind != TokenKind::User {
            Err(refused(Refusal::NotAUserSession))
        } else {
            self.check_password(ip, subject, password).map(|_| StepUp {
                subject: subject.to_string(),
                session: claims.jti.clone(),
                verified_at: (self.clock)(),
            })
        };
        let (result, note) = match &out {
            Ok(_) => (AuditResult::Allowed, format!("from {ip}")),
            Err(e) => (AuditResult::Denied, format!("{}, from {ip}", describe(e))),
        };
        let audited = self.audit_entry("password.step_up", subject, subject, result, note);
        match (out, audited) {
            (Ok(s), Ok(())) => Ok(s),
            (Ok(_), Err(e)) => Err(PasswordError::AuditUnavailable(e)),
            (Err(e), _) => Err(e),
        }
    }

    /// Whether `subject`'s password is still must-rotate: the one-time password an administrator assigned, or the
    /// first administrator's password from CCSD, not yet rotated. A subject with no password credential is not. A
    /// store that cannot be reached is an error, never `false`. Any sign-in path an app adds must issue a restricted
    /// session ([`Sessions::issue_restricted`]) when this is `true`, as [`Passwords::sign_in`] and
    /// [`Passwords::passkey_sign_in`] do.
    pub fn must_rotate(&self, subject: &str) -> Result<bool, PasswordError> {
        Ok(self.load(subject)?.is_some_and(|s| s.must_rotate))
    }

    /// Sign `subject` in with a passkey: finish the assertion with [`Passkeys::finish_assertion`] (`response` is the
    /// browser's `AuthenticationResponseJSON`, `ip` the client address), then issue the session. This is the passkey
    /// sign-in path; an app never issues a passkey session with [`Sessions::issue`] itself. While the subject's
    /// password is must-rotate the session is restricted ([`Sessions::issue_restricted`]), exactly as a password
    /// sign-in is, so a passkey registered in the restricted session cannot skip the rotation. Otherwise it is a full
    /// session with `scopes`. A subject with no password credential gets a full session. The assertion is rate limited
    /// and audited by `passkeys`, and the session by `password.passkey_sign_in`. A session that cannot be audited is
    /// revoked and refused.
    pub fn passkey_sign_in(
        &self,
        sessions: &Sessions,
        passkeys: &Passkeys,
        subject: &str,
        ip: &str,
        response: &[u8],
        scopes: &[&str],
    ) -> Result<SignedIn, PasswordError> {
        let verified = passkeys
            .finish_assertion(subject, ip, response)
            .map_err(PasswordError::Passkey)?;
        // Read the flag after the assertion, so a rotation that lands meanwhile is seen. A store error refuses.
        let out = self
            .must_rotate(&verified)
            .and_then(|must_rotate| issue_for(sessions, &verified, must_rotate, scopes));
        self.audited_sign_in("password.passkey_sign_in", sessions, &verified, ip, out)
    }

    /// Audit a sign-in outcome. A session that cannot be audited is revoked and refused.
    fn audited_sign_in(
        &self,
        action: &str,
        sessions: &Sessions,
        subject: &str,
        ip: &str,
        out: Result<SignedIn, PasswordError>,
    ) -> Result<SignedIn, PasswordError> {
        let (result, note) = match &out {
            Ok(s) if s.restricted => (
                AuditResult::Allowed,
                format!("restricted session, must rotate, from {ip}"),
            ),
            Ok(_) => (AuditResult::Allowed, format!("from {ip}")),
            Err(e) => (AuditResult::Denied, format!("{}, from {ip}", describe(e))),
        };
        let audited = self.audit_entry(action, subject, subject, result, note);
        match (out, audited) {
            (Ok(s), Ok(())) => Ok(s),
            (Ok(s), Err(e)) => {
                // Not audited, so not granted: end the session that was issued.
                let _ = sessions.revoke(&s.session.claims);
                Err(PasswordError::AuditUnavailable(e))
            }
            (Err(e), _) => Err(e),
        }
    }

    /// Rotate the signed-in subject's own password. `claims` are the request's session, from
    /// [`Sessions::authenticate_for`] with [`crate::session::RestrictedAction::RotatePassword`], so a restricted
    /// session may call it. The current password is checked again under the login guard, the new one against the
    /// policy. The old session is revoked and a full session with `scopes` is returned. Audited on every outcome.
    pub fn rotate(
        &self,
        sessions: &Sessions,
        claims: &Claims,
        current: &Redacted<String>,
        new: &Redacted<String>,
        ip: &str,
        scopes: &[&str],
    ) -> Result<Session, PasswordError> {
        let subject = claims.sub.as_str();
        let out = self.rotate_inner(sessions, claims, current, new, ip, scopes);
        if let Err(e) = &out {
            let _ = self.audit_entry(
                "password.rotate",
                subject,
                subject,
                AuditResult::Denied,
                format!("{}, from {ip}", describe(e)),
            );
        }
        out
    }

    fn rotate_inner(
        &self,
        sessions: &Sessions,
        claims: &Claims,
        current: &Redacted<String>,
        new: &Redacted<String>,
        ip: &str,
        scopes: &[&str],
    ) -> Result<Session, PasswordError> {
        if claims.kind != TokenKind::User {
            return Err(refused(Refusal::NotAUserSession));
        }
        let subject = claims.sub.as_str();
        let stored = self.check_password(ip, subject, current)?;
        self.policy
            .check(subject, new.expose())
            .map_err(PasswordError::Weak)?;
        if new.expose() == current.expose() {
            return Err(PasswordError::Weak(Weakness::Unchanged));
        }
        let phc = hash(self.policy.cost, new.expose().as_bytes())?;
        let now = (self.clock)().to_string();
        let mut db = self.pool.get(self.wait)?;
        db.transaction(|tx| {
            // Compare-and-set on the hash just verified, so two racing rotations cannot both win.
            let r = tx.query(
                "update password_credentials set phc = $2, must_rotate = false, rotated_at = $4::bigint \
                 where subject = $1 and phc = $3",
                &[Some(subject), Some(&phc), Some(&stored.phc), Some(&now)],
            )?;
            if r.affected() != Some(1) {
                return Err(refused(Refusal::RotationRace));
            }
            self.audit_entry(
                "password.rotate",
                subject,
                subject,
                AuditResult::Allowed,
                format!("from {ip}"),
            )
            .map_err(PasswordError::AuditUnavailable)
        })?;
        sessions.revoke(claims).map_err(PasswordError::Revoke)?;
        sessions
            .issue(subject, scopes)
            .map_err(PasswordError::Session)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quick() -> PasswordPolicy {
        PasswordPolicy {
            cost: KdfParams::FLOOR,
            ..PasswordPolicy::default()
        }
    }

    #[test]
    fn a_hash_is_argon2id_with_a_salt_per_call_and_verifies_only_its_password() {
        let a = hash(KdfParams::FLOOR, b"correct horse battery").unwrap();
        let b = hash(KdfParams::FLOOR, b"correct horse battery").unwrap();
        assert!(a.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"), "{a}");
        assert_ne!(a, b, "each hash has its own salt");
        assert!(!a.contains("correct horse battery"));
        assert!(verify(&a, b"correct horse battery"));
        assert!(!verify(&a, b"correct horse batterz"));
    }

    #[test]
    fn a_hash_below_the_floor_or_of_another_algorithm_never_verifies() {
        let weak = Argon2::new(
            Algorithm::Argon2id,
            Version::V0x13,
            Params::new(1024, 1, 1, None).unwrap(),
        )
        .hash_password(b"pw", &SaltString::encode_b64(&[1u8; 16]).unwrap())
        .unwrap()
        .to_string();
        assert!(!verify(&weak, b"pw"));
        let argon2i = Argon2::new(
            Algorithm::Argon2i,
            Version::V0x13,
            Params::new(19_456, 2, 1, None).unwrap(),
        )
        .hash_password(b"pw", &SaltString::encode_b64(&[1u8; 16]).unwrap())
        .unwrap()
        .to_string();
        assert!(!verify(&argon2i, b"pw"));
        assert!(!verify("pw", b"pw"), "a plaintext column never verifies");
    }

    #[test]
    fn a_released_hash_is_admissible_only_as_argon2id_v19_at_or_above_the_floor() {
        let at = |alg: Algorithm, version: Version, m: u32, t: u32| {
            Argon2::new(alg, version, Params::new(m, t, 1, None).unwrap())
                .hash_password(b"pw", &SaltString::encode_b64(&[1u8; 16]).unwrap())
                .unwrap()
                .to_string()
        };
        let floor = KdfParams::FLOOR;
        let ok = at(
            Algorithm::Argon2id,
            Version::V0x13,
            floor.memory_kib,
            floor.passes,
        );
        assert!(released_hash_admissible(&ok));
        assert!(released_hash_admissible(
            &hash(KdfParams::DEFAULT, b"pw").unwrap()
        ));
        for (what, phc) in [
            (
                "memory",
                at(
                    Algorithm::Argon2id,
                    Version::V0x13,
                    floor.memory_kib - 1,
                    floor.passes,
                ),
            ),
            (
                "passes",
                at(
                    Algorithm::Argon2id,
                    Version::V0x13,
                    floor.memory_kib,
                    floor.passes - 1,
                ),
            ),
            (
                "Argon2i",
                at(
                    Algorithm::Argon2i,
                    Version::V0x13,
                    floor.memory_kib,
                    floor.passes,
                ),
            ),
            (
                "Argon2d",
                at(
                    Algorithm::Argon2d,
                    Version::V0x13,
                    floor.memory_kib,
                    floor.passes,
                ),
            ),
            (
                "version 16",
                at(
                    Algorithm::Argon2id,
                    Version::V0x10,
                    floor.memory_kib,
                    floor.passes,
                ),
            ),
            ("a password", "pw".to_string()),
            ("no hash", ok.rsplit_once('$').unwrap().0.to_string()),
        ] {
            assert!(!released_hash_admissible(&phc), "{what}: {phc}");
        }
        // The refusal names the rule, never the string.
        assert!(!RELEASED_HASH_REFUSED.contains('$'));
    }

    #[test]
    fn the_policy_is_configuration_with_floors() {
        assert!(PasswordPolicy::default().validate().is_ok());
        assert_eq!(PasswordPolicy::default().min_length, 15);
        let low = PasswordPolicy {
            min_length: 7,
            ..quick()
        };
        assert!(matches!(low.validate(), Err(PasswordError::Config(_))));
        let wide = PasswordPolicy {
            max_length: 2000,
            ..quick()
        };
        assert!(matches!(wide.validate(), Err(PasswordError::Config(_))));
        let cheap = PasswordPolicy {
            cost: KdfParams {
                memory_kib: 1024,
                passes: 1,
                lanes: 1,
            },
            ..PasswordPolicy::default()
        };
        assert!(matches!(cheap.validate(), Err(PasswordError::Config(_))));
    }

    #[test]
    fn the_policy_checks_length_breach_list_and_subject() {
        let mut p = quick();
        p.min_length = 10;
        p.max_length = 20;
        p.breached = Some(Arc::new(HashSet::from(["correcthorse1".to_string()])));
        assert_eq!(
            p.check("alice", "short"),
            Err(Weakness::TooShort { min: 10 })
        );
        assert_eq!(
            p.check("alice", &"x".repeat(21)),
            Err(Weakness::TooLong { max: 20 })
        );
        assert_eq!(p.check("alice", "CorrectHorse1"), Err(Weakness::Breached));
        assert_eq!(
            p.check("alicealice", "AliceAlice"),
            Err(Weakness::SameAsSubject)
        );
        assert_eq!(p.check("alice", "ünïcödé-pässwörd"), Ok(()));
        // Characters, not bytes: ten two-byte characters pass a ten-character minimum.
        assert_eq!(p.check("alice", &"é".repeat(10)), Ok(()));
        p.breached = None;
        assert_eq!(p.check("alice", "correcthorse1"), Ok(()));
    }

    #[test]
    fn errors_name_rules_never_passwords() {
        let all = [
            PasswordError::Refused(Refusal::WrongPassword),
            PasswordError::Weak(Weakness::TooShort { min: 15 }),
            PasswordError::Weak(Weakness::Breached),
            PasswordError::Session(SessionError::Refused),
            PasswordError::Internal("hashing failed"),
        ];
        for e in &all {
            assert!(!e.to_string().is_empty());
        }
        assert_eq!(all[0].to_string(), "unauthorized");
    }

    #[test]
    fn a_one_time_password_is_long_random_and_redacted() {
        let a = generate_one_time().unwrap();
        let b = generate_one_time().unwrap();
        assert_eq!(a.expose().len(), 24);
        assert_ne!(a.expose(), b.expose());
        assert!(!format!("{a:?}").contains(a.expose().as_str()));
        assert!(PasswordPolicy::default().check("alice", a.expose()).is_ok());
    }

    #[test]
    fn subjects_are_checked() {
        assert!(valid_subject("alice"));
        for bad in ["", " alice", "alice ", "a\nb", &"a".repeat(257)] {
            assert!(!valid_subject(bad), "{bad:?}");
        }
    }
}
