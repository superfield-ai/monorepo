//! The repository registry, in Postgres through `melt-pg`. The schema comes from the seed.

use std::sync::Mutex;
use std::time::Duration;

use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection, PgError};

use crate::pairing::State;
use crate::seed::{recorded_version, SCHEMA_VERSION};

/// Connection settings from `PLATFORM_DB_*`. All five must be present, or the registry is off.
pub fn options_from_env() -> Option<ConnectOptions> {
    let get = |k: &str| std::env::var(k).ok();
    Some(ConnectOptions {
        host: get("PLATFORM_DB_HOST")?,
        port: get("PLATFORM_DB_PORT")?.parse().ok()?,
        user: get("PLATFORM_DB_USER")?,
        password: Redacted::new(get("PLATFORM_DB_PASSWORD")?),
        database: get("PLATFORM_DB_NAME")?,
        timeout: Some(Duration::from_secs(30)),
    })
}

pub struct Registry {
    opts: ConnectOptions,
    conn: Mutex<Option<Connection>>,
}

impl Registry {
    /// Connect and check the schema version. Refuses to run against a database that was not
    /// seeded, or that was seeded by a different version of the source.
    pub fn open(opts: ConnectOptions) -> Result<Registry, String> {
        let mut conn =
            Connection::connect(&opts).map_err(|e| format!("registry connect: {e:?}"))?;
        match recorded_version(&mut conn).map_err(|e| format!("registry version check: {e:?}"))? {
            Some(v) if v == SCHEMA_VERSION => {}
            Some(v) => {
                return Err(format!(
                    "database schema version {v} does not match source version {SCHEMA_VERSION}"
                ))
            }
            None => return Err("database is not seeded. Run `superfield-platform seed`".into()),
        }
        Ok(Registry {
            opts,
            conn: Mutex::new(Some(conn)),
        })
    }

    fn with<T>(&self, f: impl FnOnce(&mut Connection) -> Result<T, PgError>) -> Result<T, PgError> {
        let mut slot = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        if slot.as_ref().is_none_or(|c| c.is_broken()) {
            *slot = Some(Connection::connect(&self.opts)?);
        }
        f(slot.as_mut().expect("connection was just set"))
    }

    /// True when the repository was new, false when it already existed.
    pub fn register(&self, owner: &str, name: &str) -> Result<bool, PgError> {
        self.with(|c| {
            let r = c.query(
                "insert into repos (owner, name) values ($1, $2) on conflict do nothing",
                &[Some(owner), Some(name)],
            )?;
            Ok(r.affected() == Some(1))
        })
    }

    pub fn unregister(&self, owner: &str, name: &str) -> Result<(), PgError> {
        self.with(|c| {
            c.query(
                "delete from repos where owner = $1 and name = $2",
                &[Some(owner), Some(name)],
            )
            .map(|_| ())
        })
    }

    /// Register a pairing address. The first insert wins, so a stored expiry never moves.
    pub fn register_pairing(
        &self,
        address: &str,
        public_key: &str,
        expires_at: u64,
        now: u64,
    ) -> Result<State, PgError> {
        let exp = expires_at.to_string();
        let created = self.with(|c| {
            c.query(
                "insert into pairings (address, public_key, expires_at) values ($1, $2, $3::bigint) on conflict do nothing",
                &[Some(address), Some(public_key), Some(&exp)],
            )
        })?;
        if created.affected() == Some(1) {
            return Ok(State::Created(expires_at));
        }
        self.lookup_pairing(address, now)
    }

    pub fn lookup_pairing(&self, address: &str, now: u64) -> Result<State, PgError> {
        self.with(|c| {
            let r = c.query(
                "select expires_at, revoked_at is not null from pairings where address = $1",
                &[Some(address)],
            )?;
            Ok(match r.rows.first() {
                None => State::Unknown,
                Some(row) if row[1].as_deref() == Some("t") => State::Revoked,
                Some(row) => State::of(
                    row[0].as_deref().and_then(|v| v.parse().ok()).unwrap_or(0),
                    now,
                ),
            })
        })
    }

    /// Whether an address can still be claimed: live and not yet claimed by anyone.
    pub fn claimable(&self, address: &str, now: u64) -> Result<Claimable, PgError> {
        self.with(|c| {
            let r = c.query(
                "select expires_at, claimed_by is not null from pairings where address = $1",
                &[Some(address)],
            )?;
            let Some(row) = r.rows.first() else {
                return Ok(Claimable::Unknown);
            };
            if row[1].as_deref() == Some("t") {
                return Ok(Claimable::Claimed);
            }
            let expires_at: u64 = row[0].as_deref().and_then(|v| v.parse().ok()).unwrap_or(0);
            Ok(if now >= expires_at {
                Claimable::Expired
            } else {
                Claimable::Yes
            })
        })
    }

    /// Remember which address and key a claim challenge is for.
    pub fn record_claim(
        &self,
        claim_id: &str,
        address: &str,
        public_key: &str,
    ) -> Result<(), PgError> {
        self.with(|c| {
            c.query(
                "insert into claims (claim_id, pairing_address, public_key) values ($1::uuid, $2, $3)",
                &[Some(claim_id), Some(address), Some(public_key)],
            )
            .map(|_| ())
        })
    }

    /// The address and key a claim challenge was issued for.
    pub fn claim_target(&self, claim_id: &str) -> Result<Option<(String, String)>, PgError> {
        self.with(|c| {
            let r = c.query(
                "select pairing_address, public_key from claims where claim_id = $1::uuid",
                &[Some(claim_id)],
            )?;
            Ok(r.rows
                .first()
                .and_then(|row| Some((row[0].clone()?, row[1].clone()?))))
        })
    }

    /// Bind the address to a new agent, in one statement: the address must still be live and unclaimed.
    /// Returns the agent ID, or why it could not be bound.
    pub fn complete_claim(
        &self,
        agent_id: &str,
        address: &str,
        public_key: &str,
        now: u64,
    ) -> Result<ClaimOutcome, PgError> {
        let n = now.to_string();
        let bound = self.with(|c| {
            c.query(
                "with p as (
                    update pairings set claimed_by = $1::uuid, claimed_at = now()
                    where address = $2 and claimed_by is null and expires_at > $4::bigint
                    and not exists (select 1 from agents where public_key = $3)
                    returning address
                )
                insert into agents (agent_id, public_key, pairing_address)
                select $1::uuid, $3, address from p
                returning agent_id",
                &[Some(agent_id), Some(address), Some(public_key), Some(&n)],
            )
        })?;
        if !bound.rows.is_empty() {
            return Ok(ClaimOutcome::Claimed(agent_id.to_string()));
        }
        // Why not: the same key already holds it, another key does, or it expired.
        let holder = self.with(|c| {
            c.query(
                "select agent_id::text, public_key, pairing_address from agents where pairing_address = $1 or public_key = $2",
                &[Some(address), Some(public_key)],
            )
        })?;
        if let Some(row) = holder.rows.first() {
            let id = row[0].clone().unwrap_or_default();
            return Ok(
                if row[1].as_deref() == Some(public_key) && row[2].as_deref() == Some(address) {
                    ClaimOutcome::AlreadyYours(id)
                } else {
                    ClaimOutcome::Conflict
                },
            );
        }
        Ok(ClaimOutcome::Expired)
    }

    /// The agent that holds `public_key`.
    pub fn agent_by_key(&self, public_key: &str) -> Result<Option<String>, PgError> {
        self.with(|c| {
            let r = c.query(
                "select agent_id::text from agents where public_key = $1",
                &[Some(public_key)],
            )?;
            Ok(r.rows.first().and_then(|row| row[0].clone()))
        })
    }

    /// `(pairing_address, public_key, created_at)` for an agent.
    pub fn agent(&self, agent_id: &str) -> Result<Option<(String, String, String)>, PgError> {
        if uuid_shape(agent_id).is_none() {
            return Ok(None);
        }
        self.with(|c| {
            let r = c.query(
                "select pairing_address, public_key, to_char(created_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') from agents where agent_id = $1::uuid",
                &[Some(agent_id)],
            )?;
            Ok(r.rows
                .first()
                .and_then(|row| Some((row[0].clone()?, row[1].clone()?, row[2].clone()?))))
        })
    }

    /// Remember which pairing address a browser-session challenge is for.
    pub fn record_browser_challenge(
        &self,
        challenge_id: &str,
        address: &str,
    ) -> Result<(), PgError> {
        self.with(|c| {
            c.query(
                "insert into browser_challenges (challenge_id, pairing_address) values ($1::uuid, $2)",
                &[Some(challenge_id), Some(address)],
            )
            .map(|_| ())
        })
    }

    /// The pairing address a browser-session challenge was issued for.
    pub fn browser_challenge_target(&self, challenge_id: &str) -> Result<Option<String>, PgError> {
        self.with(|c| {
            let r = c.query(
                "select pairing_address from browser_challenges where challenge_id = $1::uuid",
                &[Some(challenge_id)],
            )?;
            Ok(r.rows.first().and_then(|row| row[0].clone()))
        })
    }

    /// The agent whose current pairing address this is, when the address is not revoked. That agent's
    /// billing role belongs to the browser that registered the address.
    pub fn agent_at_address(&self, address: &str) -> Result<Option<String>, PgError> {
        self.with(|c| {
            let r = c.query(
                "select a.agent_id::text from agents a join pairings p on p.address = a.pairing_address
                 where a.pairing_address = $1 and p.revoked_at is null",
                &[Some(address)],
            )?;
            Ok(r.rows.first().and_then(|row| row[0].clone()))
        })
    }

    /// Remember which agent, address, and key a recovery challenge is for.
    pub fn record_recovery(
        &self,
        challenge_id: &str,
        agent_id: &str,
        address: &str,
        public_key: &str,
    ) -> Result<(), PgError> {
        self.with(|c| {
            c.query(
                "insert into recoveries (challenge_id, agent_id, pairing_address, public_key) values ($1::uuid, $2::uuid, $3, $4)",
                &[Some(challenge_id), Some(agent_id), Some(address), Some(public_key)],
            )
            .map(|_| ())
        })
    }

    /// `(agent_id, new_address, public_key, completed_previous_address)` for a recovery challenge.
    pub fn recovery_target(&self, challenge_id: &str) -> Result<Option<RecoveryTarget>, PgError> {
        self.with(|c| {
            let r = c.query(
                "select agent_id::text, pairing_address, public_key, previous_address from recoveries where challenge_id = $1::uuid",
                &[Some(challenge_id)],
            )?;
            Ok(r.rows.first().and_then(|row| {
                Some(RecoveryTarget {
                    agent_id: row[0].clone()?,
                    address: row[1].clone()?,
                    public_key: row[2].clone()?,
                    revoked: row[3].clone(),
                })
            }))
        })
    }

    /// Move an agent to a new pairing address and revoke its old one, in one statement. The new address
    /// must be live, unclaimed, and unrevoked, and the agent must still hold `public_key`. The agent row is
    /// locked first, so two recoveries of one agent run one after the other.
    pub fn complete_recovery(
        &self,
        challenge_id: &str,
        t: &RecoveryTarget,
        now: u64,
    ) -> Result<RecoveryOutcome, PgError> {
        let n = now.to_string();
        let r = self.with(|c| {
            c.query(
                "with old as (
                    select pairing_address as address from agents
                    where agent_id = $1::uuid and public_key = $3 for update
                ), p as (
                    update pairings set claimed_by = $1::uuid, claimed_at = now()
                    where address = $2 and claimed_by is null and revoked_at is null
                    and expires_at > $4::bigint and exists (select 1 from old)
                    returning address
                ), a as (
                    update agents set pairing_address = (select address from p)
                    where agent_id = $1::uuid and exists (select 1 from p)
                    returning agent_id
                ), r as (
                    update pairings set revoked_at = now()
                    where address = (select address from old) and exists (select 1 from a)
                    returning address
                ), rec as (
                    update recoveries set completed_at = now(), previous_address = (select address from old)
                    where challenge_id = $5::uuid and exists (select 1 from a)
                    returning challenge_id
                )
                select (select address from old), (select count(*) from a)",
                &[
                    Some(&t.agent_id),
                    Some(&t.address),
                    Some(&t.public_key),
                    Some(&n),
                    Some(challenge_id),
                ],
            )
        })?;
        let row = r.rows.first();
        let old = row.and_then(|row| row[0].clone());
        if row.and_then(|row| row[1].as_deref()) == Some("1") {
            return Ok(RecoveryOutcome::Recovered(old.unwrap_or_default()));
        }
        if old.is_none() {
            return Ok(RecoveryOutcome::UnknownAgent);
        }
        Ok(match self.claimable(&t.address, now)? {
            Claimable::Expired => RecoveryOutcome::Expired,
            Claimable::Unknown => RecoveryOutcome::Expired,
            Claimable::Yes | Claimable::Claimed => RecoveryOutcome::Claimed,
        })
    }

    pub fn exists(&self, owner: &str, name: &str) -> Result<bool, PgError> {
        self.with(|c| {
            let r = c.query(
                "select 1 from repos where owner = $1 and name = $2",
                &[Some(owner), Some(name)],
            )?;
            Ok(!r.rows.is_empty())
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Claimable {
    Yes,
    Claimed,
    Expired,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimOutcome {
    Claimed(String),
    /// This key already holds this address: the claim was completed before.
    AlreadyYours(String),
    /// Another key holds this address, or this key already holds another one.
    Conflict,
    Expired,
}

/// What a recovery challenge was issued for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryTarget {
    pub agent_id: String,
    pub address: String,
    pub public_key: String,
    /// The address this recovery revoked, once it completed.
    pub revoked: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryOutcome {
    /// Done. Holds the revoked address.
    Recovered(String),
    UnknownAgent,
    /// The new address is claimed or revoked.
    Claimed,
    Expired,
}

/// A UUID's canonical text shape, so a bad ID never reaches a `::uuid` cast as an error.
pub fn uuid_shape(text: &str) -> Option<()> {
    let ok = text.len() == 36
        && text.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        });
    ok.then_some(())
}
