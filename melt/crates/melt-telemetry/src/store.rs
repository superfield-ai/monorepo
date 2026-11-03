//! The `episodes` store on `melt-pg`. The schema and batch logic live in `anomaly::store`.

use anomaly::query::TraceQuery;
use anomaly::store::{Database, Session, StoreError};
use anomaly::{model::Row, store as inner};
use melt_pg::{Connection, PgError, Pool};
use std::ops::DerefMut;
use std::time::Duration;

pub use anomaly::model::TENANT_KEY;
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

    fn query(
        &mut self,
        sql: &str,
        params: &[Option<&str>],
    ) -> Result<Vec<Vec<Option<String>>>, StoreError> {
        // `melt-pg` binds every result column in text format, which is what `anomaly`'s SQL expects.
        Ok(self.0.query(sql, params).map_err(map_err)?.rows)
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

    fn query(
        &mut self,
        sql: &str,
        params: &[Option<&str>],
    ) -> Result<Vec<Vec<Option<String>>>, StoreError> {
        PgSession(&mut self.0).query(sql, params)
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

/// The cross-tier trace query on `melt-pg`. `pool` connects as a role that may read `episodes`; a role
/// without that grant is refused by the query, not by this constructor.
pub fn trace_query(pool: Pool) -> TraceQuery {
    TraceQuery::new(Box::new(PgDatabase(pool)))
}

/// The metric series query on `melt-pg`. `pool` connects as a role that may read `episodes`. The caller's tenant
/// and the label filter bound what it returns, not this constructor.
pub fn metric_query(pool: Pool) -> anomaly::metrics::MetricQuery {
    anomaly::metrics::MetricQuery::new(Box::new(PgDatabase(pool)))
}

/// The analysis cursor on `melt-pg`. `pool` connects as the app role, which reads spans and reads, inserts, and
/// updates the cursor row.
pub fn analyzer(
    pool: Pool,
    config: anomaly::analysis::AnalysisConfig,
) -> Result<anomaly::analysis::Analyzer, anomaly::analysis::AnalysisError> {
    anomaly::analysis::Analyzer::new(Box::new(PgDatabase(pool)), config)
}

/// The agent reading surface (`melt telemetry top|findings|search|trace|explain|changes`) on `melt-pg`. `pool`
/// connects as a role that may read `episodes`. `now_unix_nano` ends every window of the run.
pub fn agent(pool: Pool, now_unix_nano: i64) -> anomaly::agent::Agent {
    anomaly::agent::Agent::new(move || Box::new(PgDatabase(pool.clone())), now_unix_nano)
}

pub struct Store {
    pub(crate) inner: inner::Store,
    pub(crate) pool: Pool,
}

impl Store {
    /// `pool` connects as the app role to the app database.
    pub fn new(pool: Pool) -> Store {
        Store {
            inner: inner::Store::new(Box::new(PgDatabase(pool.clone()))),
            pool,
        }
    }

    /// Validate, scrub, and insert. Invalid rows are skipped and counted, never written.
    pub fn write(&self, rows: &[Row]) -> Result<(Written, usize), StoreError> {
        self.inner.write(rows)
    }

    /// Delete telemetry older than `before_unix_nano`, for every tenant (OBS-T-007).
    pub fn prune_before(&self, before_unix_nano: i64) -> Result<Written, StoreError> {
        self.inner.prune_before(before_unix_nano)
    }

    /// Delete one tenant's telemetry older than `before_unix_nano`.
    pub fn prune_tenant_before(
        &self,
        tenant: &str,
        before_unix_nano: i64,
    ) -> Result<Written, StoreError> {
        self.inner.prune_tenant_before(tenant, before_unix_nano)
    }

    /// Recompute every error rollup from the raw spans and logs, in one transaction.
    pub fn rebuild_rollups(&self) -> Result<anomaly::rollup::Rebuilt, StoreError> {
        self.inner.rebuild_rollups()
    }
}
