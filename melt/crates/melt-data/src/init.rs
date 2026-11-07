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
//!
//! A role can also be granted per table, inside one application database (`Access::Tables`). Such a role gets no
//! default privileges, so a table it is not named on stays closed to it. Its grants need the tables to exist, so
//! they run after layer two, in `grant_tables`.
//!
//! The admin reaches each database it touches over a connection of its own: its own database, where roles and
//! databases are made, and each role's database, where the schema rights are set. `run` makes those connections from
//! one server address and password. `run_through` takes one connection per database, such as the admin role's CCSD
//! Postgres broker for that one database (ccsd ADR 0013, step 11), and holds no password. `melt init-host` uses it.

use melt_core::Redacted;
use melt_pg::escape::{quote_ident, quote_literal};
use melt_pg::{ConnectOptions, Connection, Grants, PgError};
use std::collections::BTreeMap;

pub use melt_pg::Rights;

/// One table a role may use, and how.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableGrant {
    pub table: String,
    pub rights: Rights,
}

/// Where a role's rights apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Access {
    /// Every table in the database, the ones the admin creates later included, through default privileges.
    Database(Rights),
    /// Only the listed tables. Nothing else in the database is granted to the role.
    Tables(Vec<TableGrant>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleSpec {
    pub role: String,
    pub database: String,
    pub access: Access,
}

impl RoleSpec {
    /// The rights to declare on this role's pool, so `Pools` can tell it from another role on the same database.
    pub fn grants(&self) -> Grants {
        match &self.access {
            Access::Database(_) => Grants::new(),
            Access::Tables(tables) => tables.iter().map(|g| (g.table.clone(), g.rights)).collect(),
        }
    }
}

/// Inserts into a serial column need the sequence, so every role that writes gets USAGE on sequences.
const SEQUENCE_RIGHTS: &str = "USAGE";

/// The three roles the blueprint requires, with its default names.
pub fn default_roles() -> [RoleSpec; 3] {
    let spec = |role: &str, database: &str, rights| RoleSpec {
        role: role.into(),
        database: database.into(),
        access: Access::Database(rights),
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
        access: r.access,
    })
}

#[derive(Debug)]
pub enum InitError {
    Pg(PgError),
    /// A name or password contained a NUL byte.
    BadValue(&'static str),
    /// Two roles share a name, or share a database without `may_share`.
    NotSeparated,
    /// A role lists the same table twice.
    DuplicateTable(String),
    /// A table grant names a table that does not exist in the role's database yet.
    MissingTable(String),
    /// The admin connections of `run_through` do not match the databases the plan touches. Names the database.
    AdminConnection(String),
}

impl std::fmt::Display for InitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InitError::Pg(e) => write!(f, "{e}"),
            InitError::BadValue(w) => write!(f, "bad value for {w}"),
            InitError::NotSeparated => write!(f, "roles must be distinct, and only per-table roles with different grants may share a database"),
            InitError::DuplicateTable(t) => write!(f, "table {t} is granted twice to one role"),
            InitError::MissingTable(t) => write!(f, "table {t} does not exist in the role's database"),
            InitError::AdminConnection(m) => f.write_str(m),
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

/// SQL for the database-level part, run inside the role's own database. It needs no table, so it runs in layer one.
pub fn database_sql(spec: &RoleSpec) -> Result<Vec<String>, InitError> {
    let role = ident(&spec.role, "role")?;
    let mut out = vec![
        "REVOKE ALL ON SCHEMA public FROM PUBLIC".to_string(),
        format!("GRANT USAGE ON SCHEMA public TO {role}"),
    ];
    match &spec.access {
        Access::Database(rights) => {
            let table_rights = rights.privileges();
            out.extend([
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
            ]);
        }
        // A role that moves from database-wide rights to table grants keeps nothing it no longer has.
        Access::Tables(_) => out.extend([
            format!("ALTER DEFAULT PRIVILEGES IN SCHEMA public REVOKE ALL ON TABLES FROM {role}"),
            format!(
                "ALTER DEFAULT PRIVILEGES IN SCHEMA public REVOKE ALL ON SEQUENCES FROM {role}"
            ),
            format!("REVOKE ALL ON ALL TABLES IN SCHEMA public FROM {role}"),
            format!("REVOKE ALL ON ALL SEQUENCES IN SCHEMA public FROM {role}"),
        ]),
    }
    Ok(out)
}

/// SQL for the per-table grants of one role, run inside its database once the tables exist. Empty for a role with
/// database-wide rights.
pub fn table_sql(spec: &RoleSpec) -> Result<Vec<String>, InitError> {
    let Access::Tables(tables) = &spec.access else {
        return Ok(Vec::new());
    };
    let role = ident(&spec.role, "role")?;
    let mut out = Vec::new();
    for g in tables {
        let table = ident(&g.table, "table")?;
        out.push(format!(
            "GRANT {} ON TABLE {table} TO {role}",
            g.rights.privileges()
        ));
    }
    // Inserts into a serial column draw from its sequence, so a role that writes gets USAGE on every sequence.
    if tables.iter().any(|g| g.rights.writes()) {
        out.push(format!(
            "GRANT {} ON ALL SEQUENCES IN SCHEMA public TO {role}",
            SEQUENCE_RIGHTS
        ));
    }
    Ok(out)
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

/// Two roles may share a database only when both are granted per table and their grants differ. Otherwise each role
/// has a database of its own, as the blueprint requires.
fn may_share(a: &RoleSpec, b: &RoleSpec) -> bool {
    matches!(a.access, Access::Tables(_))
        && matches!(b.access, Access::Tables(_))
        && a.grants() != b.grants()
}

/// Refuses a plan with a role used twice, a database shared without `may_share`, the admin's own role or database,
/// or a table granted twice.
fn validate(plan: &InitPlan) -> Result<(), InitError> {
    let mut names = std::collections::HashSet::new();
    for (i, (s, _)) in plan.roles.iter().enumerate() {
        if !names.insert(&s.role) {
            return Err(InitError::NotSeparated);
        }
        // A role named like the admin would have its own account altered to NOSUPERUSER.
        if s.role == plan.admin.user || s.database == plan.admin.database {
            return Err(InitError::NotSeparated);
        }
        for (t, _) in &plan.roles[..i] {
            if s.database == t.database && !may_share(s, t) {
                return Err(InitError::NotSeparated);
            }
        }
        if let Access::Tables(tables) = &s.access {
            let mut seen = std::collections::HashSet::new();
            for g in tables {
                if !seen.insert(&g.table) {
                    return Err(InitError::DuplicateTable(g.table.clone()));
                }
            }
        }
    }
    Ok(())
}

/// A connection as the admin to one database of the plan.
fn admin_in(plan: &InitPlan, database: &str) -> Result<Connection, PgError> {
    Connection::connect(&ConnectOptions {
        database: database.into(),
        host: plan.admin.host.clone(),
        user: plan.admin.user.clone(),
        password: Redacted::new(plan.admin.password.expose().clone()),
        port: plan.admin.port,
        timeout: plan.admin.timeout,
        statement_timeout: plan.admin.statement_timeout,
    })
}

/// Every database the plan touches as the admin: the admin's own first, then each role's, each once.
pub fn databases(plan: &InitPlan) -> Vec<String> {
    let mut out = vec![plan.admin.database.clone()];
    for (spec, _) in &plan.roles {
        if !out.contains(&spec.database) {
            out.push(spec.database.clone());
        }
    }
    out
}

/// Refuses, by database name, admin connections that miss a database the plan touches, name one it does not touch,
/// or are not the admin role on that very database.
fn check_admin_connections(
    plan: &InitPlan,
    per_database: &BTreeMap<String, ConnectOptions>,
) -> Result<(), InitError> {
    let needed = databases(plan);
    for db in &needed {
        let Some(o) = per_database.get(db) else {
            return Err(InitError::AdminConnection(format!(
                "no admin connection for database {db}: the admin reaches each database it touches over a connection of its own"
            )));
        };
        if o.database != *db || o.user != plan.admin.user {
            return Err(InitError::AdminConnection(format!(
                "the admin connection for database {db} logs in as {} to {}, not as the admin {} to {db}",
                o.user, o.database, plan.admin.user
            )));
        }
    }
    if let Some(db) = per_database.keys().find(|d| !needed.contains(d)) {
        return Err(InitError::AdminConnection(format!(
            "an admin connection names database {db}, which the plan does not touch; it touches {}",
            needed.join(", ")
        )));
    }
    Ok(())
}

/// Create or update roles, databases, and grants. Safe to run repeatedly. Table grants wait for `grant_tables`.
/// Every database is reached with `plan.admin`'s address and password, as the admin.
pub fn run(plan: &InitPlan) -> Result<(), InitError> {
    let per_database = databases(plan)
        .into_iter()
        .map(|db| {
            let o = ConnectOptions {
                database: db.clone(),
                host: plan.admin.host.clone(),
                user: plan.admin.user.clone(),
                password: Redacted::new(plan.admin.password.expose().clone()),
                port: plan.admin.port,
                timeout: plan.admin.timeout,
                statement_timeout: plan.admin.statement_timeout,
            };
            (db, o)
        })
        .collect();
    run_through(plan, &per_database)
}

/// [`run`] with one admin connection per database: `per_database[db]` reaches `db` as the admin, such as the admin
/// role's CCSD Postgres broker for that one database, which holds the password so this process holds none. From
/// `plan.admin` only the role and the admin's own database are read. Connections that miss a database the plan
/// touches, name another, or are not the admin on that database are refused by name before any connection is made.
pub fn run_through(
    plan: &InitPlan,
    per_database: &BTreeMap<String, ConnectOptions>,
) -> Result<(), InitError> {
    validate(plan)?;
    check_admin_connections(plan, per_database)?;
    let mut admin = Connection::connect(&per_database[&plan.admin.database])?;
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
        let mut in_db = Connection::connect(&per_database[&spec.database])?;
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

/// Apply the per-table grants of every `Access::Tables` role. Run after layer two has created the tables, with admin
/// credentials. It refuses a table that does not exist yet, so a grant cannot silently miss. Safe to run repeatedly.
pub fn grant_tables(plan: &InitPlan) -> Result<(), InitError> {
    validate(plan)?;
    for (spec, _) in &plan.roles {
        let Access::Tables(tables) = &spec.access else {
            continue;
        };
        let mut in_db = admin_in(plan, &spec.database)?;
        for g in tables {
            let found = exists(
                &mut in_db,
                "select 1 from pg_tables where schemaname = 'public' and tablename = $1",
                &g.table,
            )?;
            if !found {
                return Err(InitError::MissingTable(g.table.clone()));
            }
        }
        for sql in table_sql(spec)? {
            in_db.batch_execute(&sql)?;
        }
    }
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
        assert_eq!(named[1].access, Access::Database(Rights::InsertOnly));
    }

    #[test]
    fn audit_role_is_insert_only() {
        let sql = database_sql(&audit()).unwrap().join(";");
        assert!(sql.contains("GRANT INSERT ON TABLES TO \"audit_w\""));
        assert!(!sql.contains("UPDATE") && !sql.contains("DELETE") && !sql.contains("TRUNCATE"));
    }

    fn grant(table: &str, rights: Rights) -> TableGrant {
        TableGrant {
            table: table.into(),
            rights,
        }
    }

    fn history_role() -> RoleSpec {
        RoleSpec {
            role: "app_rw".into(),
            database: "app".into(),
            access: Access::Tables(vec![
                TableGrant {
                    table: "orders".into(),
                    rights: Rights::ReadWrite,
                },
                TableGrant {
                    table: "order_history".into(),
                    rights: Rights::InsertOnly,
                },
            ]),
        }
    }

    #[test]
    fn table_grants_name_each_table_and_grant_no_database_default() {
        let spec = history_role();
        let db = database_sql(&spec).unwrap().join(";");
        assert!(db.contains("REVOKE ALL ON ALL TABLES IN SCHEMA public FROM \"app_rw\""));
        assert!(!db.contains("ON TABLES TO") && !db.contains("ON ALL TABLES IN SCHEMA public TO"));
        let tables = table_sql(&spec).unwrap();
        assert_eq!(
            tables,
            vec![
                "GRANT SELECT, INSERT, UPDATE, DELETE ON TABLE \"orders\" TO \"app_rw\"",
                "GRANT INSERT ON TABLE \"order_history\" TO \"app_rw\"",
                "GRANT USAGE ON ALL SEQUENCES IN SCHEMA public TO \"app_rw\"",
            ]
        );
    }

    #[test]
    fn a_read_only_table_grant_gives_no_sequence_rights() {
        let spec = RoleSpec {
            role: "evaluator".into(),
            database: "app".into(),
            access: Access::Tables(vec![TableGrant {
                table: "snapshot".into(),
                rights: Rights::ReadOnly,
            }]),
        };
        assert_eq!(
            table_sql(&spec).unwrap(),
            vec!["GRANT SELECT ON TABLE \"snapshot\" TO \"evaluator\""]
        );
        assert!(table_sql(&audit()).unwrap().is_empty());
    }

    #[test]
    fn a_role_declares_the_grants_its_pool_is_built_with() {
        assert_eq!(
            history_role().grants().get("order_history"),
            Some(&Rights::InsertOnly)
        );
        assert!(audit().grants().is_empty());
    }

    #[test]
    fn roles_share_a_database_only_when_both_are_per_table_and_differ() {
        let evaluator = RoleSpec {
            role: "eval".into(),
            database: "app".into(),
            access: Access::Tables(vec![grant("snapshot", Rights::ReadOnly)]),
        };
        assert!(may_share(&history_role(), &evaluator));
        // The same grants are two copies of one role.
        let twin = RoleSpec {
            role: "twin".into(),
            ..history_role()
        };
        assert!(!may_share(&history_role(), &twin));
        // A database-wide role keeps a database of its own.
        assert!(!may_share(&audit(), &evaluator));
        assert!(!may_share(&audit(), &audit()));
    }

    #[test]
    fn a_table_granted_twice_is_refused_before_connecting() {
        let mut spec = history_role();
        if let Access::Tables(t) = &mut spec.access {
            t.push(TableGrant {
                table: "orders".into(),
                rights: Rights::ReadOnly,
            });
        }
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
            roles: vec![(spec, Redacted::new("a".into()))],
        };
        assert!(matches!(
            run(&plan),
            Err(InitError::DuplicateTable(t)) if t == "orders"
        ));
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
            access: Access::Database(Rights::InsertOnly),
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

    /// The admin on `db` over a port nothing serves, so reaching a connection would be a `Pg` error, not a refusal.
    fn admin_on(user: &str, db: &str) -> ConnectOptions {
        ConnectOptions {
            host: "/nonexistent/broker".into(),
            port: 1,
            user: user.into(),
            password: Redacted::new(String::new()),
            database: db.into(),
            timeout: None,
            statement_timeout: None,
        }
    }

    #[test]
    fn admin_connections_that_miss_widen_or_misname_a_database_are_refused_by_name_before_connecting(
    ) {
        let plan = InitPlan {
            admin: admin_on("postgres", "postgres"),
            roles: default_roles()
                .into_iter()
                .map(|r| (r, Redacted::new("pw".into())))
                .collect(),
        };
        assert_eq!(
            databases(&plan),
            [
                "postgres",
                "superfield_app",
                "superfield_analytics",
                "superfield_audit"
            ]
        );
        let all = || -> BTreeMap<String, ConnectOptions> {
            databases(&plan)
                .into_iter()
                .map(|d| (d.clone(), admin_on("postgres", &d)))
                .collect()
        };
        // Only the admin's own database: the first role database is named.
        let only_own: BTreeMap<_, _> = [("postgres".to_string(), admin_on("postgres", "postgres"))]
            .into_iter()
            .collect();
        let e = run_through(&plan, &only_own).unwrap_err().to_string();
        assert!(
            e.starts_with("no admin connection for database superfield_app"),
            "{e}"
        );
        // A database the plan does not touch.
        let mut wide = all();
        wide.insert("template1".into(), admin_on("postgres", "template1"));
        let e = run_through(&plan, &wide).unwrap_err().to_string();
        assert!(e.contains("names database template1"), "{e}");
        // A connection for one database that reaches another, or logs in as another role.
        let mut swapped = all();
        swapped.insert(
            "superfield_audit".into(),
            admin_on("postgres", "superfield_app"),
        );
        let e = run_through(&plan, &swapped).unwrap_err().to_string();
        assert!(e.contains("for database superfield_audit"), "{e}");
        let mut other_role = all();
        other_role.insert(
            "superfield_audit".into(),
            admin_on("app_rw", "superfield_audit"),
        );
        let e = run_through(&plan, &other_role).unwrap_err().to_string();
        assert!(e.contains("logs in as app_rw"), "{e}");
        // Defeat run: the full set passes the check and only then fails to connect.
        assert!(matches!(run_through(&plan, &all()), Err(InitError::Pg(_))));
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
