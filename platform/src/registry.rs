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
                "select expires_at from pairings where address = $1",
                &[Some(address)],
            )?;
            Ok(match r.rows.first().and_then(|row| row[0].as_deref()) {
                None => State::Unknown,
                Some(v) => State::of(v.parse().unwrap_or(0), now),
            })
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
