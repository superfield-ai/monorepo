//! The `episodes` store on `melt-pg`. The schema and batch logic live in `anomaly::store`.

use anomaly::store::{Database, Session, StoreError};
use anomaly::{model::Row, store as inner};
use melt_pg::{Connection, PgError, Pool};
use std::ops::DerefMut;
use std::time::Duration;

pub use anomaly::store::{grant_sql, NulByte, Written, EPISODES_DDL, MAX_BATCH};

fn map_err(e: PgError) -> StoreError {
    StoreError::new(e.sqlstate().map(str::to_string), e.to_string())
}

struct PgSession<'a>(&'a mut Connection);

impl Session for PgSession<'_> {
    fn execute(&mut self, sql: &str) -> Result<(), StoreError> {
        self.0.batch_execute(sql).map(|_| ()).map_err(map_err)
    }

    fn execute_params(&mut self, sql: &str, params: &[Option<&str>]) -> Result<usize, StoreError> {
        let rows = self.0.query(sql, params).map_err(map_err)?;
        Ok(rows.affected().unwrap_or(0) as usize)
    }
}

struct PooledSession<P>(P);

impl<P: DerefMut<Target = Connection>> Session for PooledSession<P> {
    fn execute(&mut self, sql: &str) -> Result<(), StoreError> {
        PgSession(&mut self.0).execute(sql)
    }

    fn execute_params(&mut self, sql: &str, params: &[Option<&str>]) -> Result<usize, StoreError> {
        PgSession(&mut self.0).execute_params(sql, params)
    }
}

struct PgDatabase(Pool);

impl Database for PgDatabase {
    fn session(&self, wait: Duration) -> Result<Box<dyn Session + '_>, StoreError> {
        let conn = self.0.get(wait).map_err(map_err)?;
        Ok(Box::new(PooledSession(conn)))
    }
}

/// Run the DDL and the grants as the admin.
pub fn apply(admin: &mut Connection, app_role: &str) -> Result<(), PgError> {
    inner::apply(&mut PgSession(admin), app_role).map_err(|e| match e.sqlstate {
        Some(code) => PgError::Server {
            code,
            severity: "ERROR".into(),
            message: e.message,
        },
        None => PgError::Protocol(e.message),
    })
}

pub struct Store(pub(crate) inner::Store);

impl Store {
    /// `pool` connects as the app role to the app database.
    pub fn new(pool: Pool) -> Store {
        Store(inner::Store::new(Box::new(PgDatabase(pool))))
    }

    /// Validate, scrub, and insert. Invalid rows are skipped and counted, never written.
    pub fn write(&self, rows: &[Row]) -> Result<(Written, usize), StoreError> {
        self.0.write(rows)
    }

    /// Delete telemetry older than `before_unix_nano` (OBS-T-007).
    pub fn prune_before(&self, before_unix_nano: i64) -> Result<Written, StoreError> {
        self.0.prune_before(before_unix_nano)
    }
}
