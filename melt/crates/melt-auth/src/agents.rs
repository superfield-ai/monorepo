//! The agent registry and issuance path (blueprint AUTH-D-003, AUTH-A-003, AUTH-C-008, AUTH-C-009, AUTH-C-010, AUTH-C-022, AUTH-X-003, AUTH-X-007).
//!
//! Only a human can register an agent, change what it may do, disable it, or mint it a token. An agent
//! principal can do none of these, so an agent cannot enlarge itself or create another agent. A human cannot
//! hand out scopes they do not hold themselves, so registering an agent is never a way around a permission.
//!
//! Every mutation writes an audit entry first and is refused if it cannot. Changing an agent's scopes or
//! disabling it revokes every token it has outstanding, at once. Each agent has its own id and its own tokens,
//! so agents never share credentials.

use crate::authenticator::{AuthError, Principal, RevocationStore};
use crate::token::{
    valid_scope, Claims, IssueRequest, Issuer, TokenError, TokenKind, CLOCK_SKEW_SECS, MAX_SCOPES,
};
use melt_core::{ActorKind, AuditEntry, AuditResult};
use melt_data::audit::{AuditError, AuditLog};
use melt_pg::{PgError, Pool};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

pub const SCOPE_WRITE: &str = "agent-registry:write";
pub const SCOPE_ISSUE: &str = "agent-registry:issue";

pub const AGENT_DDL: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS agents (
        id          UUID PRIMARY KEY,
        name        TEXT NOT NULL,
        scopes      TEXT[] NOT NULL,
        status      TEXT NOT NULL CHECK (status IN ('active', 'disabled')),
        created_by  TEXT NOT NULL,
        created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
        updated_at  TIMESTAMPTZ NOT NULL DEFAULT now()
    )",
    "CREATE TABLE IF NOT EXISTS agent_tokens (
        jti        UUID PRIMARY KEY,
        agent_id   UUID NOT NULL REFERENCES agents (id),
        expires_at BIGINT NOT NULL
    )",
    "CREATE INDEX IF NOT EXISTS agent_tokens_agent ON agent_tokens (agent_id, expires_at)",
];

pub fn apply(admin: &mut melt_pg::Connection) -> Result<(), PgError> {
    for sql in AGENT_DDL {
        admin.batch_execute(sql)?;
    }
    Ok(())
}

#[derive(Debug)]
pub enum AgentError {
    /// The caller may not do this. The reason is for logs, not for the caller.
    Forbidden(&'static str),
    NotFound,
    Disabled,
    Invalid(&'static str),
    Pg(PgError),
    /// The audit entry could not be written, so nothing was done.
    AuditUnavailable(AuditError),
    Token(TokenError),
}

impl fmt::Display for AgentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AgentError::Forbidden(_) => write!(f, "forbidden"),
            AgentError::NotFound => write!(f, "agent not found"),
            AgentError::Disabled => write!(f, "agent is disabled"),
            AgentError::Invalid(m) => write!(f, "{m}"),
            AgentError::Pg(e) => write!(f, "{e}"),
            AgentError::AuditUnavailable(e) => {
                write!(f, "refused because it could not be audited: {e}")
            }
            AgentError::Token(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for AgentError {}

impl From<PgError> for AgentError {
    fn from(e: PgError) -> Self {
        AgentError::Pg(e)
    }
}

impl From<AuthError> for AgentError {
    fn from(e: AuthError) -> Self {
        match e {
            AuthError::StoreUnavailable(p) => AgentError::Pg(p),
            _ => AgentError::Forbidden("authentication"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Agent {
    pub id: String,
    pub name: String,
    pub scopes: Vec<String>,
    pub active: bool,
    pub created_by: String,
}

type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

pub struct AgentRegistry {
    pool: Pool,
    audit: Arc<AuditLog>,
    issuer: Arc<Issuer>,
    revocations: RevocationStore,
    clock: Clock,
    wait: Duration,
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn check_scopes(scopes: &[&str]) -> Result<(), AgentError> {
    if scopes.len() > MAX_SCOPES || !scopes.iter().all(|s| valid_scope(s)) {
        return Err(AgentError::Invalid(
            "scopes must be short strings of letters, digits, and : . _ - *",
        ));
    }
    Ok(())
}

impl AgentRegistry {
    /// `pool` connects as the app role to the app database. `revocations` uses the same database.
    pub fn new(
        pool: Pool,
        revocations: RevocationStore,
        audit: Arc<AuditLog>,
        issuer: Arc<Issuer>,
    ) -> AgentRegistry {
        AgentRegistry {
            pool,
            audit,
            issuer,
            revocations,
            clock: Arc::new(now_secs),
            wait: Duration::from_secs(5),
        }
    }

    pub fn with_clock(mut self, clock: impl Fn() -> u64 + Send + Sync + 'static) -> AgentRegistry {
        self.clock = Arc::new(clock);
        self
    }

    /// The caller must be a human with the given scope. An agent, worker, or delegated principal never qualifies.
    fn require_human(who: &Principal, scope: &'static str) -> Result<(), AgentError> {
        if who.kind != TokenKind::User || who.twin.is_some() {
            return Err(AgentError::Forbidden("only a human may manage agents"));
        }
        if !who.has_scope(scope) {
            return Err(AgentError::Forbidden("missing agent registry scope"));
        }
        Ok(())
    }

    /// A human may grant an agent only scopes they hold themselves.
    fn require_covers(who: &Principal, scopes: &[&str]) -> Result<(), AgentError> {
        if scopes.iter().all(|s| who.has_scope(s)) {
            Ok(())
        } else {
            Err(AgentError::Forbidden(
                "cannot grant a scope the caller does not hold",
            ))
        }
    }

    fn audit_first(&self, who: &Principal, action: &str, agent_id: &str) -> Result<(), AgentError> {
        self.audit
            .record(&AuditEntry {
                action: action.into(),
                actor_id: who.sub.clone(),
                actor_kind: ActorKind::User,
                resource_type: "agent".into(),
                resource_id: agent_id.into(),
                result: AuditResult::Allowed,
                justification: None,
                on_behalf_of: None,
            })
            .map_err(AgentError::AuditUnavailable)
    }

    /// Register a new agent. Returns its id.
    pub fn register(
        &self,
        who: &Principal,
        name: &str,
        scopes: &[&str],
    ) -> Result<String, AgentError> {
        Self::require_human(who, SCOPE_WRITE)?;
        if name.is_empty() || name.len() > 128 {
            return Err(AgentError::Invalid(
                "agent name must be 1 to 128 characters",
            ));
        }
        check_scopes(scopes)?;
        Self::require_covers(who, scopes)?;
        let id = uuid::Uuid::new_v4().to_string();
        self.audit_first(who, "agent.register", &id)?;
        let list = scopes_json(scopes);
        self.pool.get(self.wait)?.query(
            "insert into agents (id, name, scopes, status, created_by) values ($1::uuid, $2, array(select jsonb_array_elements_text($3::jsonb)), 'active', $4)",
            &[Some(&id), Some(name), Some(&list), Some(&who.sub)],
        )?;
        Ok(id)
    }

    pub fn get(&self, agent_id: &str) -> Result<Option<Agent>, AgentError> {
        let r = self.pool.get(self.wait)?.query("select id::text, name, to_jsonb(scopes)::text, status, created_by from agents where id = $1::uuid", &[Some(agent_id)])?;
        let Some(row) = r.rows.first() else {
            return Ok(None);
        };
        let text = |i: usize| row[i].clone().ok_or(AgentError::Invalid("null column"));
        let scopes: Vec<String> = serde_json::from_str(&text(2)?)
            .map_err(|_| AgentError::Invalid("bad scopes column"))?;
        Ok(Some(Agent {
            id: text(0)?,
            name: text(1)?,
            scopes,
            active: text(3)? == "active",
            created_by: text(4)?,
        }))
    }

    /// Mint a token for an agent, carrying the scopes it is registered with right now. Capped at 24 hours,
    /// so an agent must be re-issued daily (AUTH-C-010, AUTH-C-027).
    pub fn issue_token(
        &self,
        who: &Principal,
        agent_id: &str,
        ttl_secs: u64,
    ) -> Result<(String, Claims), AgentError> {
        Self::require_human(who, SCOPE_ISSUE)?;
        let mut conn = self.pool.get(self.wait)?;
        conn.batch_execute("begin")?;
        let agent = conn.query("select id::text, name, to_jsonb(scopes)::text, status, created_by from agents where id = $1::uuid for update", &[Some(agent_id)])?;
        let Some(row) = agent.rows.first() else {
            return Err(AgentError::NotFound);
        };
        let scopes: Vec<String> = serde_json::from_str(
            row[2]
                .as_deref()
                .ok_or(AgentError::Invalid("bad scopes column"))?,
        )
        .map_err(|_| AgentError::Invalid("bad scopes column"))?;
        let agent = Agent {
            id: agent_id.into(),
            name: row[1].clone().unwrap_or_default(),
            scopes,
            active: row[3].as_deref() == Some("active"),
            created_by: row[4].clone().unwrap_or_default(),
        };
        if !agent.active {
            return Err(AgentError::Disabled);
        }
        // Even at issue, the human may only pass on what they hold.
        let scope_refs: Vec<&str> = agent.scopes.iter().map(String::as_str).collect();
        Self::require_covers(who, &scope_refs)?;
        self.audit_first(who, "agent.issue", agent_id)?;
        let now = (self.clock)();
        let (token, claims) = self
            .issuer
            .issue(
                &IssueRequest::new(TokenKind::Agent, &agent.id, ttl_secs, now).scopes(&scope_refs),
            )
            .map_err(AgentError::Token)?;
        let exp = claims.exp.to_string();
        conn.query("insert into agent_tokens (jti, agent_id, expires_at) values ($1::uuid, $2::uuid, $3::bigint)", &[Some(&claims.jti), Some(&agent.id), Some(&exp)])?;
        conn.batch_execute("commit")?;
        Ok((token, claims))
    }

    /// Revoke every unexpired token the agent holds. Returns how many rows were added.
    fn revoke_all(
        &self,
        conn: &mut melt_pg::Connection,
        agent_id: &str,
        reason: &str,
    ) -> Result<usize, AgentError> {
        // A verifier whose clock runs behind still accepts a token for `CLOCK_SKEW_SECS` past its expiry, so those
        // tokens are revoked too.
        let now = (self.clock)().saturating_sub(CLOCK_SKEW_SECS).to_string();
        let r = conn.query(
            "insert into revoked_tokens (jti, expires_at, reason) select jti, expires_at, $2 from agent_tokens where agent_id = $1::uuid and expires_at > $3::bigint on conflict (jti) do nothing",
            &[Some(agent_id), Some(reason), Some(&now)],
        )?;
        Ok(r.affected().unwrap_or(0) as usize)
    }

    /// Change what an agent may do. Every token it holds is revoked first-class with the change, so the agent
    /// must be issued a new token to act under its new scopes (AUTH-C-022).
    pub fn update_scopes(
        &self,
        who: &Principal,
        agent_id: &str,
        scopes: &[&str],
    ) -> Result<(), AgentError> {
        Self::require_human(who, SCOPE_WRITE)?;
        check_scopes(scopes)?;
        Self::require_covers(who, scopes)?;
        let agent = self.get(agent_id)?.ok_or(AgentError::NotFound)?;
        self.audit_first(who, "agent.update_scopes", &agent.id)?;
        let list = scopes_json(scopes);
        let mut conn = self.pool.get(self.wait)?;
        conn.batch_execute("begin")?;
        let locked = conn.query(
            "select id from agents where id = $1::uuid for update",
            &[Some(agent_id)],
        )?;
        if locked.rows.is_empty() {
            return Err(AgentError::NotFound);
        }
        conn.query("update agents set scopes = array(select jsonb_array_elements_text($2::jsonb)), updated_at = now() where id = $1::uuid", &[Some(agent_id), Some(&list)])?;
        self.revoke_all(&mut conn, agent_id, "scopes changed")?;
        conn.batch_execute("commit")?;
        Ok(())
    }

    /// Remove token rows that no verifier can still accept. Returns how many. Run it from the maintenance job, `purge::run`.
    pub fn purge_expired(&self, now: u64) -> Result<usize, AgentError> {
        let cutoff = now.saturating_sub(CLOCK_SKEW_SECS).to_string();
        Ok(self
            .pool
            .get(self.wait)?
            .query(
                "delete from agent_tokens where expires_at < $1::bigint",
                &[Some(&cutoff)],
            )?
            .affected()
            .unwrap_or(0) as usize)
    }

    /// Turn an agent off and revoke its tokens. There is no way to turn it back on: register a new agent.
    pub fn disable(&self, who: &Principal, agent_id: &str) -> Result<(), AgentError> {
        Self::require_human(who, SCOPE_WRITE)?;
        self.get(agent_id)?.ok_or(AgentError::NotFound)?;
        self.audit_first(who, "agent.disable", agent_id)?;
        let mut conn = self.pool.get(self.wait)?;
        conn.batch_execute("begin")?;
        let locked = conn.query(
            "select id from agents where id = $1::uuid for update",
            &[Some(agent_id)],
        )?;
        if locked.rows.is_empty() {
            return Err(AgentError::NotFound);
        }
        conn.query(
            "update agents set status = 'disabled', updated_at = now() where id = $1::uuid",
            &[Some(agent_id)],
        )?;
        self.revoke_all(&mut conn, agent_id, "agent disabled")?;
        conn.batch_execute("commit")?;
        Ok(())
    }

    pub fn revocations(&self) -> &RevocationStore {
        &self.revocations
    }
}

fn scopes_json(scopes: &[&str]) -> String {
    serde_json::Value::Array(
        scopes
            .iter()
            .map(|s| serde_json::Value::String((*s).to_string()))
            .collect(),
    )
    .to_string()
}
