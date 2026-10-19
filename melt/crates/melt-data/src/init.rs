//! Layer one of the three schema layers: databases, roles, and grants (DATA-D-013, ENV-D-007).
//!
//! Runs once, with admin credentials, in the db-init job. It is idempotent, so a re-run is safe.
//! The admin owns every database and every table. The runtime roles never own anything, which is why
//! `audit_w` can be insert-only: it cannot grant itself more, and it cannot alter a table it does not own.
//!
//! | role          | database             | rights on tables created by the admin       |
//! |---------------|----------------------|----------------------------------------------|
//! | `app_rw`      | `superfield_app`     | select, insert, update, delete               |
//! | `analytics_w` | `superfield_analytics` | insert                                     |
//! | `audit_w`     | `superfield_audit`   | insert                                       |
//!
//! Each role can connect only to its own database.

use melt_core::Redacted;
use melt_pg::escape::{quote_ident, quote_literal};
use melt_pg::{ConnectOptions, Connection, PgError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rights {
    ReadWrite,
    InsertOnly,
}

#[derive(Debug, Clone)]
pub struct RoleSpec {
    pub role: String,
    pub database: String,
    pub rights: Rights,
}

/// Inserts into a serial column need the sequence, so every role gets USAGE on sequences.
const SEQUENCE_RIGHTS: &str = "USAGE";

/// The three roles the blueprint requires, with its default names.
pub fn default_roles() -> [RoleSpec; 3] {
    let spec = |role: &str, database: &str, rights| RoleSpec {
        role: role.into(),
        database: database.into(),
        rights,
    };
    [
        spec("app_rw", "superfield_app", Rights::ReadWrite),
        spec("analytics_w", "superfield_analytics", Rights::InsertOnly),
        spec("audit_w", "superfield_audit", Rights::InsertOnly),
    ]
}

/// The default roles with `_<suffix>` on every role and database name, so tests that run at once in one cluster do not
/// share a name. `default_roles_for("s1")` has the role `app_rw_s1` for the database `superfield_app_s1`.
pub fn default_roles_for(suffix: &str) -> [RoleSpec; 3] {
    default_roles().map(|r| RoleSpec {
        role: format!("{}_{suffix}", r.role),
        database: format!("{}_{suffix}", r.database),
        rights: r.rights,
    })
}

#[derive(Debug)]
pub enum InitError {
    Pg(PgError),
    /// A name or password contained a NUL byte.
    BadValue(&'static str),
    /// Two roles or two databases share a name.
    NotSeparated,
}

impl std::fmt::Display for InitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InitError::Pg(e) => write!(f, "{e}"),
            InitError::BadValue(w) => write!(f, "bad value for {w}"),
            InitError::NotSeparated => write!(f, "roles and databases must all be distinct"),
        }
    }
}

impl std::error::Error for InitError {}

impl From<PgError> for InitError {
    fn from(e: PgError) -> Self {
        InitError::Pg(e)
    }
}

fn ident(s: &str, what: &'static str) -> Result<String, InitError> {
    quote_ident(s).map_err(|_| InitError::BadValue(what))
}

/// SQL for the cluster-level part: role and database, run against the admin's own database.
/// `exists_*` come from catalog lookups, so the statements are only the missing ones.
pub fn cluster_sql(
    spec: &RoleSpec,
    password: &str,
    role_exists: bool,
    db_exists: bool,
) -> Result<Vec<String>, InitError> {
    let role = ident(&spec.role, "role")?;
    let db = ident(&spec.database, "database")?;
    let pw = quote_literal(password).map_err(|_| InitError::BadValue("password"))?;
    let mut out = Vec::new();
    // ALTER on re-run so a rotated password takes effect.
    out.push(if role_exists {
        format!("ALTER ROLE {role} WITH LOGIN PASSWORD {pw} NOSUPERUSER NOCREATEDB NOCREATEROLE")
    } else {
        format!("CREATE ROLE {role} WITH LOGIN PASSWORD {pw} NOSUPERUSER NOCREATEDB NOCREATEROLE")
    });
    if !db_exists {
        out.push(format!("CREATE DATABASE {db}"));
    }
    out.push(format!("REVOKE CONNECT ON DATABASE {db} FROM PUBLIC"));
    out.push(format!("GRANT CONNECT ON DATABASE {db} TO {role}"));
    Ok(out)
}

/// SQL for the database-level part, run inside the role's own database.
pub fn database_sql(spec: &RoleSpec) -> Result<Vec<String>, InitError> {
    let role = ident(&spec.role, "role")?;
    let table_rights = match spec.rights {
        Rights::ReadWrite => "SELECT, INSERT, UPDATE, DELETE",
        Rights::InsertOnly => "INSERT",
    };
    Ok(vec![
        "REVOKE ALL ON SCHEMA public FROM PUBLIC".to_string(),
        format!("GRANT USAGE ON SCHEMA public TO {role}"),
        format!(
            "ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT {table_rights} ON TABLES TO {role}"
        ),
        format!(
            "ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT {} ON SEQUENCES TO {role}",
            SEQUENCE_RIGHTS
        ),
        // Tables that already exist, for a re-run after layer two.
        format!("GRANT {table_rights} ON ALL TABLES IN SCHEMA public TO {role}"),
        format!(
            "GRANT {} ON ALL SEQUENCES IN SCHEMA public TO {role}",
            SEQUENCE_RIGHTS
        ),
    ])
}

fn exists(c: &mut Connection, sql: &str, name: &str) -> Result<bool, PgError> {
    Ok(!c.query(sql, &[Some(name)])?.rows.is_empty())
}

/// Key of the advisory lock that orders concurrent init runs on one cluster.
const ADMIN_DATABASE_LOCK: i64 = 0x6d65_6c74_696e_6974;

pub struct InitPlan {
    pub admin: ConnectOptions,
    pub roles: Vec<(RoleSpec, Redacted<String>)>,
}

/// Create or update roles, databases, and grants. Safe to run repeatedly.
pub fn run(plan: &InitPlan) -> Result<(), InitError> {
    let mut names = std::collections::HashSet::new();
    let mut dbs = std::collections::HashSet::new();
    for (s, _) in &plan.roles {
        if !names.insert(&s.role) || !dbs.insert(&s.database) {
            return Err(InitError::NotSeparated);
        }
        // A role named like the admin would have its own account altered to NOSUPERUSER.
        if s.role == plan.admin.user || s.database == plan.admin.database {
            return Err(InitError::NotSeparated);
        }
    }
    let mut admin = Connection::connect(&plan.admin)?;
    for (spec, password) in &plan.roles {
        let role_exists = exists(
            &mut admin,
            "select 1 from pg_roles where rolname = $1",
            &spec.role,
        )?;
        let db_exists = exists(
            &mut admin,
            "select 1 from pg_database where datname = $1",
            &spec.database,
        )?;
        for sql in cluster_sql(spec, password.expose(), role_exists, db_exists)? {
            admin.batch_execute(&sql)?;
        }
        let mut in_db = Connection::connect(&ConnectOptions {
            database: spec.database.clone(),
            host: plan.admin.host.clone(),
            user: plan.admin.user.clone(),
            password: Redacted::new(plan.admin.password.expose().clone()),
            port: plan.admin.port,
            timeout: plan.admin.timeout,
            statement_timeout: plan.admin.statement_timeout,
        })?;
        for sql in database_sql(spec)? {
            in_db.batch_execute(&sql)?;
        }
    }
    // The admin database, such as `postgres`, is open to PUBLIC by default. Close it, so a runtime role can log in
    // to its own database and nothing else. The admin owns it and keeps its access. Every init run on a cluster edits
    // this one catalog row, and two at once fail with "tuple concurrently updated", so the runs take turns. The lock
    // is held to the end of this one implicit transaction.
    let admin_db =
        quote_ident(&plan.admin.database).map_err(|_| InitError::BadValue("database"))?;
    admin.batch_execute(&format!(
        "SELECT pg_advisory_xact_lock({ADMIN_DATABASE_LOCK}); REVOKE CONNECT ON DATABASE {admin_db} FROM PUBLIC"
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn audit() -> RoleSpec {
        default_roles()[2].clone()
    }

    #[test]
    fn a_suffix_reaches_every_role_and_database_name() {
        let named = default_roles_for("s1");
        assert_eq!(named[0].role, "app_rw_s1");
        assert_eq!(named[2].database, "superfield_audit_s1");
        assert_eq!(named[1].rights, Rights::InsertOnly);
    }

    #[test]
    fn audit_role_is_insert_only() {
        let sql = database_sql(&audit()).unwrap().join(";");
        assert!(sql.contains("GRANT INSERT ON TABLES TO \"audit_w\""));
        assert!(!sql.contains("UPDATE") && !sql.contains("DELETE") && !sql.contains("TRUNCATE"));
    }

    #[test]
    fn create_versus_alter_and_database_creation() {
        let s = audit();
        let fresh = cluster_sql(&s, "pw", false, false).unwrap();
        assert!(fresh[0].starts_with("CREATE ROLE"));
        assert!(fresh.iter().any(|q| q.starts_with("CREATE DATABASE")));
        let again = cluster_sql(&s, "pw", true, true).unwrap();
        assert!(again[0].starts_with("ALTER ROLE"));
        assert!(!again.iter().any(|q| q.starts_with("CREATE DATABASE")));
    }

    #[test]
    fn password_is_escaped_and_roles_cannot_escalate() {
        let sql = cluster_sql(&audit(), "p'w\\x", false, false)
            .unwrap()
            .join(";");
        assert!(sql.contains("E'p''w\\\\x'"));
        assert!(sql.contains("NOSUPERUSER NOCREATEDB NOCREATEROLE"));
    }

    #[test]
    fn hostile_names_are_quoted_not_executed() {
        let bad = RoleSpec {
            role: "x\"; drop database y; --".into(),
            database: "d".into(),
            rights: Rights::InsertOnly,
        };
        let sql = cluster_sql(&bad, "pw", false, false).unwrap().join(";");
        assert!(sql.contains("\"x\"\"; drop database y; --\""));
    }

    #[test]
    fn a_role_that_is_the_admin_or_a_database_that_is_the_admin_database_is_refused() {
        let admin = |user: &str, db: &str| ConnectOptions {
            host: "127.0.0.1".into(),
            port: 1,
            user: user.into(),
            password: Redacted::new("x".into()),
            database: db.into(),
            timeout: None,
            statement_timeout: None,
        };
        let role = default_roles()[0].clone();
        for plan in [
            InitPlan {
                admin: admin(&role.role, "postgres"),
                roles: vec![(role.clone(), Redacted::new("a".into()))],
            },
            InitPlan {
                admin: admin("root", &role.database),
                roles: vec![(role.clone(), Redacted::new("a".into()))],
            },
        ] {
            assert!(matches!(run(&plan), Err(InitError::NotSeparated)));
        }
    }

    #[test]
    fn duplicate_names_are_refused_before_connecting() {
        let dup = default_roles()[0].clone();
        let plan = InitPlan {
            admin: ConnectOptions {
                host: "127.0.0.1".into(),
                port: 1,
                user: "u".into(),
                password: Redacted::new("x".into()),
                database: "d".into(),
                timeout: None,
                statement_timeout: None,
            },
            roles: vec![
                (dup.clone(), Redacted::new("a".into())),
                (dup, Redacted::new("b".into())),
            ],
        };
        assert!(matches!(run(&plan), Err(InitError::NotSeparated)));
    }
}
