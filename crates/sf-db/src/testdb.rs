//! Test databases for sf-db and the crates built on it (nexum), from melt `testpg`.
//!
//! Every database test gets Postgres here and nowhere else (docs/architecture.md, "Nexum — Company Knowledge
//! Graph", "How a test gets a database"). The cluster runs [`PGVECTOR_IMAGE`], Postgres 16 with pgvector pinned by
//! digest, as a plain process of the invoking user, or as a container when the user is root. The harness applies the
//! master seed ([`crate::seed_sql`]) once per test binary, into a template, and every [`seeded`] database is a copy
//! of it. There is no connection-string override and no skip: a cluster that cannot start, or a seed that fails,
//! fails the test by name.
//!
//! Compiled for sf-db's own tests and behind the `testpg` feature, which nexum turns on in its dev-dependencies.
//! Production builds never link melt-runtime.

use melt_runtime::testpg::{self, SharedPg, TestDb, TestPg};

pub use melt_runtime::testpg::PGVECTOR_IMAGE;

/// The roles the master seed creates for the whole cluster, the same way on every run. The shared cluster tolerates
/// them and refuses any other role, so a test that creates a role of its own needs [`Cluster::start`].
pub const SEED_ROLES: &[&str] = &["superfield_admin"];

/// The template key of the seeded databases.
const SEED_TEMPLATE: &str = "superfield-master-seed";

fn shared() -> &'static SharedPg {
    testpg::shared_image(PGVECTOR_IMAGE, SEED_ROLES)
}

/// A database of the shared pgvector cluster, owned by one test. Dropping it drops the database.
pub struct Db {
    db: TestDb,
}

impl Db {
    /// The database's name.
    pub fn name(&self) -> &str {
        &self.db.name
    }

    /// A `postgres://` URL for this database, as the cluster's superuser.
    pub fn url(&self) -> String {
        url(
            self.db.host(),
            self.db.port(),
            self.db.password(),
            &self.db.name,
        )
    }

    /// A pool on this database. Keep the `Db` alive while the pool is used.
    pub async fn pool(&self) -> sqlx::PgPool {
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(5)
            .connect(&self.url())
            .await
            .unwrap_or_else(|e| panic!("connect to the test database {}: {e}", self.db.name))
    }
}

impl std::fmt::Debug for Db {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Db {{ name: {} }}", self.db.name)
    }
}

fn url(host: &str, port: u16, password: &str, database: &str) -> String {
    format!(
        "postgres://{}:{password}@{host}:{port}/{database}",
        testpg::USER
    )
}

/// A fresh database with the master seed applied. The first caller in a test binary seeds a template, and every
/// caller gets its own copy, so no test sees another's rows.
pub fn seeded() -> Db {
    let db = shared().database_from(SEED_TEMPLATE, |c| {
        c.batch_execute(&crate::seed_sql())
            .unwrap_or_else(|e| panic!("the master seed failed on the test cluster: {e}"));
    });
    Db { db }
}

/// A pgvector cluster of one test's own, for a test that changes roles. Roles belong to the cluster, so such a test
/// cannot share one. A test that runs the seed itself is one: the seed creates or alters `superfield_admin`, and two
/// seeds in two databases of one cluster collide on that role ("tuple concurrently updated"). Dropping it stops the
/// cluster.
pub struct Cluster {
    pg: TestPg,
}

impl Cluster {
    /// Start the cluster, or fail the test by name.
    pub fn start() -> Cluster {
        Cluster {
            pg: testpg::start_image(PGVECTOR_IMAGE),
        }
    }

    /// A `postgres://` URL for `database`, as the cluster's superuser.
    pub fn url(&self, database: &str) -> String {
        url(self.pg.host, self.pg.port, &self.pg.password, database)
    }

    /// Create an empty database named `name` and return a pool on it, as the superuser.
    pub async fn new_database(&self, name: &str) -> sqlx::PgPool {
        let admin = sqlx::PgPool::connect(&self.url(testpg::DATABASE))
            .await
            .unwrap_or_else(|e| panic!("connect to the test cluster: {e}"));
        sqlx::query(&format!("CREATE DATABASE \"{name}\""))
            .execute(&admin)
            .await
            .unwrap_or_else(|e| panic!("create database {name}: {e}"));
        admin.close().await;
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect(&self.url(name))
            .await
            .unwrap_or_else(|e| panic!("connect to {name}: {e}"))
    }

    /// A `postgres://` URL for `database`, as `role` with `password`.
    pub fn url_as(&self, role: &str, password: &str, database: &str) -> String {
        format!(
            "postgres://{role}:{password}@{}:{}/{database}",
            self.pg.host, self.pg.port
        )
    }

    /// The cluster's maintenance database, where a test may create its own.
    pub fn maintenance_database(&self) -> &'static str {
        testpg::DATABASE
    }

    /// The address the cluster listens on, inside this process's own network.
    pub fn host(&self) -> &'static str {
        self.pg.host
    }

    pub fn port(&self) -> u16 {
        self.pg.port
    }

    /// The superuser's name.
    pub fn user(&self) -> &'static str {
        testpg::USER
    }

    /// The superuser's password.
    pub fn password(&self) -> &str {
        &self.pg.password
    }
}

impl std::fmt::Debug for Cluster {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Cluster {{ port: {} }}", self.pg.port)
    }
}

pub use melt_runtime::testpg::ServerPrograms;

/// The Postgres programs of [`PGVECTOR_IMAGE`], for a test whose subject starts Postgres from a bin directory (the
/// daemon's [`crate::LocalPostgresProvisioner`]). Fails the test by name when they cannot be had.
pub fn server_programs() -> ServerPrograms {
    testpg::server_programs(PGVECTOR_IMAGE).unwrap_or_else(|e| {
        panic!("the Postgres programs of {PGVECTOR_IMAGE} are not usable: {e}. These tests cannot be skipped.")
    })
}
