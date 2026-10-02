//! Support-assisted recovery (blueprint AUTH-D-007: "support-assisted recovery requires M-of-N operator approval").
//!
//! A person who has lost the phrase and every device asks support for help. An operator opens a request. Then M
//! different operators must each approve it, and a waiting period must pass, before a single-use grant is filed
//! to enroll a new passkey. The rules that make this safe:
//!
//! - M is at least two, so no operator alone can take over an account.
//! - The operator who opened the request and the person being recovered can never approve it.
//! - Each operator approves once, and only a human with the approval scope counts.
//! - Opening, approving, cancelling, and completing are audited first and refused if the audit cannot be written.
//! - Every enrolled device is told when a request opens, is cancelled, or completes, and the person can cancel at any
//!   time during the wait. The wait is what gives a real owner time to notice and say no.
//! - A request lapses after a window. Completion is one transaction: it revokes every device and files the grant, or
//!   does nothing.

use crate::authenticator::Principal;
use crate::recovery_flow::{file_grant, Devices, FlowError, Grant};
use crate::token::TokenKind;
use melt_core::{ActorKind, AuditEntry, AuditResult};
use melt_data::audit::AuditLog;
use melt_pg::{Connection, PgError, Pool};
use std::sync::Arc;
use std::time::Duration;

pub const SCOPE_REQUEST: &str = "recovery:request";
pub const SCOPE_APPROVE: &str = "recovery:approve";
pub const MAX_WINDOW_SECS: u64 = 30 * 86_400;

pub const SUPPORT_DDL: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS recovery_requests (
        id           UUID PRIMARY KEY,
        user_id      TEXT NOT NULL,
        requested_by TEXT NOT NULL,
        reason       TEXT NOT NULL,
        opened_at    BIGINT NOT NULL,
        expires_at   BIGINT NOT NULL,
        status       TEXT NOT NULL CHECK (status IN ('open', 'completed', 'cancelled')),
        grant_id     UUID
    )",
    "CREATE UNIQUE INDEX IF NOT EXISTS recovery_requests_one_open ON recovery_requests (user_id) WHERE status = 'open'",
    "CREATE TABLE IF NOT EXISTS recovery_approvals (
        request_id  UUID NOT NULL REFERENCES recovery_requests (id),
        operator    TEXT NOT NULL,
        approved_at BIGINT NOT NULL,
        PRIMARY KEY (request_id, operator)
    )",
];

pub fn apply(admin: &mut Connection) -> Result<(), PgError> {
    for sql in SUPPORT_DDL {
        admin.batch_execute(sql)?;
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub state: String,
    pub approvals: u32,
    pub required: u32,
    pub opened_at: u64,
    pub expires_at: u64,
    /// The first moment a grant may be filed, if enough operators have approved by then.
    pub ready_at: u64,
}

type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

/// user, requested_by, opened_at, expires_at, status.
type RequestRow = (String, String, u64, u64, String);

pub struct SupportRecovery {
    pool: Pool,
    audit: Arc<AuditLog>,
    devices: Arc<dyn Devices>,
    required: u32,
    window: u64,
    delay: u64,
    clock: Clock,
    wait: Duration,
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl SupportRecovery {
    /// `required` operators must approve, and `delay_secs` must pass after the request opens. The request lapses after
    /// `window_secs`, which must be longer than the delay.
    pub fn new(
        pool: Pool,
        audit: Arc<AuditLog>,
        devices: Arc<dyn Devices>,
        required: u32,
        window_secs: u64,
        delay_secs: u64,
    ) -> Result<SupportRecovery, FlowError> {
        if required < 2 {
            return Err(FlowError::Weak("support recovery needs at least two approvers, so no one operator can take an account"));
        }
        if window_secs <= delay_secs || window_secs > MAX_WINDOW_SECS {
            return Err(FlowError::Weak(
                "the window must be longer than the wait and at most 30 days",
            ));
        }
        Ok(SupportRecovery {
            pool,
            audit,
            devices,
            required,
            window: window_secs,
            delay: delay_secs,
            clock: Arc::new(now_secs),
            wait: Duration::from_secs(5),
        })
    }

    pub fn with_clock(
        mut self,
        clock: impl Fn() -> u64 + Send + Sync + 'static,
    ) -> SupportRecovery {
        self.clock = Arc::new(clock);
        self
    }

    fn audit_entry(
        &self,
        action: &str,
        actor: &str,
        user_id: &str,
        result: AuditResult,
        note: Option<String>,
    ) -> Result<(), FlowError> {
        self.audit
            .record(&AuditEntry {
                action: action.into(),
                actor_id: actor.into(),
                actor_kind: ActorKind::User,
                resource_type: "recovery".into(),
                resource_id: user_id.into(),
                result,
                justification: note,
                on_behalf_of: None,
            })
            .map_err(FlowError::AuditUnavailable)
    }

    fn require(who: &Principal, scope: &'static str) -> Result<(), FlowError> {
        if who.kind != TokenKind::User || who.twin.is_some() {
            return Err(FlowError::Forbidden(
                "only a person may take part in support recovery",
            ));
        }
        if !who.has_scope(scope) {
            return Err(FlowError::Forbidden("missing recovery scope"));
        }
        Ok(())
    }

    /// Tell every enrolled device. A device that cannot be reached is audited and does not stop anything.
    fn notify_all(&self, user_id: &str, message: &str) {
        let devices = self.devices.enrolled(user_id).unwrap_or_default();
        for d in devices {
            if self.devices.notify(&d, message).is_err() {
                let _ = self.audit_entry(
                    "recovery.support.notify_failed",
                    "system",
                    user_id,
                    AuditResult::Denied,
                    Some(format!("device {d}")),
                );
            }
        }
    }

    /// An operator opens a request for `user_id`. Returns its id.
    pub fn open(&self, who: &Principal, user_id: &str, reason: &str) -> Result<String, FlowError> {
        Self::require(who, SCOPE_REQUEST)?;
        if who.sub == user_id {
            return Err(FlowError::Forbidden(
                "an operator cannot open a request for their own account",
            ));
        }
        if user_id.is_empty() || reason.trim().is_empty() || reason.len() > 500 {
            return Err(FlowError::Weak(
                "a request needs a user and a reason of up to 500 characters",
            ));
        }
        self.audit_entry(
            "recovery.support.opened",
            &who.sub,
            user_id,
            AuditResult::Allowed,
            Some(reason.to_string()),
        )?;
        let id = uuid::Uuid::new_v4().to_string();
        let now = (self.clock)();
        let inserted = self.pool.get(self.wait)?.query(
            "insert into recovery_requests (id, user_id, requested_by, reason, opened_at, expires_at, status) values ($1::uuid, $2, $3, $4, $5::bigint, $6::bigint, 'open') on conflict do nothing",
            &[Some(&id), Some(user_id), Some(&who.sub), Some(reason), Some(&now.to_string()), Some(&(now + self.window).to_string())],
        )?;
        if inserted.affected() != Some(1) {
            return Err(FlowError::Weak("a request is already open for this user"));
        }
        self.notify_all(
            user_id,
            "Support opened an account recovery request for you. If you did not ask for it, cancel it now.",
        );
        Ok(id)
    }

    fn load(&self, id: &str) -> Result<Option<RequestRow>, FlowError> {
        let r = self.pool.get(self.wait)?.query(
            "select user_id, requested_by, opened_at::text, expires_at::text, status from recovery_requests where id = $1::uuid",
            &[Some(id)],
        )?;
        Ok(r.rows.first().map(|row| {
            let text = |i: usize| row[i].clone().unwrap_or_default();
            let num = |i: usize| {
                row[i]
                    .as_deref()
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0)
            };
            (text(0), text(1), num(2), num(3), text(4))
        }))
    }

    pub fn status(&self, id: &str) -> Result<Option<Status>, FlowError> {
        let Some((_, _, opened_at, expires_at, state)) = self.load(id)? else {
            return Ok(None);
        };
        let n = self.pool.get(self.wait)?.query(
            "select count(*)::text from recovery_approvals where request_id = $1::uuid",
            &[Some(id)],
        )?;
        let approvals = n.rows[0][0]
            .as_deref()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        Ok(Some(Status {
            state,
            approvals,
            required: self.required,
            opened_at,
            expires_at,
            ready_at: opened_at + self.delay,
        }))
    }

    /// An operator approves. If that was the last approval needed and the wait is over, the grant comes back.
    pub fn approve(&self, who: &Principal, id: &str) -> Result<(Status, Option<Grant>), FlowError> {
        Self::require(who, SCOPE_APPROVE)?;
        let (user_id, requested_by, _, expires_at, state) =
            self.load(id)?.ok_or(FlowError::Weak("no such request"))?;
        let now = (self.clock)();
        if state != "open" || now >= expires_at {
            return Err(FlowError::Weak("the request is not open"));
        }
        if who.sub == requested_by || who.sub == user_id {
            return Err(FlowError::Forbidden("the operator who opened a request and the person being recovered cannot approve it"));
        }
        self.audit_entry(
            "recovery.support.approved",
            &who.sub,
            &user_id,
            AuditResult::Allowed,
            Some(format!("request {id}")),
        )?;
        let stored = self.pool.get(self.wait)?.query(
            "insert into recovery_approvals (request_id, operator, approved_at) values ($1::uuid, $2, $3::bigint) on conflict do nothing",
            &[Some(id), Some(&who.sub), Some(&now.to_string())],
        )?;
        // A repeat approval adds nothing, and it still tries to finish. If an earlier call stored the approval and then
        // failed in `finish`, a retry must not be locked out as "already approved".
        let _repeat = stored.affected() != Some(1);
        let grant = self.finish(id)?;
        let status = self.status(id)?.ok_or(FlowError::Weak("no such request"))?;
        Ok((status, grant))
    }

    /// File the grant if enough operators approved and the wait is over. Safe to call at any time and from any process:
    /// it does nothing until the request is ready, and it files a grant exactly once.
    pub fn finish(&self, id: &str) -> Result<Option<Grant>, FlowError> {
        let Some((user_id, _, opened_at, expires_at, state)) = self.load(id)? else {
            return Ok(None);
        };
        let now = (self.clock)();
        if state != "open" || now >= expires_at || now < opened_at + self.delay {
            return Ok(None);
        }
        let n = self.pool.get(self.wait)?.query(
            "select count(*)::text from recovery_approvals where request_id = $1::uuid",
            &[Some(id)],
        )?;
        let approvals: u32 = n.rows[0][0]
            .as_deref()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        if approvals < self.required {
            return Ok(None);
        }
        // Ready to complete. This entry says the attempt started. The outcome is recorded below, so racing callers
        // that lose the claim do not leave a "completed" row for a grant they did not file.
        self.audit_entry(
            "recovery.support.completing",
            "system",
            &user_id,
            AuditResult::Allowed,
            Some(format!("request {id}")),
        )?;
        let mut c = self.pool.get(self.wait)?;
        c.batch_execute("begin")?;
        let outcome = (|| -> Result<Option<Grant>, FlowError> {
            let claimed = c.query(
                "update recovery_requests set status = 'completed' where id = $1::uuid and status = 'open' and expires_at > $2::bigint",
                &[Some(id), Some(&now.to_string())],
            )?;
            if claimed.affected() != Some(1) {
                let _ = self.audit_entry(
                    "recovery.support.completed",
                    "system",
                    &user_id,
                    AuditResult::Denied,
                    Some(format!("request {id}: another caller completed it first")),
                );
                return Ok(None);
            }
            let devices = self
                .devices
                .enrolled(&user_id)
                .map_err(FlowError::Devices)?;
            self.devices
                .revoke_all(&user_id)
                .map_err(FlowError::Devices)?;
            let grant = file_grant(&mut c, &user_id, now)?;
            c.query(
                "update recovery_requests set grant_id = $2::uuid where id = $1::uuid",
                &[Some(id), Some(&grant.id)],
            )?;
            // The old recovery shard must not outlive the recovery: whoever holds the lost phrase could otherwise
            // take the account later. The person enrolls a new one after signing in with the grant.
            c.query(
                "delete from recovery_shards where user_id = $1",
                &[Some(&user_id)],
            )?;
            self.audit_entry(
                "recovery.support.completed",
                "system",
                &user_id,
                AuditResult::Allowed,
                Some(format!("request {id}, grant {}", grant.id)),
            )?;
            for d in &devices {
                if self
                    .devices
                    .notify(d, "Account recovery was completed by support and all devices were removed. If this was not you, contact your administrator now.")
                    .is_err()
                {
                    let _ = self.audit_entry("recovery.support.notify_failed", "system", &user_id, AuditResult::Denied, Some(format!("device {d}")));
                }
            }
            Ok(Some(grant))
        })();
        match &outcome {
            Ok(_) => {
                if let Err(e) = c.batch_execute("commit") {
                    let _ = c.batch_execute("rollback");
                    return Err(e.into());
                }
            }
            Err(_) => {
                let _ = c.batch_execute("rollback");
            }
        }
        outcome
    }

    /// The person being recovered, or an operator with the approval scope, cancels an open request.
    /// True if it was open and is now cancelled.
    pub fn cancel(&self, who: &Principal, id: &str) -> Result<bool, FlowError> {
        if who.kind != TokenKind::User {
            return Err(FlowError::Forbidden(
                "only a person may cancel a recovery request",
            ));
        }
        let Some((user_id, _, _, _, state)) = self.load(id)? else {
            return Ok(false);
        };
        if who.sub != user_id && !who.has_scope(SCOPE_APPROVE) {
            return Err(FlowError::Forbidden(
                "only the person being recovered or an approver may cancel",
            ));
        }
        if state != "open" {
            return Ok(false);
        }
        self.audit_entry(
            "recovery.support.cancelled",
            &who.sub,
            &user_id,
            AuditResult::Allowed,
            Some(format!("request {id}")),
        )?;
        let r = self.pool.get(self.wait)?.query(
            "update recovery_requests set status = 'cancelled' where id = $1::uuid and status = 'open'",
            &[Some(id)],
        )?;
        let cancelled = r.affected() == Some(1);
        if cancelled {
            self.notify_all(&user_id, "The account recovery request was cancelled.");
        }
        Ok(cancelled)
    }
}
