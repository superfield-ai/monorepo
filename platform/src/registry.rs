//! The repository registry, in Postgres through `melt-pg`. The schema comes from the seed.

use std::sync::Mutex;
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use melt_pg::{ConnectOptions, Connection, PgError, Transaction};

use crate::pairing::State;
use crate::seed::{recorded_version, SCHEMA_VERSION};
use crate::wire::{MEMBER_GRANTS, MEMBER_ROLE};

/// A secret setting. `<KEY>_FILE` names a file that holds it, which is how `melt deploy` hands one over: a
/// read-only mount, never an environment variable. A path under a mount is read at its host path when the launcher
/// tier has no mount namespace (`melt_core::mount`). The file's last line break is dropped. Setting both `<KEY>` and
/// `<KEY>_FILE` is refused, and so is an empty or unreadable file. `Ok(None)` means neither is set.
pub fn secret_env(key: &str) -> Result<Option<String>, String> {
    secret_from(key, |k| std::env::var(k).ok())
}

/// [`secret_env`] with the variables read through `get`, so tests never touch the process environment.
fn secret_from(key: &str, get: impl Fn(&str) -> Option<String>) -> Result<Option<String>, String> {
    let file = get(&format!("{key}_FILE"));
    let direct = get(key);
    match (direct, file) {
        (Some(_), Some(_)) => Err(format!("set {key} or {key}_FILE, not both")),
        (Some(v), None) => Ok(Some(v)),
        (None, None) => Ok(None),
        (None, Some(path)) => {
            let host = melt_core::mount::host_path(std::path::Path::new(&path), &get);
            let text = std::fs::read_to_string(&host)
                .map_err(|e| format!("{key}_FILE: cannot read {path}: {e}"))?;
            let value = text.strip_suffix('\n').unwrap_or(&text);
            if value.is_empty() {
                return Err(format!("{key}_FILE: {path} is empty"));
            }
            Ok(Some(value.to_string()))
        }
    }
}

/// The server-side `statement_timeout` of an API or worker session. A slower statement fails with Postgres's named
/// error 57014, well before [`REQUEST_CLIENT_TIMEOUT`], so request latency stays bounded and the cause has a name.
/// Values decided in `platform/docs/architecture.md`, "Database timeouts".
pub const REQUEST_STATEMENT_TIMEOUT: Duration = Duration::from_secs(20);
/// How long an API or worker session waits on a socket read or write. It is above [`REQUEST_STATEMENT_TIMEOUT`].
pub const REQUEST_CLIENT_TIMEOUT: Duration = Duration::from_secs(30);
/// The server-side `statement_timeout` of the seed job. Its one-off DDL may run slow.
pub const SEED_STATEMENT_TIMEOUT: Duration = Duration::from_secs(300);
/// How long the seed job waits on a socket read or write. It is above [`SEED_STATEMENT_TIMEOUT`].
pub const SEED_CLIENT_TIMEOUT: Duration = Duration::from_secs(330);

/// The client and server timeouts of one kind of session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timeouts {
    /// The socket read and write timeout.
    pub client: Duration,
    /// The session's `statement_timeout`.
    pub statement: Duration,
}

impl Timeouts {
    /// API and worker sessions, and the short command-line jobs.
    pub const REQUEST: Timeouts = Timeouts {
        client: REQUEST_CLIENT_TIMEOUT,
        statement: REQUEST_STATEMENT_TIMEOUT,
    };
    /// The seed job.
    pub const SEED: Timeouts = Timeouts {
        client: SEED_CLIENT_TIMEOUT,
        statement: SEED_STATEMENT_TIMEOUT,
    };

    /// `PLATFORM_DB_TIMEOUT_SECS` when set to a whole number of seconds, else `self`. The setting is the client
    /// timeout. The statement timeout is two thirds of it, rounded down to whole seconds and at least one second.
    fn overridden_by(self, secs: Option<&str>) -> Timeouts {
        match secs.and_then(|v| v.parse::<u64>().ok()) {
            Some(n) => Timeouts {
                client: Duration::from_secs(n),
                statement: Duration::from_secs((n * 2 / 3).max(1)),
            },
            None => self,
        }
    }
}

/// The retired `PLATFORM_DB_*` settings. A password never comes from a file, and Platform reads its database
/// settings through `melt-pg` (`MELT_DB_*`, melt's `docs/design/pg.md`). Each is refused by name, so a stale deploy
/// setting is seen and never silently ignored.
pub const RETIRED_DB_KEYS: [&str; 6] = [
    "PLATFORM_DB_HOST",
    "PLATFORM_DB_PORT",
    "PLATFORM_DB_USER",
    "PLATFORM_DB_PASSWORD",
    "PLATFORM_DB_PASSWORD_FILE",
    "PLATFORM_DB_NAME",
];

/// Connection settings from `MELT_DB_*` for API and worker sessions ([`Timeouts::REQUEST`]).
pub fn options_from_env() -> Option<ConnectOptions> {
    options_from_env_with(Timeouts::REQUEST)
}

/// Connection settings from `MELT_DB_*`, or `None` when they are absent or refused. The API checks them at startup
/// ([`check_db_env`]) and refuses to run on a refusal, so `None` here means the registry is off. `defaults` gives the
/// timeouts unless `PLATFORM_DB_TIMEOUT_SECS` is set.
pub fn options_from_env_with(defaults: Timeouts) -> Option<ConnectOptions> {
    db_options_from_env_with(defaults).ok().flatten()
}

/// [`options_from_env_with`] with the refusal kept, for a command that must say why it cannot connect.
pub fn db_options_from_env_with(defaults: Timeouts) -> Result<Option<ConnectOptions>, String> {
    options_from(|k| std::env::var(k).ok(), defaults)
}

/// Refuse to start on database settings that would turn the registry off without a word: a retired
/// `PLATFORM_DB_*` key, `MELT_DB_PASSWORD_FILE`, a password beside the broker, or a partial setting.
pub fn check_db_env() -> Result<(), String> {
    db_options_from_env_with(Timeouts::REQUEST).map(|_| ())
}

/// The database settings, read through `get` so tests never touch the process environment.
///
/// Platform reads them through `melt-pg` (`ConnectOptions::from_config`), so its rules are melt-pg's: a password
/// always comes from CCSD (owner decisions of 6 November 2026). By default `MELT_DB_HOST` and `MELT_DB_PORT` name
/// the CCSD Postgres broker's socket, and Platform holds no password. `MELT_DB_CREDENTIALS=ccsd-env-lower-security`
/// is the named lower-security opt-in, where CCSD set `MELT_DB_PASSWORD`. `MELT_DB_PASSWORD_FILE` is refused. With
/// no `MELT_DB_*` key set the registry is off: `Ok(None)`.
fn options_from(
    get: impl Fn(&str) -> Option<String>,
    defaults: Timeouts,
) -> Result<Option<ConnectOptions>, String> {
    if let Some(key) = RETIRED_DB_KEYS.iter().find(|k| get(k).is_some()) {
        return Err(format!(
            "{key} is retired: Platform reads MELT_DB_* through melt-pg, and a database password comes only from \
             CCSD, through its Postgres broker by default"
        ));
    }
    let pairs: Vec<(String, String)> = melt_pg::CONFIG_KEYS
        .iter()
        .filter_map(|k| get(k).map(|v| (k.to_string(), v)))
        .collect();
    if pairs.is_empty() {
        return Ok(None);
    }
    let mut opts = ConnectOptions::from_config(&melt_core::Config::from_pairs(pairs))?;
    let t = defaults.overridden_by(get("PLATFORM_DB_TIMEOUT_SECS").as_deref());
    opts.timeout = Some(t.client);
    opts.statement_timeout = Some(t.statement);
    Ok(Some(opts))
}

/// One audit row an identity or project change writes in the transaction that makes the change. The audit log
/// lives in the application database, so the row commits with the change or the change rolls back with it.
pub struct AuditRow {
    pub action: String,
    pub actor_id: String,
    pub actor_kind: melt_core::ActorKind,
    pub resource_type: String,
    pub resource_id: String,
    pub detail: Option<serde_json::Value>,
}

impl AuditRow {
    /// Write the row as an allowed entry on `tx`. An error aborts the caller's transaction.
    pub fn write(&self, tx: &mut Transaction<'_>) -> Result<(), PgError> {
        let detail = self.detail.as_ref().map(serde_json::Value::to_string);
        tx.query(
            "insert into audit_log (action, actor_id, actor_kind, resource_type, resource_id, result, detail)
             values ($1, $2, $3, $4, $5, 'allowed', $6::jsonb)",
            &[
                Some(&self.action),
                Some(&self.actor_id),
                Some(self.actor_kind.as_str()),
                Some(&self.resource_type),
                Some(&self.resource_id),
                detail.as_deref(),
            ],
        )
        .map(|_| ())
    }
}

// SCOUT(platform-edge-hygiene-and-dead-surface) EDIT: one mutex-guarded connection serves every identity and Git
// check (PLAT-N-16); hold a `melt_pg::Pool` like the ledger does and take a connection per call in `with`.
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
        // A password rotation ends the sessions of the old login (CCSD ADR 0014), so a held connection may be gone.
        if slot
            .as_ref()
            .is_none_or(|c| c.is_broken() || c.idle_peer_closed())
        {
            *slot = Some(Connection::connect(&self.opts)?);
        }
        f(slot.as_mut().expect("connection was just set"))
    }

    /// True when the repository was new, false when it already existed. `tenant` is `None` for the
    /// development space. The seed's checks hold a tenant's repository to its tenant ID as owner.
    pub fn register(&self, owner: &str, name: &str, tenant: Option<&str>) -> Result<bool, PgError> {
        self.with(|c| {
            let r = c.query(
                "insert into repos (owner, name, tenant_id) values ($1, $2, $3::uuid) on conflict do nothing",
                &[Some(owner), Some(name), tenant],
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

    /// Delete what the open onboarding routes left behind once it can no longer be used, and answer how many rows
    /// went. Each of these routes writes a row with no credential, so without this the tables grow with every
    /// abandoned or abusive attempt (`platform/docs/onboarding.md`, section 2):
    ///
    /// - every `claims`, `browser_challenges`, `recovery_key_challenges` and `agent_enrollment_challenges` row, and
    ///   every recovery that never completed, whose melt-auth challenge is past its expiry or gone. Such a record can
    ///   never be answered: the challenge it names no longer verifies;
    /// - every pairing that expired unclaimed and unrevoked. A claimed or revoked address is kept: it is the agent's,
    ///   or it must stay refused.
    ///
    /// A completed recovery and a restoration are records, and are kept. melt-auth's own expired challenges are
    /// purged after this, by `ChallengeStore::purge_expired`, so a record is never left pointing at nothing it
    /// could still use. Run on the worker's schedule (`spawn_onboarding_purge`).
    pub fn purge_expired_onboarding(&self, now: u64) -> Result<u64, PgError> {
        let n = now.to_string();
        let live = |id: &str| {
            format!(
                "not exists (select 1 from auth_challenges a where a.id = {id} and a.expires_at >= $1::bigint)"
            )
        };
        let statements = [
            format!("delete from claims where {}", live("claims.claim_id")),
            format!(
                "delete from browser_challenges where {}",
                live("browser_challenges.challenge_id")
            ),
            format!(
                "delete from recovery_key_challenges where {}",
                live("recovery_key_challenges.challenge_id")
            ),
            format!(
                "delete from agent_enrollment_challenges where {}",
                live("agent_enrollment_challenges.challenge_id")
            ),
            format!(
                "delete from recoveries where completed_at is null and {}",
                live("recoveries.challenge_id")
            ),
            "delete from pairings where expires_at < $1::bigint and claimed_by is null and revoked_at is null"
                .to_string(),
        ];
        self.with(|c| {
            let mut gone = 0;
            for sql in &statements {
                gone += c.query(sql, &[Some(&n)])?.affected().unwrap_or(0);
            }
            Ok(gone)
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
                "select expires_at, revoked_at is not null, claimed_by is not null from pairings where address = $1",
                &[Some(address)],
            )?;
            Ok(match r.rows.first() {
                None => State::Unknown,
                Some(row) if row[1].as_deref() == Some("t") => State::Revoked,
                // A claimed address is its browser's for good. Only an unclaimed one expires.
                Some(row) if row[2].as_deref() == Some("t") => {
                    State::Claimed(row[0].as_deref().and_then(|v| v.parse().ok()).unwrap_or(0))
                }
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

    /// Remember which address, agent key, and recovery key a claim challenge is for, and which recovery-key
    /// challenge belongs to it.
    pub fn record_claim(&self, claim_id: &str, target: &ClaimTarget) -> Result<(), PgError> {
        self.with(|c| {
            c.query(
                "insert into claims (claim_id, pairing_address, public_key, recovery_public_key, recovery_challenge_id)
                 values ($1::uuid, $2, $3, $4, $5::uuid)",
                &[
                    Some(claim_id),
                    Some(&target.address),
                    Some(&target.public_key),
                    target.recovery_public_key.as_deref(),
                    target.recovery_challenge_id.as_deref(),
                ],
            )
            .map(|_| ())
        })
    }

    /// The context a melt-auth challenge was issued with: the bytes after its id, nonce and key, which name what
    /// the challenge is for (`superfield-session`, `superfield-recovery`, and so on). `None` for an unknown or
    /// malformed challenge.
    pub fn challenge_context(&self, challenge_id: &str) -> Result<Option<Vec<u8>>, PgError> {
        if uuid_shape(challenge_id).is_none() {
            return Ok(None);
        }
        let stored = self.with(|c| {
            c.query(
                "select message from auth_challenges where id = $1::uuid",
                &[Some(challenge_id)],
            )
        })?;
        let Some(message) = stored.rows.first().and_then(|row| row[0].clone()) else {
            return Ok(None);
        };
        let Ok(bytes) = URL_SAFE_NO_PAD.decode(message) else {
            return Ok(None);
        };
        // The layout is melt-auth's `encode`: the tag, then the id, the nonce, the key and the context, each with
        // a four byte big-endian length.
        let Some(mut rest) = bytes.strip_prefix(melt_auth::challenge::CHALLENGE_TAG) else {
            return Ok(None);
        };
        for field in 0..4 {
            let Some((len, tail)) = rest.split_at_checked(4) else {
                return Ok(None);
            };
            let len = u32::from_be_bytes([len[0], len[1], len[2], len[3]]) as usize;
            let Some((value, tail)) = tail.split_at_checked(len) else {
                return Ok(None);
            };
            if field == 3 {
                return Ok(Some(value.to_vec()));
            }
            rest = tail;
        }
        Ok(None)
    }

    /// What a claim challenge was issued for. A claim recorded before the recovery key was bound at the first
    /// claim has no recovery key, and can never complete.
    pub fn claim_target(&self, claim_id: &str) -> Result<Option<ClaimTarget>, PgError> {
        if uuid_shape(claim_id).is_none() {
            return Ok(None);
        }
        self.with(|c| {
            let r = c.query(
                "select pairing_address, public_key, recovery_public_key, recovery_challenge_id::text
                 from claims where claim_id = $1::uuid",
                &[Some(claim_id)],
            )?;
            Ok(r.rows.first().and_then(|row| {
                Some(ClaimTarget {
                    address: row[0].clone()?,
                    public_key: row[1].clone()?,
                    recovery_public_key: row[2].clone(),
                    recovery_challenge_id: row[3].clone(),
                })
            }))
        })
    }

    /// Bind the address to a new agent in a new tenant whose active recovery key is `recovery_key`, in one
    /// transaction, with its audit row: the address must still be live and unclaimed. The tenant, the agent, its grants, and the
    /// recovery key are written together or not at all, so a tenant is never without a recovery key
    /// (`platform/docs/architecture.md`, "The first claim creates the tenant"). Returns the agent ID, or why it
    /// could not be bound.
    #[allow(clippy::too_many_arguments)]
    pub fn complete_claim(
        &self,
        agent_id: &str,
        tenant_id: &str,
        address: &str,
        public_key: &str,
        recovery_key: &str,
        now: u64,
        audit: Option<&AuditRow>,
    ) -> Result<ClaimOutcome, PgError> {
        let n = now.to_string();
        let bound = self.with(|c| {
            c.transaction(|tx| {
                let bound = tx.query(
                    "with p as (
                    update pairings set claimed_by = $1::uuid, claimed_at = now()
                    where address = $2 and claimed_by is null and expires_at > $4::bigint
                    and not exists (select 1 from agents where public_key = $3)
                    and not exists (select 1 from agents where public_key = $7)
                    returning address
                ), t as (
                    insert into tenants (tenant_id) select $5::uuid from p returning tenant_id
                ), k as (
                    insert into tenant_recovery_keys (tenant_id, public_key, status, activated_at)
                    select t.tenant_id, $7, 'active', now() from t
                ), a as (
                    insert into agents (agent_id, public_key, pairing_address, tenant_id)
                    select $1::uuid, $3, p.address, t.tenant_id from p, t
                    returning agent_id
                ), g as (
                    insert into agent_grants (agent_id, grant_name)
                    select a.agent_id, unnest(string_to_array($6, ',')) from a
                )
                select agent_id from a",
                    &[
                        Some(agent_id),
                        Some(address),
                        Some(public_key),
                        Some(&n),
                        Some(tenant_id),
                        Some(&MEMBER_GRANTS.join(",")),
                        Some(recovery_key),
                    ],
                )?;
                if let (false, Some(row)) = (bound.rows.is_empty(), audit) {
                    row.write(tx)?;
                }
                Ok(bound)
            })
        })?;
        if !bound.rows.is_empty() {
            return Ok(ClaimOutcome::Claimed(agent_id.to_string()));
        }
        // Why not: the same key already holds it, another key does, or it expired.
        let holder = self.with(|c| {
            c.query(
                "select agent_id::text, public_key, pairing_address from agents where pairing_address = $1 or public_key = $2 or public_key = $3",
                &[Some(address), Some(public_key), Some(recovery_key)],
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

    /// The live agent that holds `public_key`. A retired agent's key answers `None`: it proves nothing.
    pub fn agent_by_key(&self, public_key: &str) -> Result<Option<String>, PgError> {
        self.with(|c| {
            let r = c.query(
                "select agent_id::text from agents where public_key = $1 and retired_at is null",
                &[Some(public_key)],
            )?;
            Ok(r.rows.first().and_then(|row| row[0].clone()))
        })
    }

    /// Whether any agent, live or retired, ever held `public_key`. A key is never enrolled twice, and a lost key
    /// that a restoration retired never comes back.
    pub fn key_known(&self, public_key: &str) -> Result<bool, PgError> {
        self.with(|c| {
            let r = c.query(
                "select 1 from agents where public_key = $1",
                &[Some(public_key)],
            )?;
            Ok(!r.rows.is_empty())
        })
    }

    /// `(pairing_address, public_key, created_at, tenant_id)` for a live agent. The tenant is empty for an agent
    /// with none, which no route makes. A retired agent answers `None`.
    pub fn agent(&self, agent_id: &str) -> Result<Option<AgentRecord>, PgError> {
        if uuid_shape(agent_id).is_none() {
            return Ok(None);
        }
        self.with(|c| {
            let r = c.query(
                "select pairing_address, public_key, to_char(created_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), coalesce(tenant_id::text, '') from agents where agent_id = $1::uuid and retired_at is null",
                &[Some(agent_id)],
            )?;
            Ok(r.rows.first().and_then(|row| {
                Some((
                    row[0].clone()?,
                    row[1].clone()?,
                    row[2].clone()?,
                    row[3].clone()?,
                ))
            }))
        })
    }

    /// An agent's role and its recorded grants, in name order. An agent claimed before grants were recorded
    /// has none recorded, and answers an empty list: nothing is inferred.
    pub fn agent_membership(&self, agent_id: &str) -> Result<(String, Vec<String>), PgError> {
        if uuid_shape(agent_id).is_none() {
            return Ok((MEMBER_ROLE.to_string(), Vec::new()));
        }
        self.with(|c| {
            let role = c.query(
                "select role from agents where agent_id = $1::uuid",
                &[Some(agent_id)],
            )?;
            let grants = c.query(
                "select grant_name from agent_grants where agent_id = $1::uuid order by grant_name",
                &[Some(agent_id)],
            )?;
            Ok((
                role.rows
                    .first()
                    .and_then(|row| row[0].clone())
                    .unwrap_or_else(|| MEMBER_ROLE.to_string()),
                grants
                    .rows
                    .into_iter()
                    .filter_map(|row| row[0].clone())
                    .collect(),
            ))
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

    /// Remember that the browser behind this pairing address proved possession of its key. The anti-Sybil
    /// decision reads it as the browser signal (`credit.rs`).
    pub fn record_browser_proof(&self, address: &str) -> Result<(), PgError> {
        self.with(|c| {
            c.query(
                "insert into browser_proofs (address) values ($1) on conflict do nothing",
                &[Some(address)],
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
                 where a.pairing_address = $1 and p.revoked_at is null and a.retired_at is null",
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
                    where agent_id = $1::uuid and public_key = $3 and retired_at is null for update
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

    /// Whether the repository exists in `tenant`, or in the development space when `tenant` is `None`.
    /// A repository in any other space answers false, the same as one that does not exist.
    pub fn exists(&self, owner: &str, name: &str, tenant: Option<&str>) -> Result<bool, PgError> {
        self.with(|c| {
            let r = c.query(
                "select 1 from repos where owner = $1 and name = $2 and tenant_id is not distinct from $3::uuid",
                &[Some(owner), Some(name), tenant],
            )?;
            Ok(!r.rows.is_empty())
        })
    }

    /// Every project of the tenant that owns a repository. The forge asks before a push (`worker.rs`). It asks for the
    /// tenant's projects and not for the one the repository is attached to, because an agent may attach a repository
    /// elsewhere, and that must not lift the trunk rule.
    pub fn projects_beside(&self, owner: &str, name: &str) -> Result<Vec<String>, PgError> {
        self.with(|c| {
            let r = c.query(
                "select p.project_id::text from repos r join projects p on p.tenant_id = r.tenant_id
                 where r.owner = $1 and r.name = $2",
                &[Some(owner), Some(name)],
            )?;
            Ok(r.rows
                .into_iter()
                .filter_map(|row| row[0].clone())
                .collect())
        })
    }

    /// The protected refs the repository's owner named, in name order. The default branch is not stored here.
    pub fn protected_refs(&self, owner: &str, name: &str) -> Result<Vec<String>, PgError> {
        self.with(|c| {
            let r = c.query(
                "select ref_name from protected_refs where owner = $1 and name = $2 order by ref_name",
                &[Some(owner), Some(name)],
            )?;
            Ok(r.rows.into_iter().filter_map(|row| row[0].clone()).collect())
        })
    }

    /// Name one more protected ref for a repository. Never removes one. `limit` caps how many a repository
    /// holds.
    pub fn protect_ref(
        &self,
        owner: &str,
        name: &str,
        ref_name: &str,
        limit: usize,
    ) -> Result<Protect, PgError> {
        let max = limit.to_string();
        self.with(|c| {
            let r = c.query(
                "insert into protected_refs (owner, name, ref_name)
                 select $1, $2, $3
                 where (select count(*) from protected_refs where owner = $1 and name = $2) < $4::bigint
                 on conflict do nothing",
                &[Some(owner), Some(name), Some(ref_name), Some(&max)],
            )?;
            if r.affected() == Some(1) {
                return Ok(Protect::Added);
            }
            let held = c.query(
                "select 1 from protected_refs where owner = $1 and name = $2 and ref_name = $3",
                &[Some(owner), Some(name), Some(ref_name)],
            )?;
            Ok(if held.rows.is_empty() {
                Protect::Full
            } else {
                Protect::Held
            })
        })
    }

    /// The tenant an agent belongs to, read fresh on every request. `None` for an unknown or retired agent, or one
    /// with no tenant, which no route makes and which gets no session.
    pub fn agent_tenant(&self, agent_id: &str) -> Result<Option<String>, PgError> {
        if uuid_shape(agent_id).is_none() {
            return Ok(None);
        }
        self.with(|c| {
            let r = c.query(
                "select tenant_id::text from agents where agent_id = $1::uuid and retired_at is null",
                &[Some(agent_id)],
            )?;
            Ok(r.rows.first().and_then(|row| row[0].clone()))
        })
    }

    /// The current active recovery key for `tenant_id`, if one is provisioned.
    pub fn active_recovery_key(&self, tenant_id: &str) -> Result<Option<String>, PgError> {
        if uuid_shape(tenant_id).is_none() {
            return Ok(None);
        }
        self.with(|c| {
            let r = c.query(
                "select public_key from tenant_recovery_keys where tenant_id = $1::uuid and status = 'active'",
                &[Some(tenant_id)],
            )?;
            Ok(r.rows.first().and_then(|row| row[0].clone()))
        })
    }

    /// Remember a recovery-key challenge.
    pub fn record_recovery_key_challenge(
        &self,
        challenge_id: &str,
        tenant_id: &str,
        public_key: &str,
        action: &str,
        target_public_key: Option<&str>,
    ) -> Result<(), PgError> {
        self.with(|c| {
            c.query(
                "insert into recovery_key_challenges (challenge_id, tenant_id, public_key, action, target_public_key)
                 values ($1::uuid, $2::uuid, $3, $4, $5)",
                &[Some(challenge_id), Some(tenant_id), Some(public_key), Some(action), target_public_key],
            )
            .map(|_| ())
        })
    }

    /// Target info of a recovery-key challenge.
    pub fn recovery_key_challenge_target(
        &self,
        challenge_id: &str,
    ) -> Result<Option<RecoveryKeyChallengeTarget>, PgError> {
        if uuid_shape(challenge_id).is_none() {
            return Ok(None);
        }
        self.with(|c| {
            let r = c.query(
                "select tenant_id::text, public_key, action, target_public_key from recovery_key_challenges where challenge_id = $1::uuid",
                &[Some(challenge_id)],
            )?;
            Ok(r.rows.first().and_then(|row| {
                Some(RecoveryKeyChallengeTarget {
                    tenant_id: row[0].clone()?,
                    public_key: row[1].clone()?,
                    action: row[2].clone()?,
                    target_public_key: row[3].clone(),
                })
            }))
        })
    }

    /// Remember which tenant and pairing address a new agent's challenge is for, and its purpose: `enroll` or
    /// `restore`.
    pub fn record_agent_enrollment_challenge(
        &self,
        challenge_id: &str,
        tenant_id: &str,
        address: &str,
        public_key: &str,
        purpose: &str,
    ) -> Result<(), PgError> {
        self.with(|c| {
            c.query(
                "insert into agent_enrollment_challenges (challenge_id, tenant_id, pairing_address, public_key, purpose)
                 values ($1::uuid, $2::uuid, $3, $4, $5)",
                &[Some(challenge_id), Some(tenant_id), Some(address), Some(public_key), Some(purpose)],
            )
            .map(|_| ())
        })
    }

    /// What a new agent's challenge was issued for, when it exists and has `purpose`. A challenge of the other
    /// purpose answers `None`, as an unknown one does.
    pub fn agent_enrollment_challenge_target(
        &self,
        challenge_id: &str,
        purpose: &str,
    ) -> Result<Option<(String, String, String)>, PgError> {
        if uuid_shape(challenge_id).is_none() {
            return Ok(None);
        }
        self.with(|c| {
            let r = c.query(
                "select tenant_id::text, pairing_address, public_key from agent_enrollment_challenges
                 where challenge_id = $1::uuid and purpose = $2",
                &[Some(challenge_id), Some(purpose)],
            )?;
            Ok(r.rows
                .first()
                .and_then(|row| Some((row[0].clone()?, row[1].clone()?, row[2].clone()?))))
        })
    }

    /// Bind the address to a new agent in an existing tenant, in one transaction. The tenant row is locked first,
    /// as rotation locks it, so `owner_key` is checked against the recovery key that is active now: an approval by a
    /// key rotated away since it was checked answers `None` and writes nothing. Then one statement binds the address:
    /// it must still be live, unclaimed, and unrevoked, and no agent may hold the key yet. The agent is a member with
    /// the member grants recorded. It gets no recovery authority: that is the tenant's recovery key, which this never
    /// touches.
    #[allow(clippy::too_many_arguments)]
    pub fn complete_enrollment(
        &self,
        agent_id: &str,
        tenant_id: &str,
        address: &str,
        public_key: &str,
        owner_key: &str,
        now: u64,
        audit: Option<&AuditRow>,
    ) -> Result<Option<ClaimOutcome>, PgError> {
        if uuid_shape(tenant_id).is_none() {
            return Ok(None);
        }
        let n = now.to_string();
        let bound = self.with(|c| {
            c.transaction(|tx| {
                let locked = tx.query(
                    "select 1 from tenants where tenant_id = $1::uuid for update",
                    &[Some(tenant_id)],
                )?;
                let owner = tx.query(
                    "select 1 from tenant_recovery_keys
                     where tenant_id = $1::uuid and status = 'active' and public_key = $2",
                    &[Some(tenant_id), Some(owner_key)],
                )?;
                if locked.rows.is_empty() || owner.rows.is_empty() {
                    return Ok(None);
                }
                let r = tx.query(
                    "with p as (
                    update pairings set claimed_by = $1::uuid, claimed_at = now()
                    where address = $2 and claimed_by is null and revoked_at is null
                    and expires_at > $4::bigint
                    and not exists (select 1 from agents where public_key = $3)
                    and exists (select 1 from tenants where tenant_id = $5::uuid)
                    returning address
                ), a as (
                    insert into agents (agent_id, public_key, pairing_address, tenant_id, role)
                    select $1::uuid, $3, p.address, $5::uuid, $7 from p
                    returning agent_id
                ), g as (
                    insert into agent_grants (agent_id, grant_name)
                    select a.agent_id, unnest(string_to_array($6, ',')) from a
                )
                select agent_id from a",
                    &[
                        Some(agent_id),
                        Some(address),
                        Some(public_key),
                        Some(&n),
                        Some(tenant_id),
                        Some(&MEMBER_GRANTS.join(",")),
                        Some(MEMBER_ROLE),
                    ],
                )?;
                if let (false, Some(row)) = (r.rows.is_empty(), audit) {
                    row.write(tx)?;
                }
                Ok(Some(r))
            })
        })?;
        let Some(bound) = bound else {
            return Ok(None);
        };
        if !bound.rows.is_empty() {
            return Ok(Some(ClaimOutcome::Claimed(agent_id.to_string())));
        }
        // Why not: the key is already an agent, another agent holds the address, or it expired.
        let holder = self.with(|c| {
            c.query(
                "select agent_id::text, public_key, pairing_address from agents where pairing_address = $1 or public_key = $2",
                &[Some(address), Some(public_key)],
            )
        })?;
        if let Some(row) = holder.rows.first() {
            let id = row[0].clone().unwrap_or_default();
            return Ok(Some(
                if row[1].as_deref() == Some(public_key) && row[2].as_deref() == Some(address) {
                    ClaimOutcome::AlreadyYours(id)
                } else {
                    ClaimOutcome::Conflict
                },
            ));
        }
        Ok(Some(match self.claimable(address, now)? {
            Claimable::Claimed => ClaimOutcome::Conflict,
            _ => ClaimOutcome::Expired,
        }))
    }

    /// Restore a tenant after every agent key is lost (`platform/docs/onboarding.md`, "Recovery after losing every
    /// agent key"), in one transaction. The tenant row is locked first, as rotation locks it, so the
    /// owner key is checked against the recovery key that is active now. Then one statement claims the new address,
    /// retires every live agent of the tenant, revokes the pairing address each one held, adds the new agent as a
    /// member with the member grants, and records the restoration. The tenant, and every repository, project, and
    /// ledger row keyed by it, stays as it was. Nothing is written unless all of it is.
    #[allow(clippy::too_many_arguments)]
    pub fn complete_restore(
        &self,
        challenge_id: &str,
        agent_id: &str,
        tenant_id: &str,
        address: &str,
        public_key: &str,
        owner_key: &str,
        owner_fingerprint: &str,
        now: u64,
        audit: Option<&dyn Fn(&Restored) -> AuditRow>,
    ) -> Result<RestoreOutcome, PgError> {
        if uuid_shape(tenant_id).is_none() {
            return Ok(RestoreOutcome::OwnerKeyNotActive);
        }
        let n = now.to_string();
        let grants = MEMBER_GRANTS.join(",");
        let done = self.with(|c| {
            c.transaction(|tx| {
                let locked = tx.query(
                    "select 1 from tenants where tenant_id = $1::uuid for update",
                    &[Some(tenant_id)],
                )?;
                let owner = tx.query(
                    "select 1 from tenant_recovery_keys
                     where tenant_id = $1::uuid and status = 'active' and public_key = $2",
                    &[Some(tenant_id), Some(owner_key)],
                )?;
                if locked.rows.is_empty() || owner.rows.is_empty() {
                    return Ok(None);
                }
                let r = tx.query(
                    "with p as (
                        update pairings set claimed_by = $1::uuid, claimed_at = now()
                        where address = $2 and claimed_by is null and revoked_at is null
                        and expires_at > $4::bigint
                        and not exists (select 1 from agents where public_key = $3)
                        returning address
                    ), retired as (
                        update agents set retired_at = now()
                        where tenant_id = $5::uuid and retired_at is null and exists (select 1 from p)
                        returning agent_id::text as agent_id, pairing_address
                    ), revoked as (
                        update pairings set revoked_at = now()
                        where address in (select pairing_address from retired) and revoked_at is null
                        returning address
                    ), a as (
                        insert into agents (agent_id, public_key, pairing_address, tenant_id, role)
                        select $1::uuid, $3, p.address, $5::uuid, $7 from p
                        returning agent_id
                    ), g as (
                        insert into agent_grants (agent_id, grant_name)
                        select a.agent_id, unnest(string_to_array($6, ',')) from a
                    ), lists as (
                        select coalesce((select string_agg(agent_id, ',' order by agent_id) from retired), '') as agents,
                               coalesce((select string_agg(address, ',' order by address) from revoked), '') as addresses
                    ), rec as (
                        insert into organization_restores
                            (challenge_id, tenant_id, agent_id, owner_key_fingerprint, retired_agents, revoked_addresses)
                        select $8::uuid, $5::uuid, a.agent_id, $9, lists.agents, lists.addresses from a, lists
                    )
                    select a.agent_id::text, lists.agents, lists.addresses from a, lists",
                    &[
                        Some(agent_id),
                        Some(address),
                        Some(public_key),
                        Some(&n),
                        Some(tenant_id),
                        Some(&grants),
                        Some(MEMBER_ROLE),
                        Some(challenge_id),
                        Some(owner_fingerprint),
                    ],
                )?;
                let split = |v: &Option<String>| -> Vec<String> {
                    v.as_deref()
                        .unwrap_or("")
                        .split(',')
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect()
                };
                let restored = r.rows.first().map(|row| Restored {
                    agent_id: row[0].clone().unwrap_or_default(),
                    retired_agents: split(&row[1]),
                    revoked_addresses: split(&row[2]),
                });
                if let (Some(restored), Some(build)) = (&restored, audit) {
                    build(restored).write(tx)?;
                }
                Ok(Some(restored))
            })
        })?;
        Ok(match done {
            None => RestoreOutcome::OwnerKeyNotActive,
            Some(Some(restored)) => RestoreOutcome::Restored(restored),
            Some(None) => {
                if self.key_known(public_key)? {
                    RestoreOutcome::KeyKnown
                } else {
                    match self.claimable(address, now)? {
                        Claimable::Claimed => RestoreOutcome::Conflict,
                        _ => RestoreOutcome::Expired,
                    }
                }
            }
        })
    }

    /// Rotate recovery key authority, in one transaction (`platform/docs/onboarding.md`, "Safe rotation"). The
    /// tenant row is locked, `current_key` must be the active key, and `new_key` must be no agent's key, live or
    /// retired: an agent holding the recovery key would hold ownership. Then the old key becomes superseded and the
    /// new key active. A fault at any point rolls all of it back, so the tenant keeps exactly one active key.
    pub fn complete_recovery_key_rotate(
        &self,
        tenant_id: &str,
        current_key: &str,
        new_key: &str,
        audit: Option<&AuditRow>,
    ) -> Result<RotateOutcome, PgError> {
        if uuid_shape(tenant_id).is_none() {
            return Ok(RotateOutcome::KeySuperseded);
        }
        self.with(|c| {
            c.transaction(|tx| {
                let locked = tx.query(
                    "select tenant_id from tenants where tenant_id = $1::uuid for update",
                    &[Some(tenant_id)],
                )?;
                if locked.rows.is_empty() {
                    return Ok(RotateOutcome::KeySuperseded);
                }
                let agent = tx.query(
                    "select 1 from agents where public_key = $1",
                    &[Some(new_key)],
                )?;
                if !agent.rows.is_empty() {
                    return Ok(RotateOutcome::TargetIsAgentKey);
                }
                let res = tx.query(
                    "update tenant_recovery_keys set status = 'superseded', revoked_at = now()
                     where tenant_id = $1::uuid and status = 'active' and public_key = $2",
                    &[Some(tenant_id), Some(current_key)],
                )?;
                if res.affected() != Some(1) {
                    return Ok(RotateOutcome::KeySuperseded);
                }
                tx.query(
                    "insert into tenant_recovery_keys (tenant_id, public_key, status, activated_at) values ($1::uuid, $2, 'active', now())",
                    &[Some(tenant_id), Some(new_key)],
                )?;
                if let Some(row) = audit {
                    row.write(tx)?;
                }
                Ok(RotateOutcome::Rotated)
            })
        })
    }

    /// Verify that `public_key` is currently the active recovery key for `tenant_id`.
    pub fn verify_active_recovery_key(
        &self,
        tenant_id: &str,
        public_key: &str,
    ) -> Result<bool, PgError> {
        if uuid_shape(tenant_id).is_none() {
            return Ok(false);
        }
        self.with(|c| {
            let r = c.query(
                "select 1 from tenant_recovery_keys where tenant_id = $1::uuid and public_key = $2 and status = 'active'",
                &[Some(tenant_id), Some(public_key)],
            )?;
            Ok(!r.rows.is_empty())
        })
    }
}

/// What naming a protected ref did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protect {
    /// The ref is protected now.
    Added,
    /// It was protected already.
    Held,
    /// The repository holds as many named refs as it may.
    Full,
}

/// `(pairing_address, public_key, created_at, tenant_id)`.
pub type AgentRecord = (String, String, String, String);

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

/// What a claim challenge was issued for: the address, the agent key, and the recovery key the claim binds,
/// with the ID of that recovery key's challenge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimTarget {
    pub address: String,
    pub public_key: String,
    pub recovery_public_key: Option<String>,
    pub recovery_challenge_id: Option<String>,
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

/// What a recovery-key challenge was issued for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryKeyChallengeTarget {
    pub tenant_id: String,
    pub public_key: String,
    pub action: String,
    pub target_public_key: Option<String>,
}

/// A completed restoration: the new agent, and the agents and pairing addresses it retired.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Restored {
    pub agent_id: String,
    pub retired_agents: Vec<String>,
    pub revoked_addresses: Vec<String>,
}

/// What a recovery-key rotation did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RotateOutcome {
    Rotated,
    /// The current key is no longer the tenant's active recovery key, or the tenant is unknown. Nothing changed.
    KeySuperseded,
    /// The new key is, or was, an agent's key. Nothing changed.
    TargetIsAgentKey,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreOutcome {
    Restored(Restored),
    /// The owner key is no longer the tenant's active recovery key: rotated or revoked since the approval.
    OwnerKeyNotActive,
    /// The new key is, or was, an agent's.
    KeyKnown,
    /// Another agent took the new pairing address first.
    Conflict,
    Expired,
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

/// How often the worker purges expired onboarding rows, in seconds. The default is five minutes.
pub const ONBOARDING_PURGE_ENV: &str = "PLATFORM_ONBOARDING_PURGE_SECS";

/// The onboarding purge interval from [`ONBOARDING_PURGE_ENV`]: 1 to 86400 seconds, 300 when unset.
pub fn onboarding_purge_interval() -> Result<std::time::Duration, String> {
    match std::env::var(ONBOARDING_PURGE_ENV) {
        Err(_) => Ok(std::time::Duration::from_secs(300)),
        Ok(v) => match v.parse::<u64>() {
            Ok(n) if (1..=86_400).contains(&n) => Ok(std::time::Duration::from_secs(n)),
            _ => Err(format!(
                "{ONBOARDING_PURGE_ENV} must be a whole number from 1 to 86400"
            )),
        },
    }
}

/// Every `every`, for as long as the worker lives: [`Registry::purge_expired_onboarding`], then melt-auth's
/// `ChallengeStore::purge_expired`, in that order. A round that fails is tried again on the next tick.
pub fn spawn_onboarding_purge(
    registry: std::sync::Arc<Registry>,
    challenges: std::sync::Arc<melt_auth::challenge::ChallengeStore>,
    every: std::time::Duration,
) {
    std::thread::spawn(move || loop {
        std::thread::sleep(every);
        let now = crate::pairing::now();
        if registry.purge_expired_onboarding(now).is_ok() {
            let _ = challenges.purge_expired(now);
        }
    });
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

#[cfg(test)]
mod secret_env_tests {
    use super::secret_from;
    use std::collections::BTreeMap;
    use std::path::Path;

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("platform-secret-env-{}-{tag}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The variables `secret_from` sees: only the ones given here.
    fn vars<'a>(set: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        let map: BTreeMap<&str, &str> = set.iter().copied().collect();
        move |k| map.get(k).map(|v| v.to_string())
    }

    fn path(p: &Path) -> &str {
        p.to_str().unwrap()
    }

    #[test]
    fn a_secret_comes_from_the_variable_or_from_the_file_named_beside_it() {
        let key = "PLATFORM_TEST_SECRET_A";
        let file_key = format!("{key}_FILE");
        let dir = scratch("a");
        let file = dir.join("value");
        std::fs::write(&file, "from-file\n").unwrap();
        assert_eq!(secret_from(key, vars(&[])), Ok(None));
        assert_eq!(
            secret_from(key, vars(&[(key, "from-env")])),
            Ok(Some("from-env".into()))
        );
        let from_file = [(file_key.as_str(), path(&file))];
        // Only the final line break goes. The rest of the file is the secret.
        assert_eq!(
            secret_from(key, vars(&from_file)),
            Ok(Some("from-file".into()))
        );
        std::fs::write(&file, "a b\n\n").unwrap();
        assert_eq!(secret_from(key, vars(&from_file)), Ok(Some("a b\n".into())));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn both_set_an_empty_file_and_a_missing_file_are_refused() {
        let key = "PLATFORM_TEST_SECRET_B";
        let file_key = format!("{key}_FILE");
        let dir = scratch("b");
        let file = dir.join("value");
        std::fs::write(&file, "x").unwrap();
        let both = [(key, "y"), (file_key.as_str(), path(&file))];
        assert!(secret_from(key, vars(&both))
            .unwrap_err()
            .contains("not both"));
        let from_file = [(file_key.as_str(), path(&file))];
        std::fs::write(&file, "\n").unwrap();
        assert!(secret_from(key, vars(&from_file))
            .unwrap_err()
            .contains("is empty"));
        std::fs::remove_file(&file).unwrap();
        assert!(secret_from(key, vars(&from_file))
            .unwrap_err()
            .contains("cannot read"));
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[cfg(test)]
mod db_settings_tests {
    //! Platform's database settings come through melt-pg, and a password never comes from a file.
    use super::{options_from, Timeouts, RETIRED_DB_KEYS};
    use std::collections::BTreeMap;

    fn vars<'a>(set: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        let map: BTreeMap<&str, &str> = set.iter().copied().collect();
        move |k| map.get(k).map(|v| v.to_string())
    }

    const BROKER: [(&str, &str); 4] = [
        ("MELT_DB_HOST", "/run/ccsd/pg/platform"),
        ("MELT_DB_PORT", "6552"),
        ("MELT_DB_USER", "app_rw"),
        ("MELT_DB_NAME", "superfield_app"),
    ];

    #[test]
    fn the_broker_is_the_default_and_platform_holds_no_password() {
        let o = options_from(vars(&BROKER), Timeouts::REQUEST)
            .unwrap()
            .unwrap();
        assert_eq!(o.host, "/run/ccsd/pg/platform");
        assert_eq!(o.port, 6552);
        assert_eq!(o.user, "app_rw");
        assert_eq!(o.database, "superfield_app");
        assert_eq!(o.password.expose(), "");
        assert_eq!(o.timeout, Some(Timeouts::REQUEST.client));
        assert_eq!(o.statement_timeout, Some(Timeouts::REQUEST.statement));
        // No setting at all: the registry is off.
        assert!(options_from(vars(&[]), Timeouts::REQUEST)
            .unwrap()
            .is_none());
    }

    #[test]
    fn a_password_file_a_password_beside_the_broker_and_every_retired_key_are_refused_by_name() {
        let mut with_file = BROKER.to_vec();
        with_file.push(("MELT_DB_PASSWORD_FILE", "/run/secrets/db-password"));
        let e = options_from(vars(&with_file), Timeouts::REQUEST).unwrap_err();
        assert!(e.contains("MELT_DB_PASSWORD_FILE is refused"), "{e}");
        let mut with_password = BROKER.to_vec();
        with_password.push(("MELT_DB_PASSWORD", "hunter2"));
        let e = options_from(vars(&with_password), Timeouts::REQUEST).unwrap_err();
        assert!(e.contains("MELT_DB_PASSWORD is refused"), "{e}");
        assert!(!e.contains("hunter2"), "{e}");
        // A TCP host with no opt-in reaches Postgres with no credential manager: refused.
        let mut tcp = BROKER.to_vec();
        tcp[0] = ("MELT_DB_HOST", "127.0.0.1");
        assert!(options_from(vars(&tcp), Timeouts::REQUEST).is_err());
        for key in RETIRED_DB_KEYS {
            let mut stale = BROKER.to_vec();
            stale.push((key, "/run/secrets/db-password"));
            let e = options_from(vars(&stale), Timeouts::REQUEST).unwrap_err();
            assert!(e.starts_with(&format!("{key} is retired")), "{e}");
            // Alone, too: a stale setting never quietly turns the registry off.
            let e = options_from(vars(&[(key, "x")]), Timeouts::REQUEST).unwrap_err();
            assert!(e.starts_with(&format!("{key} is retired")), "{e}");
        }
    }

    #[test]
    fn the_lower_security_opt_in_carries_the_password_ccsd_set() {
        let set = [
            ("MELT_DB_CREDENTIALS", melt_pg::CredentialMode::ENVIRONMENT),
            ("MELT_DB_HOST", "127.0.0.1"),
            ("MELT_DB_PORT", "6553"),
            ("MELT_DB_USER", "app_rw"),
            ("MELT_DB_PASSWORD", "set-by-ccsd"),
            ("MELT_DB_NAME", "superfield_app"),
            ("PLATFORM_DB_TIMEOUT_SECS", "9"),
        ];
        let o = options_from(vars(&set), Timeouts::REQUEST)
            .unwrap()
            .unwrap();
        assert_eq!(o.password.expose(), "set-by-ccsd");
        assert_eq!(o.timeout, Some(std::time::Duration::from_secs(9)));
    }
}

#[cfg(test)]
mod timeout_tests {
    //! The session timeouts, through `options_from` and the registry's own connection, against a real Postgres.
    use super::*;
    use melt_runtime::testpg::{TestPg, USER};
    use std::time::Instant;

    #[test]
    fn the_client_waits_longer_than_the_server_and_the_setting_keeps_that_shape() {
        for t in [Timeouts::REQUEST, Timeouts::SEED] {
            assert!(t.client > t.statement, "{t:?}");
        }
        assert_eq!(
            Timeouts::REQUEST,
            Timeouts {
                client: Duration::from_secs(30),
                statement: Duration::from_secs(20)
            }
        );
        assert_eq!(
            Timeouts::SEED,
            Timeouts {
                client: Duration::from_secs(330),
                statement: Duration::from_secs(300)
            }
        );
        let secs = |client, statement| Timeouts {
            client: Duration::from_secs(client),
            statement: Duration::from_secs(statement),
        };
        // The setting is the client timeout; the server's is two thirds, rounded down, at least one second.
        for (set, want) in [
            ("30", secs(30, 20)),
            ("330", secs(330, 220)),
            ("10", secs(10, 6)),
            ("2", secs(2, 1)),
            ("1", secs(1, 1)),
        ] {
            assert_eq!(Timeouts::REQUEST.overridden_by(Some(set)), want, "{set}");
            assert_eq!(Timeouts::SEED.overridden_by(Some(set)), want, "{set}");
        }
        assert_eq!(Timeouts::SEED.overridden_by(None), Timeouts::SEED);
        assert_eq!(
            Timeouts::REQUEST.overridden_by(Some("soon")),
            Timeouts::REQUEST
        );
    }

    /// The settings for `pg`'s database `db`: the named lower-security opt-in, the password CCSD would set. The test
    /// stands in for CCSD.
    fn env_for<'a>(
        pg: &'a TestPg,
        db: &'a str,
        secs: &'a str,
    ) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| match k {
            "MELT_DB_CREDENTIALS" => Some(melt_pg::CredentialMode::ENVIRONMENT.to_string()),
            "MELT_DB_HOST" => Some(pg.host.to_string()),
            "MELT_DB_PORT" => Some(pg.port.to_string()),
            "MELT_DB_USER" => Some(USER.to_string()),
            "MELT_DB_PASSWORD" => Some(pg.password.clone()),
            "MELT_DB_NAME" => Some(db.to_string()),
            "PLATFORM_DB_TIMEOUT_SECS" => Some(secs.to_string()),
            _ => None,
        }
    }

    #[test]
    fn a_statement_over_the_limit_fails_with_the_named_error_and_the_defeat_fails_with_eagain() {
        let pg = melt_runtime::testpg::start();
        pg.psql("create database timeouts").unwrap();
        let mut c = Connection::connect(
            &options_from(env_for(&pg, "timeouts", "60"), Timeouts::SEED)
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        crate::seed::apply(&mut c).unwrap();
        drop(c);

        // The platform's path: 9 s for the client, so 6 s for the server.
        let opts = options_from(env_for(&pg, "timeouts", "9"), Timeouts::REQUEST)
            .unwrap()
            .unwrap();
        assert_eq!(opts.timeout, Some(Duration::from_secs(9)));
        assert_eq!(opts.statement_timeout, Some(Duration::from_secs(6)));
        let registry = Registry::open(opts).unwrap();
        let shown = registry
            .with(|c| c.query("show statement_timeout", &[]))
            .unwrap();
        assert_eq!(shown.rows[0][0].as_deref(), Some("6s"));
        let started = Instant::now();
        let e = registry
            .with(|c| c.query("select pg_sleep(60)", &[]))
            .unwrap_err();
        assert_eq!(e.sqlstate(), Some("57014"), "{e:?}");
        assert!(
            started.elapsed() < Duration::from_secs(9),
            "{:?}",
            started.elapsed()
        );
        // The named error leaves the session usable: the next statement runs on it.
        {
            let slot = registry.conn.lock().unwrap();
            assert!(!slot.as_ref().unwrap().is_broken());
        }
        let one = registry.with(|c| c.query("select 1", &[])).unwrap();
        assert_eq!(one.rows[0][0].as_deref(), Some("1"));

        // The defeat: the client gives up at 2 s, below the server's 20 s. The failure is the bare EAGAIN.
        let mut defeat = options_from(env_for(&pg, "timeouts", "2"), Timeouts::REQUEST)
            .unwrap()
            .unwrap();
        defeat.statement_timeout = Some(Duration::from_secs(20));
        let registry = Registry::open(defeat).unwrap();
        let e = registry
            .with(|c| c.query("select pg_sleep(10)", &[]))
            .unwrap_err();
        assert_eq!(e.sqlstate(), None, "{e:?}");
        match &e {
            PgError::Io(io) => {
                assert_eq!(io.kind(), std::io::ErrorKind::WouldBlock, "{e:?}");
                #[cfg(target_os = "linux")]
                assert_eq!(io.raw_os_error(), Some(11), "{e:?}");
            }
            other => panic!("expected the client's EAGAIN, got {other:?}"),
        }
    }
}
