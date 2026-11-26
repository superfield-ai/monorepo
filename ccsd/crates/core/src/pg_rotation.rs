//! The Postgres role password rotation adapter (ADR 0014, feature
//! `ccsd-m4-pg-rotation-adapter`).
//!
//! It implements [`ProviderAdapter::stage_rotation`], `canary`, `retire` and
//! `inspect` for a role pair (blue and green login roles that are members of
//! one group role). It runs inside `ccsd-pg-broker`, never in core. The admin
//! password that runs `ALTER ROLE` comes from core's vault over core's socket
//! (an ADR 0013 connection authorization for the admin path), is held only as
//! zeroizing bytes during one SCRAM handshake, and is never in argv, the
//! environment, a file or a log. A new password is sent to Postgres only as a
//! SCRAM-SHA-256 verifier. The plaintext goes once to core (wire type 111).
//!
//! The vault entry of the role is `<login>:<password>` ([`split_login`]), so
//! core's activation flips the login name and the password together.
//!
//! Retire of the old role denies new logins, ends its open sessions and
//! answers `Confirmed` only when the server lists none, else `Residual`
//! (ADR 0014 section 6).
//!
//! Not proven by anything in this file: a second host UID, any Postgres
//! version but the test one, any real application.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Mutex;
use std::time::Duration;

use bytes::{BufMut, BytesMut};
use fallible_iterator::FallibleIterator;
use postgres_protocol::authentication::sasl::{ScramSha256, SCRAM_SHA_256_PLUS};
use postgres_protocol::message::backend::Message;
use postgres_protocol::message::frontend;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::{timeout_at, Instant};
use zeroize::Zeroizing;

use crate::pg_broker::{
    choose_mechanism, open_upstream, Authority, UpStream, UpstreamTls, WireCore,
};
use crate::pg_issue::{revoke_membership, terminate_role_sessions, Terminate, TerminateOutcome};
use crate::provider::{
    handle_digest, CanaryOutcome, InspectOutcome, MintIntent, ProviderAdapter,
    ProviderCapabilities, ProviderError, ProviderGrant, RetireTarget, RevokeOutcome, RotationCall,
    StageOutcome,
};
use crate::runtime::{db_connect_hash, DbConnect};

/// What each adapter supports, for `ccsd-m6-scheduled-rotation` (ADR 0014,
/// section 8). `(adapter, stage_rotation, canary, retire, note)`.
pub const ROTATION_COVERAGE: &[(&str, bool, bool, bool, &str)] = &[
    (
        "postgres-role-password",
        true,
        true,
        true,
        "new logins as the old role are refused and its open sessions are terminated, else the job says residual",
    ),
    (
        "github-app-private-key",
        false,
        false,
        false,
        "not rotatable by API: GitHub offers no endpoint to create or delete an App key",
    ),
];

/// Reads one role name: a letter or underscore, then letters, digits and
/// underscores, at most 63 bytes. Never `:`, never a quote.
pub fn valid_role_name(s: &str) -> bool {
    let mut c = s.chars();
    s.len() <= 63
        && c.next()
            .is_some_and(|f| f.is_ascii_alphabetic() || f == '_')
        && c.all(|x| x.is_ascii_alphanumeric() || x == '_')
}

/// The login name and the password of a vault entry `<login>:<password>`.
/// The first `:` splits. Both parts must be non-empty and the name a valid
/// role name.
pub fn split_login(secret: &[u8]) -> Option<(&str, &[u8])> {
    let i = secret.iter().position(|b| *b == b':')?;
    let login = std::str::from_utf8(&secret[..i]).ok()?;
    let password = &secret[i + 1..];
    (valid_role_name(login) && !password.is_empty()).then_some((login, password))
}

/// What the adapter is configured with.
#[derive(Clone)]
pub struct RotationConfig {
    pub upstream: SocketAddr,
    pub upstream_tls: Option<UpstreamTls>,
    pub database: String,
    /// The group role that holds the privileges.
    pub group: String,
    /// The blue and the green login role.
    pub pair: (String, String),
    pub admin_path: String,
    pub admin_role: String,
    /// The owner of the admin entry and of the broker's session. Core
    /// compares it with the session's owner.
    pub admin_owner_uid: u32,
    pub scopes: std::collections::BTreeSet<String>,
    /// Bounds one admin call: the connection, the handshake and the statement.
    pub timeout: Duration,
    /// Test-only: break one property to show the matching test catches it.
    #[cfg(feature = "test-defeat-pg-rotation")]
    pub defeat: Defeat,
}

/// The defeat runs of `tests/rotation_pg_process.rs` (feature
/// `test-defeat-pg-rotation`). No default build has them.
#[cfg(feature = "test-defeat-pg-rotation")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Defeat {
    #[default]
    None,
    /// `retire` reports `Confirmed` and does nothing.
    RetireSkipsNologin,
    /// `canary` reports `Passed` without a login.
    CanaryAlwaysPasses,
    /// `stage` sets the fixed password [`DEFEAT_FIXED_PASSWORD`], which the
    /// test also used as the old password.
    StageReusesOldPassword,
    /// `retire` signals no session. It still recounts, so it must report
    /// `Residual` while a session of the old role is open.
    RetireSkipsTerminate,
}

/// The password the `StageReusesOldPassword` defeat run stages.
#[cfg(feature = "test-defeat-pg-rotation")]
pub const DEFEAT_FIXED_PASSWORD: &str = "defeat-fixed-password-0123456789abcdef";

impl RotationConfig {
    /// A configuration is usable only when every name is a plain role name and
    /// the pair is two different roles.
    pub fn validate(&self) -> Result<(), String> {
        let names = [
            ("group", &self.group),
            ("blue", &self.pair.0),
            ("green", &self.pair.1),
            ("admin role", &self.admin_role),
        ];
        for (what, n) in names {
            if !valid_role_name(n) {
                return Err(format!("the {what} role name is not a plain role name"));
            }
        }
        if self.pair.0 == self.pair.1 || self.group == self.pair.0 || self.group == self.pair.1 {
            return Err("the group, blue and green roles must be three different roles".into());
        }
        if self.upstream_tls.is_none() && !self.upstream.ip().is_loopback() {
            return Err("a non-loopback upstream needs TLS".into());
        }
        Ok(())
    }
}

// ---- a small blocking-free Postgres client over the broker's upstream ------------

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ConnErr {
    /// Nothing was sent: the server was not reached.
    Unreachable,
    /// The server refused the login (SQLSTATE class 28).
    Refused,
    /// A cut connection, a timeout or a protocol fault after something was sent.
    Lost,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum QueryErr {
    /// The statement was refused with this SQLSTATE. Nothing it did persists.
    Sql(String),
    Lost,
}

pub(crate) struct Pg {
    up: Box<dyn UpStream>,
    buf: BytesMut,
    deadline: Instant,
}

fn code_of(body: &postgres_protocol::message::backend::ErrorResponseBody) -> String {
    let mut fields = body.fields();
    while let Ok(Some(f)) = fields.next() {
        if f.type_() == b'C' {
            return String::from_utf8_lossy(f.value_bytes()).into_owned();
        }
    }
    String::new()
}

impl Pg {
    async fn next(&mut self) -> Result<Message, ConnErr> {
        loop {
            if let Some(m) = Message::parse(&mut self.buf).map_err(|_| ConnErr::Lost)? {
                return Ok(m);
            }
            if self.buf.len() > 1 << 20 {
                return Err(ConnErr::Lost);
            }
            let mut chunk = [0u8; 4096];
            match timeout_at(self.deadline, self.up.read(&mut chunk)).await {
                Ok(Ok(n)) if n > 0 => self.buf.put_slice(&chunk[..n]),
                _ => return Err(ConnErr::Lost),
            }
        }
    }

    async fn send(&mut self, bytes: &[u8]) -> Result<(), ConnErr> {
        match timeout_at(self.deadline, self.up.write_all(bytes)).await {
            Ok(Ok(())) => Ok(()),
            _ => Err(ConnErr::Lost),
        }
    }

    /// Connects and authenticates with SCRAM-SHA-256 as `user`. The password
    /// is borrowed for the one handshake.
    async fn login(
        cfg: &RotationConfig,
        user: &str,
        password: &[u8],
        deadline: Instant,
    ) -> Result<Pg, ConnErr> {
        Pg::login_to(
            cfg.upstream,
            cfg.upstream_tls.as_ref(),
            &cfg.database,
            user,
            password,
            deadline,
        )
        .await
    }

    /// The same login for any upstream, so another adapter reuses this client.
    pub(crate) async fn login_to(
        upstream: SocketAddr,
        upstream_tls: Option<&UpstreamTls>,
        database: &str,
        user: &str,
        password: &[u8],
        deadline: Instant,
    ) -> Result<Pg, ConnErr> {
        let (up, tls) = open_upstream(upstream, upstream_tls, deadline)
            .await
            .map_err(|_| ConnErr::Unreachable)?;
        let mut pg = Pg {
            up,
            buf: BytesMut::new(),
            deadline,
        };
        let mut out = BytesMut::new();
        // The application may own the database or create in a schema, so no
        // name this client sends may resolve outside `pg_catalog`. A startup
        // setting outranks the database's and the role's (ADR 0014 section 2).
        frontend::startup_message(
            [
                ("user", user),
                ("database", database),
                ("search_path", "pg_catalog"),
            ],
            &mut out,
        )
        .map_err(|_| ConnErr::Lost)?;
        pg.send(&out).await?;
        let mut scram: Option<ScramSha256> = None;
        let mut verified = false;
        loop {
            match pg.next().await? {
                Message::AuthenticationSasl(body) if scram.is_none() => {
                    let offered: Vec<&str> =
                        body.mechanisms().collect().map_err(|_| ConnErr::Lost)?;
                    let (mech, binding) =
                        choose_mechanism(&offered, tls.as_ref()).map_err(|_| ConnErr::Refused)?;
                    debug_assert!(mech != SCRAM_SHA_256_PLUS || tls.is_some());
                    let c = ScramSha256::new(password, binding);
                    out.clear();
                    frontend::sasl_initial_response(mech, c.message(), &mut out)
                        .map_err(|_| ConnErr::Lost)?;
                    pg.send(&out).await?;
                    scram = Some(c);
                }
                Message::AuthenticationSaslContinue(body) => {
                    let c = scram.as_mut().ok_or(ConnErr::Lost)?;
                    c.update(body.data()).map_err(|_| ConnErr::Refused)?;
                    out.clear();
                    frontend::sasl_response(c.message(), &mut out).map_err(|_| ConnErr::Lost)?;
                    pg.send(&out).await?;
                }
                Message::AuthenticationSaslFinal(body) => {
                    let mut c = scram.take().ok_or(ConnErr::Lost)?;
                    c.finish(body.data()).map_err(|_| ConnErr::Refused)?;
                    verified = true;
                }
                // A server that skips SCRAM never proved it knows the password.
                Message::AuthenticationOk if !verified => return Err(ConnErr::Refused),
                Message::AuthenticationOk => {}
                Message::ReadyForQuery(_) if verified => return Ok(pg),
                Message::ErrorResponse(body) => {
                    return Err(if code_of(&body).starts_with("28") {
                        ConnErr::Refused
                    } else {
                        ConnErr::Lost
                    });
                }
                Message::ParameterStatus(_)
                | Message::BackendKeyData(_)
                | Message::NoticeResponse(_)
                    if verified => {}
                // Cleartext, MD5 and every other method are refused.
                _ => return Err(ConnErr::Refused),
            }
        }
    }

    /// One simple query. Returns its rows as text.
    pub(crate) async fn query(&mut self, sql: &str) -> Result<Vec<Vec<Option<String>>>, QueryErr> {
        let mut out = BytesMut::new();
        frontend::query(sql, &mut out).map_err(|_| QueryErr::Lost)?;
        self.send(&out).await.map_err(|_| QueryErr::Lost)?;
        let mut rows = Vec::new();
        let mut error: Option<String> = None;
        loop {
            match self.next().await.map_err(|_| QueryErr::Lost)? {
                Message::DataRow(body) => {
                    let buf = body.buffer();
                    let mut row = Vec::new();
                    let mut ranges = body.ranges();
                    while let Some(r) = ranges.next().map_err(|_| QueryErr::Lost)? {
                        row.push(r.map(|r| String::from_utf8_lossy(&buf[r]).into_owned()));
                    }
                    rows.push(row);
                }
                Message::ErrorResponse(body) => error = Some(code_of(&body)),
                Message::ReadyForQuery(_) => {
                    return match error {
                        Some(code) => Err(QueryErr::Sql(code)),
                        None => Ok(rows),
                    };
                }
                _ => {}
            }
        }
    }
}

// ---- the role pair -----------------------------------------------------------

pub(crate) fn ident(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

pub(crate) fn lit(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

pub(crate) fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// One login role of the pair, with what its tag says.
#[derive(Debug, Clone)]
struct Slot {
    name: String,
    can_login: bool,
    /// The vault version its tag names.
    version: Option<u64>,
    /// The operation its tag names, if any.
    op: Option<String>,
}

/// `ccsd v<N> <what> [<op>]`. A `retiring` tag names no finished operation: the
/// old role is denied and its sessions are not yet counted as zero, so an
/// `inspect` of that retire must not find it done.
fn parse_tag(comment: &str) -> (Option<u64>, Option<String>) {
    let mut w = comment.split_whitespace();
    if w.next() != Some("ccsd") {
        return (None, None);
    }
    let v = w
        .next()
        .and_then(|v| v.strip_prefix('v'))
        .and_then(|v| v.parse().ok());
    let what = w.next();
    let op = w.next().filter(|_| what != Some("retiring"));
    (v, op.map(str::to_string))
}

async fn slots(pg: &mut Pg, cfg: &RotationConfig) -> Result<Vec<Slot>, QueryErr> {
    let sql = format!(
        "SELECT rolname, rolcanlogin::text, coalesce(shobj_description(oid, 'pg_authid'), '') \
         FROM pg_roles WHERE rolname IN ({}, {})",
        lit(&cfg.pair.0),
        lit(&cfg.pair.1)
    );
    let rows = pg.query(&sql).await?;
    let mut out = Vec::new();
    for r in rows {
        let (Some(Some(name)), Some(Some(login)), Some(comment)) =
            (r.first().cloned(), r.get(1).cloned(), r.get(2).cloned())
        else {
            return Err(QueryErr::Lost);
        };
        let (version, op) = parse_tag(&comment.unwrap_or_default());
        out.push(Slot {
            name,
            can_login: login == "true",
            version,
            op,
        });
    }
    Ok(out)
}

/// The adapter. One per broker process.
pub struct PgRotationAdapter {
    cfg: RotationConfig,
    core: WireCore,
    rt: tokio::runtime::Runtime,
    /// `<login>:<password>` of each staged candidate, by handle digest, for
    /// the canary. Only this process holds it, and only as zeroizing bytes.
    candidates: Mutex<HashMap<[u8; 32], Zeroizing<Vec<u8>>>>,
}

/// The admin connection of one call, and the core request to end afterwards.
struct Admin {
    pg: Pg,
    hash: [u8; 32],
}

impl PgRotationAdapter {
    pub fn new(cfg: RotationConfig, core: WireCore) -> std::io::Result<Self> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        Ok(Self {
            cfg,
            core,
            rt,
            candidates: Mutex::new(HashMap::new()),
        })
    }

    fn deadline(&self) -> Instant {
        Instant::now() + self.cfg.timeout
    }

    /// Asks core for the admin password (an ADR 0013 authorization for the
    /// admin path) and logs in as the admin role.
    fn admin(&self) -> Result<Admin, ConnErr> {
        let mut id = [0u8; 16];
        getrandom::fill(&mut id).map_err(|_| ConnErr::Unreachable)?;
        let destination = self.cfg.upstream.to_string();
        let c = DbConnect {
            path: &self.cfg.admin_path,
            destination: &destination,
            database: &self.cfg.database,
            role: &self.cfg.admin_role,
            scopes: self.cfg.scopes.clone(),
            client_uid: self.cfg.admin_owner_uid,
            connection_id: id,
        };
        let hash = db_connect_hash(&c);
        let grant = self.core.connect(c).map_err(|d| {
            self.note(&format!("the admin credential was not granted: {d}"));
            ConnErr::Unreachable
        })?;
        let deadline = self.deadline();
        let r = self.rt.block_on(Pg::login(
            &self.cfg,
            &self.cfg.admin_role,
            grant.secret.expose(),
            deadline,
        ));
        drop(grant);
        let r = r.and_then(|mut pg| {
            self.rt.block_on(self.sweep(&mut pg))?;
            Ok(pg)
        });
        match r {
            Ok(pg) => Ok(Admin { pg, hash }),
            Err(e) => {
                self.core.end(hash);
                Err(e)
            }
        }
    }

    /// Revokes any membership of a pair role that a retire granted to the
    /// admin and could not revoke: a lost connection, or a broker that died
    /// between the two. Every admin connection starts with it. A refusal is
    /// ignored, because then the admin could not have granted it either.
    async fn sweep(&self, pg: &mut Pg) -> Result<(), ConnErr> {
        for role in [&self.cfg.pair.0, &self.cfg.pair.1] {
            if let Err(QueryErr::Lost) = revoke_membership(pg, role).await {
                return Err(ConnErr::Lost);
            }
        }
        Ok(())
    }

    fn finish(&self, a: Admin) {
        drop(a.pg);
        self.core.end(a.hash);
    }

    fn remember(&self, digest: [u8; 32], secret: Zeroizing<Vec<u8>>) {
        if let Ok(mut m) = self.candidates.lock() {
            m.insert(digest, secret);
        }
    }

    fn recall(&self, digest: &[u8; 32]) -> Option<Zeroizing<Vec<u8>>> {
        self.candidates.lock().ok()?.get(digest).cloned()
    }

    fn forget(&self, digest: &[u8; 32]) {
        if let Ok(mut m) = self.candidates.lock() {
            m.remove(digest);
        }
    }

    fn new_password(&self) -> Option<Zeroizing<Vec<u8>>> {
        #[cfg(feature = "test-defeat-pg-rotation")]
        if self.cfg.defeat == Defeat::StageReusesOldPassword {
            return Some(Zeroizing::new(DEFEAT_FIXED_PASSWORD.as_bytes().to_vec()));
        }
        let mut raw = Zeroizing::new([0u8; 32]);
        getrandom::fill(&mut *raw).ok()?;
        Some(Zeroizing::new(hex(&*raw).into_bytes()))
    }

    fn note(&self, what: &str) {
        eprintln!("ccsd-pg-broker: rotation: {what}");
    }
}

impl ProviderAdapter for PgRotationAdapter {
    fn capabilities(&self, _identity: &str) -> Option<ProviderCapabilities> {
        None
    }

    fn mint(&self, _intent: &MintIntent) -> Result<ProviderGrant, ProviderError> {
        Err(ProviderError::NotIssued)
    }

    fn revoke(&self, _handle: &[u8], _operation_id: &[u8; 16]) -> RevokeOutcome {
        RevokeOutcome::Unsupported
    }

    fn inspect(&self, operation_id: &[u8; 16]) -> InspectOutcome {
        let Ok(mut a) = self.admin() else {
            return InspectOutcome::Unknown;
        };
        let want = hex(operation_id);
        let r = self.rt.block_on(slots(&mut a.pg, &self.cfg));
        self.finish(a);
        match r {
            Ok(s) => match s.iter().find(|s| s.op.as_deref() == Some(want.as_str())) {
                Some(s) => InspectOutcome::Issued {
                    handle: Zeroizing::new(format!("pg-role:{}:{want}", s.name).into_bytes()),
                    provider_expires_at: 0,
                },
                None => InspectOutcome::NotIssued,
            },
            Err(_) => InspectOutcome::Unknown,
        }
    }

    fn stage_rotation(&self, o: &RotationCall) -> StageOutcome {
        let mut a = match self.admin() {
            Ok(a) => a,
            Err(_) => {
                self.note("stage: the admin connection failed before anything was sent");
                return StageOutcome::Failed;
            }
        };
        let r = self.rt.block_on(self.stage_in(&mut a.pg, o));
        self.finish(a);
        match r {
            Ok(Some((digest, secret, shown))) => {
                self.remember(digest, secret);
                StageOutcome::Staged {
                    candidate: digest,
                    secret: shown,
                }
            }
            Ok(None) | Err(QueryErr::Sql(_)) => StageOutcome::Failed,
            Err(QueryErr::Lost) => StageOutcome::Ambiguous,
        }
    }

    fn canary(&self, o: &RotationCall) -> CanaryOutcome {
        #[cfg(feature = "test-defeat-pg-rotation")]
        if self.cfg.defeat == Defeat::CanaryAlwaysPasses {
            return CanaryOutcome::Passed;
        }
        // A broker that restarted lost the candidate: fail, so the job fails
        // and the candidate is retired. Safe, and never a silent pass.
        let Some(secret) = self.recall(&o.candidate) else {
            return CanaryOutcome::Failed;
        };
        let Some((login, password)) = split_login(&secret) else {
            return CanaryOutcome::Failed;
        };
        let deadline = self.deadline();
        let r = self.rt.block_on(async {
            let mut pg = Pg::login(&self.cfg, login, password, deadline).await?;
            pg.query("SELECT 1").await.map_err(|_| ConnErr::Lost)
        });
        match r {
            Ok(rows) if rows == vec![vec![Some("1".to_string())]] => CanaryOutcome::Passed,
            Ok(_) | Err(ConnErr::Refused) => CanaryOutcome::Failed,
            Err(_) => CanaryOutcome::Ambiguous,
        }
    }

    fn retire(&self, o: &RotationCall) -> RevokeOutcome {
        #[cfg(feature = "test-defeat-pg-rotation")]
        if self.cfg.defeat == Defeat::RetireSkipsNologin {
            return RevokeOutcome::Confirmed;
        }
        let a = match self.admin() {
            Ok(a) => a,
            Err(_) => return RevokeOutcome::Pending,
        };
        let mut a = a;
        let r = self.rt.block_on(self.retire_in(&mut a.pg, o));
        self.finish(a);
        if matches!(r, Ok(RetireDone::Residual { sweep: true })) {
            // The temporary membership may still be granted: a new admin
            // connection revokes it. If none opens now, the next one does.
            if let Ok(a) = self.admin() {
                self.finish(a);
            }
        }
        let outcome = match r {
            Ok(RetireDone::Confirmed) => RevokeOutcome::Confirmed,
            Ok(RetireDone::Residual { .. }) => RevokeOutcome::Residual,
            Ok(RetireDone::Stuck) | Err(QueryErr::Sql(_)) => RevokeOutcome::Failed,
            Err(QueryErr::Lost) => RevokeOutcome::Pending,
        };
        if outcome == RevokeOutcome::Confirmed {
            // After a retire the candidate's bytes are no longer needed: the
            // retired role, or the now-old role, must not keep a password here.
            self.forget(&o.candidate);
        }
        outcome
    }
}

enum RetireDone {
    Confirmed,
    /// The read-back still shows a role that can log in.
    Stuck,
    /// The old role is denied and the server did not show zero sessions of it.
    /// `sweep` says the temporary membership may still be granted.
    Residual {
        sweep: bool,
    },
}

type Staged = ([u8; 32], Zeroizing<Vec<u8>>, ccsd_protocol::SecretBytes);

impl PgRotationAdapter {
    async fn stage_in(&self, pg: &mut Pg, o: &RotationCall) -> Result<Option<Staged>, QueryErr> {
        let cfg = &self.cfg;
        let all = slots(pg, cfg).await?;
        // The old role is the one that serves the version core is rotating
        // away from. The candidate is the other role of the pair.
        let Some(old) = all.iter().find(|s| s.version == Some(o.old_version)) else {
            return Ok(None);
        };
        let cand = if old.name == cfg.pair.0 {
            &cfg.pair.1
        } else {
            &cfg.pair.0
        };
        let (Some(password), true) = (self.new_password(), !cand.is_empty()) else {
            return Ok(None);
        };
        let verifier = Zeroizing::new(postgres_protocol::password::scram_sha_256(&password));
        let handle = format!("pg-role:{cand}:{}", hex(&o.operation_id));
        let sql = Zeroizing::new(format!(
            "ALTER ROLE {c} LOGIN PASSWORD {v}; COMMENT ON ROLE {c} IS {t}; GRANT {g} TO {c};",
            c = ident(cand),
            v = lit(&verifier),
            t = lit(&format!(
                "ccsd v{} stage {}",
                o.new_version,
                hex(&o.operation_id)
            )),
            g = ident(&cfg.group),
        ));
        pg.query(&sql).await?;
        let mut secret = Zeroizing::new(Vec::with_capacity(cand.len() + 1 + password.len()));
        secret.extend_from_slice(cand.as_bytes());
        secret.push(b':');
        secret.extend_from_slice(&password);
        let shown = ccsd_protocol::SecretBytes::new(secret.to_vec());
        Ok(Some((handle_digest(handle.as_bytes()), secret, shown)))
    }

    async fn retire_in(&self, pg: &mut Pg, o: &RotationCall) -> Result<RetireDone, QueryErr> {
        let cfg = &self.cfg;
        let (version, what) = match o.target {
            RetireTarget::Old => (o.old_version, "retired"),
            RetireTarget::Candidate => (o.new_version, "cleaned"),
        };
        let all = slots(pg, cfg).await?;
        let Some(role) = all.iter().find(|s| s.version == Some(version)) else {
            // A candidate that was never created is already retired. The old
            // role must exist: its absence is a fault.
            return Ok(match o.target {
                RetireTarget::Candidate => RetireDone::Confirmed,
                RetireTarget::Old => RetireDone::Stuck,
            });
        };
        let name = role.name.clone();
        let op = if o.operation_id == [0; 16] {
            String::new()
        } else {
            hex(&o.operation_id)
        };
        let tag = |what: &str| lit(format!("ccsd v{version} {what} {op}").trim_end());
        // The old role is `retiring` until its sessions are counted as zero.
        let first = match o.target {
            RetireTarget::Old => "retiring",
            RetireTarget::Candidate => what,
        };
        pg.query(&format!(
            "ALTER ROLE {r} NOLOGIN PASSWORD NULL; COMMENT ON ROLE {r} IS {t};",
            r = ident(&name),
            t = tag(first),
        ))
        .await?;
        // Read the server's own state back: the role must no longer log in.
        let again = slots(pg, cfg).await?;
        if again.iter().any(|s| s.name == name && s.can_login) {
            return Ok(RetireDone::Stuck);
        }
        // A candidate whose password this process still holds must be refused.
        if o.target == RetireTarget::Candidate {
            if let Some(secret) = self.recall(&o.candidate) {
                if let Some((login, password)) = split_login(&secret) {
                    let r = Pg::login(cfg, login, password, self.deadline()).await;
                    if !matches!(r, Err(ConnErr::Refused)) {
                        return Ok(RetireDone::Stuck);
                    }
                }
            }
        }
        if o.target == RetireTarget::Old {
            if let Some(residual) = self.end_sessions(pg, &name).await {
                return Ok(residual);
            }
            pg.query(&format!(
                "COMMENT ON ROLE {r} IS {t};",
                r = ident(&name),
                t = tag(what),
            ))
            .await?;
        }
        Ok(RetireDone::Confirmed)
    }

    /// Ends the open sessions of the denied old role. `None` only when the
    /// server's own session list showed zero of them.
    async fn end_sessions(&self, pg: &mut Pg, role: &str) -> Option<RetireDone> {
        #[cfg(feature = "test-defeat-pg-rotation")]
        let skip_signal = self.cfg.defeat == Defeat::RetireSkipsTerminate;
        #[cfg(not(feature = "test-defeat-pg-rotation"))]
        let skip_signal = false;
        let how = Terminate {
            // Half the call's bound, so the answer arrives inside it.
            wait: self.cfg.timeout / 2,
            skip_signal,
            claim_without_recount: false,
        };
        match terminate_role_sessions(pg, role, how).await {
            Ok(TerminateOutcome::Terminated { .. } | TerminateOutcome::NoSessions) => None,
            Ok(other) => {
                self.note(&format!(
                    "retire: sessions of the old role remain: {other:?}"
                ));
                Some(RetireDone::Residual { sweep: false })
            }
            Err(e) => {
                self.note(&format!(
                    "retire: the sessions of the old role could not be ended: {e:?}"
                ));
                Some(RetireDone::Residual { sweep: true })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_vault_entry_splits_at_the_first_colon() {
        assert_eq!(
            split_login(b"app_blue:p:w"),
            Some(("app_blue", &b"p:w"[..]))
        );
        assert_eq!(split_login(b"app_blue:"), None);
        assert_eq!(split_login(b"nocolon"), None);
        assert_eq!(split_login(b"bad name:pw"), None);
        assert_eq!(split_login(b":pw"), None);
        assert_eq!(split_login(b"a\"b:pw"), None);
    }

    #[test]
    fn role_names_are_plain_identifiers() {
        assert!(valid_role_name("app_blue"));
        assert!(valid_role_name("_x1"));
        assert!(!valid_role_name("1x"));
        assert!(!valid_role_name("a-b"));
        assert!(!valid_role_name(""));
        assert!(!valid_role_name(&"a".repeat(64)));
    }

    #[test]
    fn a_tag_names_the_version_and_the_operation() {
        assert_eq!(
            parse_tag("ccsd v3 stage abcd"),
            (Some(3), Some("abcd".into()))
        );
        assert_eq!(parse_tag("ccsd v1 active"), (Some(1), None));
        assert_eq!(parse_tag("ccsd v1 retiring abcd"), (Some(1), None));
        assert_eq!(parse_tag("something else"), (None, None));
        assert_eq!(parse_tag(""), (None, None));
    }

    #[test]
    fn the_coverage_list_names_postgres_and_denies_the_github_app_key() {
        let pg = ROTATION_COVERAGE
            .iter()
            .find(|c| c.0 == "postgres-role-password")
            .unwrap();
        assert!(pg.1 && pg.2 && pg.3);
        let gh = ROTATION_COVERAGE
            .iter()
            .find(|c| c.0 == "github-app-private-key")
            .unwrap();
        assert!(!gh.1 && !gh.2 && !gh.3);
        assert!(gh.4.contains("not rotatable by API"));
    }

    #[test]
    fn the_adr_coverage_table_agrees_with_the_code() {
        let adr = include_str!("../../../docs/adr/0014-postgres-rotation-model.md");
        assert!(adr.contains("Postgres role password (this ADR, `ccsd-pg-broker`) | yes | yes"));
        assert!(adr.contains("GitHub App private key | no | no | no"));
    }
}
