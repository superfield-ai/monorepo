//! Provisioning Postgres databases per hosted application (blueprint DATA, ENV).
//!
//! Melt provisions a Postgres database per hosted app, and each app gets a credential
//! scoped to its own database only, issued under CCSD policy and following the master-seed
//! migration policy.
//!
//! # Invariants:
//! - **Database per app:** Each hosted app receives its own separate PostgreSQL database.
//! - **Scoped credential under CCSD policy:** The app receives a dedicated role with a random password.
//!   CONNECT on the database is revoked from PUBLIC and granted only to the app's role.
//!   CONNECT on the admin database (`postgres`) is revoked from PUBLIC.
//!   Neither app's credential can reach another app's database or the admin database.
//! - **Master seed migration policy:**
//!   The provisioner applies the master seed (`melt_data::seed::apply`) inside the app's database
//!   as the admin role before handing off the scoped credential.
//!   The database carries `schema_meta` recording the seed version.
//!   The admin owns the tables, and the app role receives least-privilege runtime grants:
//!   `SELECT, INSERT, UPDATE, DELETE` on tables, `USAGE` on sequences, and `USAGE` on `schema public`.
//!   The app role is `NOSUPERUSER NOCREATEDB NOCREATEROLE` and cannot perform DDL.
//! - **Idempotent by construction:** Provisioning the same app again converges safely without data loss.

use std::fmt;
use std::time::Duration;

use melt_core::Redacted;
use melt_cred::policy::{random_password, CcsdPolicy, PolicyViolation};
use melt_pg::escape::{quote_ident, quote_literal};
use melt_pg::{ConnectOptions, Connection, PgError};

use crate::seed::{self, Seed, SeedError};

#[derive(Debug)]
pub enum ProvisionError {
    Pg(PgError),
    Seed(SeedError),
    Policy(PolicyViolation),
    InvalidAppId(String),
    BadValue(&'static str),
    Secret(String),
}

impl fmt::Display for ProvisionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProvisionError::Pg(e) => write!(f, "postgres error: {e}"),
            ProvisionError::Seed(e) => write!(f, "seed error: {e}"),
            ProvisionError::Policy(e) => write!(f, "ccsd policy violation: {e}"),
            ProvisionError::InvalidAppId(m) => write!(f, "invalid app id: {m}"),
            ProvisionError::BadValue(m) => write!(f, "bad value for {m}"),
            ProvisionError::Secret(m) => write!(f, "secret generation failed: {m}"),
        }
    }
}

impl std::error::Error for ProvisionError {}

impl From<PgError> for ProvisionError {
    fn from(e: PgError) -> Self {
        ProvisionError::Pg(e)
    }
}

impl From<SeedError> for ProvisionError {
    fn from(e: SeedError) -> Self {
        ProvisionError::Seed(e)
    }
}

impl From<PolicyViolation> for ProvisionError {
    fn from(e: PolicyViolation) -> Self {
        ProvisionError::Policy(e)
    }
}

/// Normalize and validate an application identifier into a safe PostgreSQL identifier segment.
pub fn sanitize_app_id(app_id: &str) -> Result<String, ProvisionError> {
    if app_id.is_empty() || app_id.len() > 50 {
        return Err(ProvisionError::InvalidAppId(
            "app id must be between 1 and 50 characters".into(),
        ));
    }
    let mut out = String::new();
    for (i, b) in app_id.bytes().enumerate() {
        if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' {
            if i == 0 && !b.is_ascii_alphabetic() {
                return Err(ProvisionError::InvalidAppId(
                    "app id must start with an ASCII letter".into(),
                ));
            }
            if b == b'-' {
                out.push('_');
            } else {
                out.push((b as char).to_ascii_lowercase());
            }
        } else {
            return Err(ProvisionError::InvalidAppId(format!(
                "app id may only contain ASCII alphanumeric, dashes, and underscores: {app_id}"
            )));
        }
    }
    Ok(out)
}

/// Derive the PostgreSQL database name for an application.
pub fn database_name(clean_id: &str) -> String {
    if clean_id.starts_with("app_") {
        clean_id.to_string()
    } else {
        format!("app_{clean_id}")
    }
}

/// Derive the PostgreSQL runtime role name for an application.
pub fn role_name(clean_id: &str) -> String {
    let db = database_name(clean_id);
    format!("{db}_rw")
}

/// Request to provision a PostgreSQL database for a hosted application.
#[derive(Debug)]
pub struct AppProvisionRequest<'a> {
    /// Unique application identifier.
    pub app_id: &'a str,
    /// Optional custom master seed; if None, the default framework seed is applied.
    pub seed: Option<&'a Seed>,
    /// Optional pre-chosen password; if None, a random password is generated via OS entropy.
    pub password: Option<Redacted<String>>,
}

impl<'a> Clone for AppProvisionRequest<'a> {
    fn clone(&self) -> Self {
        Self {
            app_id: self.app_id,
            seed: self.seed,
            password: self
                .password
                .as_ref()
                .map(|p| Redacted::new(p.expose().clone())),
        }
    }
}

impl<'a> AppProvisionRequest<'a> {
    pub fn new(app_id: &'a str) -> Self {
        Self {
            app_id,
            seed: None,
            password: None,
        }
    }

    pub fn with_seed(mut self, seed: &'a Seed) -> Self {
        self.seed = Some(seed);
        self
    }

    pub fn with_password(mut self, password: Redacted<String>) -> Self {
        self.password = Some(password);
        self
    }
}

/// A credential issued under CCSD policy, scoped exclusively to an application's database.
#[derive(Debug)]
pub struct AppCredential {
    pub app_id: String,
    pub database: String,
    pub role: String,
    pub password: Redacted<String>,
    pub host: String,
    pub port: u16,
    pub policy: CcsdPolicy,
}

impl Clone for AppCredential {
    fn clone(&self) -> Self {
        Self {
            app_id: self.app_id.clone(),
            database: self.database.clone(),
            role: self.role.clone(),
            password: Redacted::new(self.password.expose().clone()),
            host: self.host.clone(),
            port: self.port,
            policy: self.policy.clone(),
        }
    }
}

impl AppCredential {
    /// Return the `ConnectOptions` scoped to this app's own database.
    pub fn connect_options(&self) -> ConnectOptions {
        ConnectOptions {
            host: self.host.clone(),
            port: self.port,
            user: self.role.clone(),
            password: Redacted::new(self.password.expose().clone()),
            database: self.database.clone(),
            timeout: Some(Duration::from_secs(30)),
            statement_timeout: None,
        }
    }

    /// Connect to the scoped database.
    pub fn connect(&self) -> Result<Connection, ProvisionError> {
        self.policy.check(&self.database, "connect")?;
        Connection::connect(&self.connect_options()).map_err(ProvisionError::Pg)
    }

    /// Attempt to connect to an explicit target database name.
    /// Checks CCSD policy first; if policy is violated (different database), returns `ProvisionError::Policy`.
    /// Even if policy were bypassed, PostgreSQL denies connection with SQLSTATE 42501.
    pub fn connect_to(&self, target_db: &str) -> Result<Connection, ProvisionError> {
        self.policy.check(target_db, "connect")?;
        let mut opts = self.connect_options();
        opts.database = target_db.to_string();
        Connection::connect(&opts).map_err(ProvisionError::Pg)
    }
}

/// Report returned when provisioning completes.
#[derive(Debug, Clone)]
pub struct ProvisionReport {
    pub app_id: String,
    pub database: String,
    pub role: String,
    pub seed_version: i32,
    pub seed_changed: bool,
    pub credential: AppCredential,
}

/// Provision a PostgreSQL database and role for a hosted application.
///
/// Follows the master-seed migration policy and issues credentials under CCSD policy.
/// Idempotent by construction: safe to call repeatedly for the same application.
pub fn provision(
    admin: &ConnectOptions,
    req: &AppProvisionRequest,
) -> Result<ProvisionReport, ProvisionError> {
    let clean_id = sanitize_app_id(req.app_id)?;
    let database = database_name(&clean_id);
    let role = role_name(&clean_id);

    if role == admin.user || database == admin.database {
        return Err(ProvisionError::InvalidAppId(
            "app database and role must be separated from admin".into(),
        ));
    }

    let password = match &req.password {
        Some(p) => Redacted::new(p.expose().clone()),
        None => {
            let pw = random_password().map_err(ProvisionError::Secret)?;
            Redacted::new(pw)
        }
    };

    // 1. Cluster level: connect to admin database to create role and database
    let mut admin_conn = Connection::connect(admin)?;

    let q_role = quote_ident(&role).map_err(|_| ProvisionError::BadValue("role"))?;
    let q_db = quote_ident(&database).map_err(|_| ProvisionError::BadValue("database"))?;
    let pw = quote_literal(password.expose()).map_err(|_| ProvisionError::BadValue("password"))?;

    let role_exists = !admin_conn
        .query("select 1 from pg_roles where rolname = $1", &[Some(&role)])?
        .rows
        .is_empty();
    let db_exists = !admin_conn
        .query(
            "select 1 from pg_database where datname = $1",
            &[Some(&database)],
        )?
        .rows
        .is_empty();

    if role_exists {
        admin_conn.batch_execute(&format!(
            "ALTER ROLE {q_role} WITH LOGIN PASSWORD {pw} NOSUPERUSER NOCREATEDB NOCREATEROLE"
        ))?;
    } else {
        admin_conn.batch_execute(&format!(
            "CREATE ROLE {q_role} WITH LOGIN PASSWORD {pw} NOSUPERUSER NOCREATEDB NOCREATEROLE"
        ))?;
    }

    if !db_exists {
        admin_conn.batch_execute(&format!("CREATE DATABASE {q_db}"))?;
    }

    // Revoke public connect from app database and grant exclusively to app role
    admin_conn.batch_execute(&format!("REVOKE CONNECT ON DATABASE {q_db} FROM PUBLIC"))?;
    admin_conn.batch_execute(&format!("GRANT CONNECT ON DATABASE {q_db} TO {q_role}"))?;

    // Also close admin database to PUBLIC so runtime role cannot reach it
    let q_admin_db =
        quote_ident(&admin.database).map_err(|_| ProvisionError::BadValue("admin database"))?;
    admin_conn.batch_execute(&format!(
        "REVOKE CONNECT ON DATABASE {q_admin_db} FROM PUBLIC"
    ))?;

    // 2. Database level: connect as admin into the app database to configure schema and apply master seed
    let mut in_db = Connection::connect(&ConnectOptions {
        host: admin.host.clone(),
        port: admin.port,
        user: admin.user.clone(),
        password: Redacted::new(admin.password.expose().clone()),
        database: database.clone(),
        timeout: admin.timeout,
        statement_timeout: admin.statement_timeout,
    })?;

    // Revoke schema public from PUBLIC, grant usage to role, and set default privileges
    in_db.batch_execute("REVOKE ALL ON SCHEMA public FROM PUBLIC")?;
    in_db.batch_execute(&format!("GRANT USAGE ON SCHEMA public TO {q_role}"))?;
    in_db.batch_execute(&format!(
        "ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO {q_role}"
    ))?;
    in_db.batch_execute(&format!(
        "ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT USAGE ON SEQUENCES TO {q_role}"
    ))?;

    // 3. Apply the master seed under the migration policy
    let default_seed = Seed {
        version: 1,
        statements: &[],
    };
    let seed = req.seed.unwrap_or(&default_seed);
    let applied = seed::apply(&mut in_db, seed)?;

    // 4. Grant privileges on all existing tables & sequences in public to role (for tables created by seed)
    in_db.batch_execute(&format!(
        "GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO {q_role}"
    ))?;
    in_db.batch_execute(&format!(
        "GRANT USAGE ON ALL SEQUENCES IN SCHEMA public TO {q_role}"
    ))?;

    // 5. Issue credential scoped under CCSD policy
    let policy = CcsdPolicy::for_app_database(req.app_id, &admin.host, admin.port, &database);
    let credential = AppCredential {
        app_id: req.app_id.to_string(),
        database: database.clone(),
        role: role.clone(),
        password,
        host: admin.host.clone(),
        port: admin.port,
        policy,
    };

    Ok(ProvisionReport {
        app_id: req.app_id.to_string(),
        database,
        role,
        seed_version: applied.version,
        seed_changed: applied.changed,
        credential,
    })
}

/// Deprovision an application's database and role. Idempotent.
pub fn deprovision(admin: &ConnectOptions, app_id: &str) -> Result<(), ProvisionError> {
    let clean_id = sanitize_app_id(app_id)?;
    let database = database_name(&clean_id);
    let role = role_name(&clean_id);

    let mut admin_conn = Connection::connect(admin)?;
    let q_role = quote_ident(&role).map_err(|_| ProvisionError::BadValue("role"))?;
    let q_db = quote_ident(&database).map_err(|_| ProvisionError::BadValue("database"))?;

    // Terminate existing connections to the database before dropping
    let _ = admin_conn.query(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = $1 AND pid <> pg_backend_pid()",
        &[Some(&database)],
    );

    admin_conn.batch_execute(&format!("DROP DATABASE IF EXISTS {q_db}"))?;
    admin_conn.batch_execute(&format!("DROP ROLE IF EXISTS {q_role}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_app_id_accepts_clean_ids() {
        assert_eq!(sanitize_app_id("web-app").unwrap(), "web_app");
        assert_eq!(sanitize_app_id("svc_1").unwrap(), "svc_1");
        assert_eq!(sanitize_app_id("AlphaBeta").unwrap(), "alphabeta");
    }

    #[test]
    fn sanitize_app_id_refuses_invalid_ids() {
        assert!(sanitize_app_id("").is_err());
        assert!(sanitize_app_id("123abc").is_err());
        assert!(sanitize_app_id("app; drop table").is_err());
        assert!(sanitize_app_id("-app").is_err());
    }

    #[test]
    fn names_are_derived_consistently() {
        assert_eq!(database_name("tenant_one"), "app_tenant_one");
        assert_eq!(database_name("app_tenant_one"), "app_tenant_one");
        assert_eq!(role_name("tenant_one"), "app_tenant_one_rw");
    }

    #[test]
    fn credential_connect_to_checks_policy() {
        // A port label only: the policy check refuses before any network call.
        const TEST_PORT: u16 = 49152;
        let policy = CcsdPolicy::for_app_database("alpha", "127.0.0.1", TEST_PORT, "app_alpha");
        let cred = AppCredential {
            app_id: "alpha".into(),
            database: "app_alpha".into(),
            role: "app_alpha_rw".into(),
            password: Redacted::new("pw".into()),
            host: "127.0.0.1".into(),
            port: TEST_PORT,
            policy,
        };
        // Connecting to other database violates policy before even hitting the network
        match cred.connect_to("app_beta") {
            Err(ProvisionError::Policy(PolicyViolation::DatabaseMismatch {
                expected_database,
                attempted_database,
            })) => {
                assert_eq!(expected_database, "app_alpha");
                assert_eq!(attempted_database, "app_beta");
            }
            _ => panic!("expected DatabaseMismatch policy error"),
        }
    }
}
