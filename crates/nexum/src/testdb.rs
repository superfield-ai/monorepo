//! Test databases for nexum, from melt `testpg`. nexum owns this harness.
//!
//! Every nexum database test gets Postgres here and nowhere else (docs/architecture.md, "How a test gets a
//! database"). The cluster runs [`PGVECTOR_IMAGE`], Postgres 16 with pgvector pinned by digest, as a plain process
//! of the invoking user, or as a container when the user is root. The harness applies nexum's own schema
//! (`seed/schema.sql`, [`seed_sql`]) once per test binary into a template, and every [`seeded`] database is a copy
//! of it. There is no connection-string override and no skip: a cluster that cannot start, or a seed that fails,
//! fails the test by name.
//!
//! Compiled for nexum's own tests and behind the `testpg` feature, which nexum's integration tests turn on through
//! the dev-dependency on itself. Production builds never link melt-runtime.

use melt_runtime::testpg::{self, SharedPg, TestDb};

pub use melt_runtime::testpg::PGVECTOR_IMAGE;

/// The roles the seed creates for the whole cluster. nexum's seed creates none.
pub const SEED_ROLES: &[&str] = &[];

/// The template key of the seeded databases.
const SEED_TEMPLATE: &str = "nexum-test-seed";

/// nexum's test schema: the `public.workspaces` tenant root, `forge.runtime_signals`, and the `nexum` schema.
pub fn seed_sql() -> &'static str {
    include_str!("../seed/schema.sql")
}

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
        format!(
            "postgres://{}:{}@{}:{}/{}",
            testpg::USER,
            self.db.password(),
            self.db.host(),
            self.db.port(),
            self.db.name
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

/// A fresh database with nexum's schema applied. The first caller in a test binary seeds a template, and every
/// caller gets its own copy, so no test sees another's rows.
pub fn seeded() -> Db {
    let db = shared().database_from(SEED_TEMPLATE, |c| {
        c.batch_execute(seed_sql())
            .unwrap_or_else(|e| panic!("nexum's test seed failed on the test cluster: {e}"));
    });
    Db { db }
}

#[cfg(test)]
mod tests {
    /// The seed nexum owns creates every table nexum reads and writes. A table missing here fails by name.
    #[tokio::test]
    async fn seed_has_the_nexum_tables() {
        let db = super::seeded();
        let pool = db.pool().await;
        for table in [
            "public.workspaces",
            "forge.runtime_signals",
            "nexum.corpora",
            "nexum.documents",
            "nexum.document_versions",
            "nexum.blocks",
            "nexum.version_blocks",
            "nexum.links",
            "nexum.entities",
            "nexum.relations",
            "nexum.corpus_access",
            "nexum.job_queue",
            "nexum.project_nodes",
            "nexum.page_revisions",
        ] {
            let found: Option<String> = sqlx::query_scalar("SELECT to_regclass($1)::text")
                .bind(table)
                .fetch_one(&pool)
                .await
                .expect("to_regclass");
            assert!(found.is_some(), "the nexum test seed lacks {table}");
        }
    }
}
