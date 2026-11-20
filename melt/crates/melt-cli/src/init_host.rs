//! First-boot setup of a host (blueprint ENV-C-026, C-027, C-028, DEPLOY-D on init). One recovery phrase becomes every
//! secret the app needs. Nothing else is stored, so the phrase is the root of trust and losing it means re-initialising.
//!
//! The phrase is read by this process and used in this process. It is never put in argv or the environment, and no child
//! process is started, so there is nothing to leak it to. Each database role password is 32 bytes from HKDF-SHA256 over
//! the phrase's entropy, bound to a purpose and an epoch. A new epoch rotates everything at once. The phrase, the
//! entropy, and every derived value are wiped when dropped.
//!
//! A database password always comes from a credential manager, and CCSD is Superfield's own (owner decisions of
//! 6 November 2026, `docs/decisions.md`). So every role password goes to CCSD over its socket and never to a file
//! (`docs/design/deploy.md`, "Database passwords"). By default each is a vault entry the CCSD Postgres broker reads
//! (`VaultImport`, ccsd ADR 0013). With the lower-security opt-in each is a static secret CCSD may set as an
//! environment variable at activation (`SecretStore`, ccsd ADR 0012). What lands on disk is the KMS master key only,
//! which is a key and not a password.
//!
//! The admin's password is never read here. It is in CCSD before the database is deployed, and this process reaches
//! Postgres only as the admin role through that role's CCSD brokers, one per database it touches (ccsd ADR 0013,
//! step 11; `docs/decisions.md`, 7 November 2026). A role's password goes to Postgres only as its SCRAM-SHA-256
//! verifier, and the run proves each role through the admin broker: Postgres holds exactly that verifier, and the role
//! may log in to its own database.
//!
//! The roles are the blueprint's three (`default_roles`) unless `--roles FILE` declares the app's own. The file is
//! YAML: a `roles` list whose entries name a `role`, its own `database`, and its `rights` on every table in it
//! (`read_write`, `insert_only` or `read_only`), the tables the admin creates later included. A bad file is refused by
//! name before any Postgres or CCSD change (`docs/design/deploy.md`, "Declared roles").
//!
//! A new epoch rotates the KMS master key without losing the old ones. Kms opens an envelope only with the version its
//! header names, so `--previous-keys FILE` hands init-host the key file of the epoch before, and the new
//! `kms/master.keys` holds every version from it plus the derived key at the new epoch, which is the highest and so
//! encrypts. Above epoch 1 the flag is required. The file is loaded and checked before Postgres or CCSD is touched,
//! and the new file is written atomically through `melt_cred::keyfile::write_atomic` (`docs/design/deploy.md`,
//! "Rotating the master key").

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hkdf::Hkdf;
use melt_auth::mnemonic::{self, MnemonicError};
use melt_core::Redacted;
use melt_cred::ccsd::{CcsdClient, CcsdError};
use melt_data::init::{
    databases, default_roles, run_through, Access, InitError, InitPlan, Rights, RoleSpec,
};
use melt_pg::{ConnectOptions, Connection};
use serde::Deserialize;
use sha2::Sha256;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use zeroize::Zeroizing;

const SALT: &[u8] = b"melt-init-host-v1";

/// The CCSD vault path of a role's password for the Postgres broker: `/melt/db/<role>`.
pub const BROKER_PATH_PREFIX: &str = "/melt/db/";
/// The CCSD static-secret path of a role's password for the lower-security environment opt-in: `/melt/db-env/<role>`.
/// A path that holds a broker's entry cannot hold a released secret (ccsd ADR 0012), so the two modes never share one.
pub const ENV_PATH_PREFIX: &str = "/melt/db-env/";
/// The provider identity the broker entries are imported under unless `--provider` names another. CCSD trusts a
/// broker UID for exactly one provider identity (`ccsd --pg-broker UID=PROVIDER`).
pub const DEFAULT_PROVIDER: &str = "melt-pg";
/// The tier of a broker entry. A database password is a Tier 1 static key held by the broker (ccsd ADR 0008).
pub const BROKER_TIER: u8 = 1;

/// How CCSD will hand a stored password to the workload that consumes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Delivery {
    /// The default: a vault entry for the CCSD Postgres broker of `provider`. The workload never holds the password.
    Broker { provider: String },
    /// The lower-security opt-in: a static secret CCSD sets as an environment variable at activation. The workload
    /// holds the password.
    EnvLowerSecurity,
}

impl Delivery {
    /// The CCSD path that holds `role`'s password in this mode.
    pub fn path(&self, role: &str) -> String {
        match self {
            Delivery::Broker { .. } => format!("{BROKER_PATH_PREFIX}{role}"),
            Delivery::EnvLowerSecurity => format!("{ENV_PATH_PREFIX}{role}"),
        }
    }

    fn describe(&self) -> String {
        match self {
            Delivery::Broker { provider } => {
                format!("ccsd-broker, vault entries for the Postgres broker of provider {provider}")
            }
            Delivery::EnvLowerSecurity => "ccsd-env-lower-security, static secrets CCSD sets as an environment variable at activation. Lower security: the workload holds the password".into(),
        }
    }
}

/// Where the role passwords go: the CCSD daemon's socket, as one of its `--admin` UIDs.
#[derive(Clone, Debug)]
pub struct CcsdTarget {
    pub socket: PathBuf,
    /// The workload UID that consumes the passwords. CCSD holds each entry for this UID alone.
    pub owner_uid: u32,
    pub delivery: Delivery,
    pub timeout: Duration,
}

/// The longest socket path a Unix socket address holds.
const MAX_SOCKET_PATH: usize = 107;

/// One CCSD Postgres broker endpoint: the socket `<endpoint>/.s.PGSQL.<socket>`. `socket` is a number in a file name and
/// opens no TCP port.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrokerEndpoint {
    pub endpoint: PathBuf,
    pub socket: u16,
}

impl BrokerEndpoint {
    pub fn path(&self) -> PathBuf {
        self.endpoint.join(format!(".s.PGSQL.{}", self.socket))
    }
}

/// How this process reaches Postgres: as the admin role, through that role's CCSD brokers, one per database it
/// touches. A broker serves one role on one database and holds the password, so this process holds none.
#[derive(Clone, Debug)]
pub struct AdminBrokers {
    /// The admin role every broker logs in as.
    pub user: String,
    /// The admin's own database, where roles and databases are made.
    pub database: String,
    /// Each database and the admin broker that serves it.
    pub brokers: BTreeMap<String, BrokerEndpoint>,
    pub timeout: Duration,
}

impl AdminBrokers {
    /// The connection to `database` through its broker, with no password.
    fn options(&self, database: &str, b: &BrokerEndpoint) -> ConnectOptions {
        ConnectOptions {
            host: b.endpoint.display().to_string(),
            port: b.socket,
            user: self.user.clone(),
            password: Redacted::new(String::new()),
            database: database.into(),
            timeout: Some(self.timeout),
            statement_timeout: None,
        }
    }

    /// Refuses, by database name and before any change, brokers that miss a database in `needed`, name one outside
    /// it, are not an absolute endpoint with a usable socket name, share a socket, or have nothing listening.
    fn check(&self, needed: &[String]) -> Result<(), InitHostError> {
        let refuse = |m: String| Err(InitHostError::Broker(m));
        for db in needed {
            if !self.brokers.contains_key(db) {
                return refuse(format!(
                    "no admin broker for database {db}: name it with --admin-broker {db}=<endpoint>:<socket>. init-host reaches each database it touches only through the admin role's CCSD broker for that database"
                ));
            }
        }
        if let Some(db) = self.brokers.keys().find(|d| !needed.contains(d)) {
            return refuse(format!(
                "--admin-broker {db}: init-host touches no database {db}. It touches {}",
                needed.join(", ")
            ));
        }
        let mut seen: BTreeMap<PathBuf, &str> = BTreeMap::new();
        for (db, b) in &self.brokers {
            if !b.endpoint.is_absolute() {
                return refuse(format!(
                    "--admin-broker {db}: the endpoint must be an absolute path, not {}",
                    b.endpoint.display()
                ));
            }
            if b.socket == 0 {
                return refuse(format!(
                    "--admin-broker {db}: the socket number must be 1 to 65535"
                ));
            }
            let path = b.path();
            if path.as_os_str().len() > MAX_SOCKET_PATH {
                return refuse(format!(
                    "--admin-broker {db}: the socket path {} is longer than {MAX_SOCKET_PATH} bytes",
                    path.display()
                ));
            }
            if let Some(other) = seen.insert(path.clone(), db) {
                return refuse(format!(
                    "--admin-broker {other} and {db} name one socket, {}. A broker serves one database",
                    path.display()
                ));
            }
        }
        for (db, b) in &self.brokers {
            use std::os::unix::fs::FileTypeExt;
            let listening = fs::symlink_metadata(b.path())
                .map(|m| m.file_type().is_socket())
                .unwrap_or(false);
            if !listening {
                return refuse(format!(
                    "--admin-broker {db}: no CCSD Postgres broker listens at {}. Start ccsd-pg-broker for the admin role {} on database {db} first",
                    b.path().display(),
                    self.user
                ));
            }
        }
        Ok(())
    }
}

pub struct InitHost {
    pub admin: AdminBrokers,
    /// Where the KMS master key file is written. It must not exist yet, or be an empty directory.
    pub out_dir: PathBuf,
    /// Rotation counter, at least 1. A new epoch gives new passwords and a new master key.
    pub epoch: u32,
    pub ccsd: CcsdTarget,
    /// The roles file. `None` creates the blueprint's three default roles.
    pub roles: Option<PathBuf>,
    /// The key file of the epoch before. Required above epoch 1: its every version is carried into the new file.
    pub previous_keys: Option<PathBuf>,
}

#[derive(Debug)]
pub struct Report {
    pub roles: Vec<String>,
    /// Each CCSD path a password was stored at, with the version CCSD gave it. Never a value.
    pub stored: Vec<(String, u64)>,
    pub files: Vec<PathBuf>,
    pub epoch: u32,
}

#[derive(Debug)]
pub enum InitHostError {
    Phrase(MnemonicError),
    Init(InitError),
    /// A role does not hold its derived password, or may not log in to its own database.
    Verify(String),
    /// The admin brokers are missing, wrong, or not listening. Names the database.
    Broker(String),
    Io(String),
    OutDir(&'static str),
    Epoch,
    /// CCSD did not store a password. Names the path, never the value.
    Ccsd(String),
    /// The roles file cannot be read or is refused. Names the fault.
    Roles(String),
    /// `--previous-keys` is missing above epoch 1, or its file cannot be used. Names the cause, never a key.
    PreviousKeys(String),
}

impl std::fmt::Display for InitHostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InitHostError::Phrase(e) => write!(f, "recovery phrase: {e}"),
            InitHostError::Init(e) => write!(f, "database setup: {e}"),
            InitHostError::Verify(m) => {
                write!(f, "a role cannot log in with its derived password: {m}")
            }
            InitHostError::Broker(m) => f.write_str(m),
            InitHostError::Io(m) => write!(f, "could not write secrets: {m}"),
            InitHostError::OutDir(m) => f.write_str(m),
            InitHostError::Epoch => f.write_str("the epoch must be at least 1"),
            InitHostError::Ccsd(m) => write!(f, "could not store a password in CCSD: {m}"),
            InitHostError::Roles(m) => write!(f, "roles file: {m}"),
            InitHostError::PreviousKeys(m) => write!(f, "--previous-keys: {m}"),
        }
    }
}

impl std::error::Error for InitHostError {}

/// 32 bytes bound to `purpose` and `epoch`. Different purposes and epochs never give the same bytes.
pub fn derive(
    entropy: &[u8; mnemonic::ENTROPY_LEN],
    purpose: &str,
    epoch: u32,
) -> Zeroizing<[u8; 32]> {
    let hk = Hkdf::<Sha256>::new(Some(SALT), entropy);
    let mut out = Zeroizing::new([0u8; 32]);
    hk.expand(format!("epoch:{epoch}:{purpose}").as_bytes(), out.as_mut())
        .expect("32 bytes is a valid HKDF output length");
    out
}

/// A database password: 43 URL-safe characters, so it needs no quoting anywhere.
pub fn role_password(
    entropy: &[u8; mnemonic::ENTROPY_LEN],
    role: &str,
    epoch: u32,
) -> Zeroizing<String> {
    Zeroizing::new(
        URL_SAFE_NO_PAD.encode(derive(entropy, &format!("db-role:{role}"), epoch).as_ref()),
    )
}

fn check_out_dir(dir: &Path) -> Result<(), InitHostError> {
    match fs::symlink_metadata(dir) {
        Ok(m) if m.file_type().is_symlink() => {
            return Err(InitHostError::OutDir(
                "the output directory is a symbolic link",
            ))
        }
        Ok(m) if !m.is_dir() => return Err(InitHostError::OutDir("the output path is a file")),
        Ok(_) => {
            let empty = fs::read_dir(dir)
                .map_err(|e| InitHostError::Io(e.to_string()))?
                .next()
                .is_none();
            if !empty {
                return Err(InitHostError::OutDir(
                    "the output directory is not empty, and secrets are never overwritten",
                ));
            }
        }
        Err(_) => {}
    }
    Ok(())
}

fn prepare_out_dir(dir: &Path) -> Result<(), InitHostError> {
    check_out_dir(dir)?;
    for sub in ["", "kms"] {
        let path = dir.join(sub);
        if !path.exists() {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&path)
                .map_err(|e| InitHostError::Io(e.to_string()))?;
        }
    }
    Ok(())
}

/// Every master key from the key file of the epoch before, checked before anything is changed. Above epoch 1 the file
/// is required, and each of its versions must be below the new epoch, which has to be the highest so it encrypts.
fn previous_keys_of(cfg: &InitHost) -> Result<MasterKeys, InitHostError> {
    let Some(path) = &cfg.previous_keys else {
        if cfg.epoch > 1 {
            return Err(InitHostError::PreviousKeys(format!(
                "epoch {} needs --previous-keys naming the key file of the epoch before, so data sealed under an older master key still opens",
                cfg.epoch
            )));
        }
        return Ok(Vec::new());
    };
    let keys = melt_cred::keyfile::read(path)
        .map_err(|e| InitHostError::PreviousKeys(format!("{}: {e}", path.display())))?;
    if let Some(top) = keys
        .iter()
        .map(|(v, _)| *v)
        .filter(|v| *v >= cfg.epoch)
        .max()
    {
        return Err(InitHostError::PreviousKeys(format!(
            "{} holds key version {top}, at or above the new epoch {}. The new epoch must be the highest version",
            path.display(),
            cfg.epoch
        )));
    }
    Ok(keys)
}

/// Master keys by version. Each key is wiped when dropped.
type MasterKeys = Vec<(u32, Zeroizing<[u8; melt_cred::kms::KEY_LEN]>)>;

/// Write the key file: every previous version plus the derived key at the epoch. No password is ever a file.
fn write_files(
    cfg: &InitHost,
    entropy: &[u8; mnemonic::ENTROPY_LEN],
    previous: &[(u32, Zeroizing<[u8; melt_cred::kms::KEY_LEN]>)],
) -> Result<Vec<PathBuf>, InitHostError> {
    let mut keys: MasterKeys = previous.iter().map(|(v, k)| (*v, k.clone())).collect();
    keys.push((cfg.epoch, derive(entropy, "kms-master", cfg.epoch)));
    let path = cfg.out_dir.join("kms").join("master.keys");
    melt_cred::keyfile::write_atomic(&path, &keys).map_err(|e| InitHostError::Io(e.to_string()))?;
    Ok(vec![path])
}

/// Store every `(role, password)` in CCSD as `target` says, in order. A vault that exists already is used as it is.
/// Each store is one CCSD commit, so a failure part way leaves the earlier ones stored: running again with the same
/// phrase and epoch stores the same passwords as new versions.
fn store_in_ccsd(
    target: &CcsdTarget,
    passwords: &[(String, Zeroizing<String>)],
) -> Result<Vec<(String, u64)>, InitHostError> {
    let connect = || {
        CcsdClient::connect(&target.socket, target.timeout).map_err(|e| {
            InitHostError::Ccsd(format!("cannot reach {}: {e}", target.socket.display()))
        })
    };
    let mut client = connect()?;
    match client.vault_init() {
        Ok(()) => {}
        // The client drops its connection after a refusal, so the stores go on a new one.
        Err(e) if e.is_vault_exists() => client = connect()?,
        Err(e) => return Err(InitHostError::Ccsd(format!("vault init: {e}"))),
    }
    let mut stored = Vec::new();
    for (role, password) in passwords {
        let path = target.delivery.path(role);
        let version = match &target.delivery {
            Delivery::Broker { provider } => client.vault_import(
                target.owner_uid,
                &path,
                BROKER_TIER,
                provider,
                password.as_bytes(),
            ),
            Delivery::EnvLowerSecurity => {
                client.secret_store(target.owner_uid, &path, password.as_bytes())
            }
        }
        .map_err(|e: CcsdError| InitHostError::Ccsd(format!("{path}: {e}")))?;
        stored.push((path, version));
    }
    Ok(stored)
}

/// Proves through the admin's broker that Postgres holds `verifier` as `role`'s password and lets `role` log in to
/// `database`. Names the role and the check, never a value.
fn verify_role(
    admin: &mut Connection,
    role: &str,
    verifier: &str,
    database: &str,
) -> Result<(), InitHostError> {
    let rows = admin
        .query(
            "select (rolpassword = $2)::text, \
             (rolcanlogin and rolconnlimit <> 0 and (rolvaliduntil is null or rolvaliduntil > now()))::text, \
             has_database_privilege(rolname, $3, 'CONNECT')::text \
             from pg_authid where rolname = $1",
            &[Some(role), Some(verifier), Some(database)],
        )
        .map_err(|e| InitHostError::Verify(format!("{role}: {e}")))?;
    let Some(row) = rows.rows.first() else {
        return Err(InitHostError::Verify(format!(
            "{role}: the role does not exist"
        )));
    };
    let yes = |i: usize| row.get(i).and_then(|v| v.as_deref()) == Some("true");
    if !yes(0) {
        return Err(InitHostError::Verify(format!(
            "{role}: Postgres does not hold the verifier of its derived password"
        )));
    }
    if !yes(1) {
        return Err(InitHostError::Verify(format!(
            "{role}: the role may not log in (no LOGIN, a connection limit of 0, or an expired password)"
        )));
    }
    if !yes(2) {
        return Err(InitHostError::Verify(format!(
            "{role}: the role may not connect to {database}"
        )));
    }
    Ok(())
}

/// The roles file: `roles`, a list of roles, each with a database of its own. Unknown fields are refused.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RolesFile {
    roles: Vec<DeclaredRole>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeclaredRole {
    role: String,
    database: String,
    rights: DeclaredRights,
}

/// A role's rights on every table in its database. Only whole-database rights: per-table grants need the tables,
/// which do not exist before the migrations run.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum DeclaredRights {
    ReadWrite,
    InsertOnly,
    ReadOnly,
}

/// Parses a roles file and refuses, by name, an empty list, an empty name or one with a NUL byte, a role declared
/// twice, two roles on one database, and the admin's own role or database. It changes nothing.
pub fn parse_roles(text: &str, admin: &AdminBrokers) -> Result<Vec<RoleSpec>, InitHostError> {
    let refuse = |m: String| Err(InitHostError::Roles(m));
    let file: RolesFile =
        serde_saphyr::from_str(text).map_err(|e| InitHostError::Roles(e.to_string()))?;
    if file.roles.is_empty() {
        return refuse("it declares no roles".into());
    }
    let mut specs: Vec<RoleSpec> = Vec::new();
    for d in file.roles {
        for (what, v) in [("role", &d.role), ("database", &d.database)] {
            if v.is_empty() || v.contains('\0') {
                return refuse(format!("a {what} name is empty or holds a NUL byte"));
            }
        }
        if d.role == admin.user {
            return refuse(format!(
                "role {} is the admin role, which init-host never alters",
                d.role
            ));
        }
        if d.database == admin.database {
            return refuse(format!(
                "role {} names database {}, the admin's own database. Each declared role has a database of its own",
                d.role, d.database
            ));
        }
        if specs.iter().any(|s| s.role == d.role) {
            return refuse(format!("role {} is declared twice", d.role));
        }
        if let Some(s) = specs.iter().find(|s| s.database == d.database) {
            return refuse(format!(
                "roles {} and {} share database {}. Each declared role has a database of its own",
                s.role, d.role, d.database
            ));
        }
        let rights = match d.rights {
            DeclaredRights::ReadWrite => Rights::ReadWrite,
            DeclaredRights::InsertOnly => Rights::InsertOnly,
            DeclaredRights::ReadOnly => Rights::ReadOnly,
        };
        specs.push(RoleSpec {
            role: d.role,
            database: d.database,
            access: Access::Database(rights),
        });
    }
    Ok(specs)
}

/// The roles this run creates: the roles file's, or the blueprint's three without one.
fn roles_of(cfg: &InitHost) -> Result<Vec<RoleSpec>, InitHostError> {
    match &cfg.roles {
        None => Ok(default_roles().to_vec()),
        Some(path) => {
            let text = fs::read_to_string(path).map_err(|e| {
                InitHostError::Roles(format!("cannot read {}: {e}", path.display()))
            })?;
            parse_roles(&text, &cfg.admin)
        }
    }
}

/// Create the roles and databases through the admin brokers, prove each role holds its derived password, store every
/// role password in CCSD, and write the KMS key file. The admin's password is never read.
pub fn run(cfg: &InitHost, phrase: &str) -> Result<Report, InitHostError> {
    if cfg.epoch == 0 {
        return Err(InitHostError::Epoch);
    }
    let specs = roles_of(cfg)?;
    let entropy = mnemonic::parse(phrase).map_err(InitHostError::Phrase)?;
    let previous = previous_keys_of(cfg)?;
    check_out_dir(&cfg.out_dir)?;
    let passwords: Vec<Zeroizing<String>> = specs
        .iter()
        .map(|s| role_password(&entropy, &s.role, cfg.epoch))
        .collect();
    // Postgres gets each password as its verifier, which it stores unchanged, so the password never crosses the wire.
    let verifiers: Vec<String> = passwords
        .iter()
        .map(|p| melt_pg::scram_verifier(p))
        .collect();
    let plan = InitPlan {
        // Only the role and its own database are read from here. Every connection is a broker's.
        admin: ConnectOptions {
            host: String::new(),
            port: 0,
            user: cfg.admin.user.clone(),
            password: Redacted::new(String::new()),
            database: cfg.admin.database.clone(),
            timeout: Some(cfg.admin.timeout),
            statement_timeout: None,
        },
        roles: specs
            .iter()
            .zip(&verifiers)
            .map(|(s, v)| (s.clone(), Redacted::new(v.clone())))
            .collect(),
    };
    let needed = databases(&plan);
    cfg.admin.check(&needed)?;
    let per_database: BTreeMap<String, ConnectOptions> = cfg
        .admin
        .brokers
        .iter()
        .map(|(db, b)| (db.clone(), cfg.admin.options(db, b)))
        .collect();
    run_through(&plan, &per_database).map_err(InitHostError::Init)?;

    // Prove every role before anything is stored, so a half-set-up host never holds passwords that do not work.
    let mut admin = Connection::connect(&per_database[&cfg.admin.database]).map_err(|e| {
        InitHostError::Verify(format!("the admin broker of {}: {e}", cfg.admin.database))
    })?;
    for (spec, verifier) in specs.iter().zip(&verifiers) {
        verify_role(&mut admin, &spec.role, verifier, &spec.database)?;
    }

    // Only the roles' passwords. The admin's is in CCSD already, and its brokers read it from there.
    let to_store: Vec<(String, Zeroizing<String>)> = specs
        .iter()
        .zip(&passwords)
        .map(|(s, p)| (s.role.clone(), p.clone()))
        .collect();
    let stored = store_in_ccsd(&cfg.ccsd, &to_store)?;

    prepare_out_dir(&cfg.out_dir)?;
    let files = write_files(cfg, &entropy, &previous)?;
    Ok(Report {
        roles: specs.iter().map(|s| s.role.clone()).collect(),
        stored,
        files,
        epoch: cfg.epoch,
    })
}

/// `<database>=<endpoint>:<socket>`, the value of `--admin-broker`. The socket number follows the last `:`.
fn parse_admin_broker(v: &str) -> Result<(String, BrokerEndpoint), String> {
    let bad = || format!("--admin-broker must be <database>=<endpoint>:<socket>, not {v}");
    let (db, rest) = v.split_once('=').ok_or_else(bad)?;
    let (endpoint, socket) = rest.rsplit_once(':').ok_or_else(bad)?;
    if db.is_empty() || endpoint.is_empty() {
        return Err(bad());
    }
    let socket: u16 = socket.parse().map_err(|_| bad())?;
    Ok((
        db.to_string(),
        BrokerEndpoint {
            endpoint: PathBuf::from(endpoint),
            socket,
        },
    ))
}

/// The command line: `melt init-host --out DIR --ccsd-socket PATH --owner-uid UID --admin-broker DB=ENDPOINT:SOCKET...
/// [--roles FILE] [--provider NAME] [--ccsd-env-lower-security] [--user U] [--database D] [--epoch N]
/// [--previous-keys FILE] [--generate]`.
/// `--roles` declares the app's roles. Without it init-host creates the blueprint's three. `--previous-keys` names the
/// key file of the epoch before, and is required above epoch 1.
/// One `--admin-broker` names the admin role's CCSD broker for each database init-host touches: the admin's own
/// database and each role's. The phrase comes from standard input, and never from an argument or the environment.
/// Standard input holds nothing else, and nothing at all with `--generate`: no admin password is read. Returns what to
/// print. With `--generate` that is the new phrase, shown once, after everything succeeded.
pub fn cli(args: &[String], input: &str) -> Result<String, String> {
    let (mut out, mut generate) = (None::<String>, false);
    let mut brokers: BTreeMap<String, BrokerEndpoint> = BTreeMap::new();
    let (mut user, mut database, mut epoch) =
        ("postgres".to_string(), "postgres".to_string(), 1u32);
    let (mut socket, mut owner_uid, mut provider, mut env_opt_in) =
        (None::<String>, None::<u32>, None::<String>, false);
    let (mut roles, mut previous_keys) = (None::<PathBuf>, None::<PathBuf>);
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut value = |name: &str| {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{name} needs a value"))
        };
        match flag.as_str() {
            "--generate" => generate = true,
            "--host" | "--port" => return Err(format!(
                "{flag} is refused: init-host reaches Postgres only through the admin role's CCSD brokers. Name one per database with --admin-broker <database>=<endpoint>:<socket>"
            )),
            "--admin-broker" => {
                let (db, b) = parse_admin_broker(&value("--admin-broker")?)?;
                if brokers.insert(db.clone(), b).is_some() {
                    return Err(format!(
                        "--admin-broker {db} is named twice. A database has one admin broker"
                    ));
                }
            }
            "--user" => user = value("--user")?,
            "--database" => database = value("--database")?,
            "--out" => out = Some(value("--out")?),
            "--ccsd-socket" => socket = Some(value("--ccsd-socket")?),
            "--provider" => provider = Some(value("--provider")?),
            "--roles" => roles = Some(PathBuf::from(value("--roles")?)),
            "--previous-keys" => previous_keys = Some(PathBuf::from(value("--previous-keys")?)),
            "--ccsd-env-lower-security" => env_opt_in = true,
            "--owner-uid" => {
                owner_uid = Some(
                    value("--owner-uid")?
                        .parse()
                        .map_err(|_| "--owner-uid must be a numeric UID")?,
                )
            }
            "--epoch" => {
                epoch = value("--epoch")?
                    .parse()
                    .map_err(|_| "--epoch must be a whole number, 1 or more")?
            }
            other => return Err(format!("unknown option {other}")),
        }
    }
    let out = out.ok_or("--out is required")?;
    let socket = socket.ok_or(
        "--ccsd-socket is required: every database password is stored in CCSD, never in a file",
    )?;
    if !Path::new(&socket).is_absolute() {
        return Err("--ccsd-socket must be an absolute path".into());
    }
    let owner_uid = owner_uid
        .ok_or("--owner-uid is required: the workload UID CCSD holds the passwords for")?;
    if owner_uid == 0 {
        return Err("--owner-uid must not be root".into());
    }
    let delivery = match (env_opt_in, provider) {
        (true, Some(_)) => return Err(
            "--provider names the broker's provider, and --ccsd-env-lower-security uses no broker"
                .into(),
        ),
        (true, None) => Delivery::EnvLowerSecurity,
        (false, p) => Delivery::Broker {
            provider: p.unwrap_or_else(|| DEFAULT_PROVIDER.to_string()),
        },
    };
    if brokers.is_empty() {
        return Err("--admin-broker is required: init-host reaches Postgres only through the admin role's CCSD broker for each database it touches, and reads no admin password".into());
    }
    let mut lines = input.lines();
    let phrase = if generate {
        None
    } else {
        let line = lines
            .next()
            .ok_or("the recovery phrase must be the first line of standard input")?;
        Some(Zeroizing::new(line.to_string()))
    };
    // Anything more is refused unread: the old form put the admin password here.
    if lines.any(|l| !l.trim().is_empty()) {
        return Err(if generate {
            "standard input must be empty with --generate. init-host reads no admin password: the admin role's CCSD brokers hold it".into()
        } else {
            "standard input holds only the recovery phrase. init-host reads no admin password: the admin role's CCSD brokers hold it".into()
        });
    }
    let (phrase, generated) = match phrase {
        Some(p) => (p, false),
        None => (mnemonic::generate().map_err(|e| e.to_string())?.0, true),
    };
    let cfg = InitHost {
        admin: AdminBrokers {
            user,
            database,
            brokers,
            timeout: Duration::from_secs(30),
        },
        out_dir: PathBuf::from(out),
        epoch,
        ccsd: CcsdTarget {
            socket: PathBuf::from(socket),
            owner_uid,
            delivery,
            timeout: Duration::from_secs(30),
        },
        roles,
        previous_keys,
    };
    let report = run(&cfg, &phrase).map_err(|e| e.to_string())?;
    let mut text = format!(
        "initialised {} roles at epoch {}\nstored in CCSD for UID {} as {}:\n{}\n{}\n",
        report.roles.len(),
        report.epoch,
        cfg.ccsd.owner_uid,
        cfg.ccsd.delivery.describe(),
        report
            .stored
            .iter()
            .map(|(p, v)| format!("{p} version {v}"))
            .collect::<Vec<_>>()
            .join("\n"),
        report
            .files
            .iter()
            .map(|f| f.display().to_string())
            .collect::<Vec<_>>()
            .join("\n")
    );
    if generated {
        text.push_str(&format!(
            "\nRECOVERY PHRASE. It is shown once and stored nowhere. Losing it means re-initialising.\n{}\n",
            phrase.as_str()
        ));
    }
    Ok(text)
}

#[cfg(test)]
#[path = "../tests/support_ccsd/mod.rs"]
mod ccsd_support;

#[cfg(test)]
mod tests {
    use super::*;
    use melt_runtime::testpg::{start, TestPg, DATABASE, USER};
    use std::os::unix::fs::PermissionsExt;

    use super::ccsd_support::{
        files_holding, me, AdminBrokers as Served, Dir, TestCcsd, ADMIN_BROKER_SOCKET, PROVIDER,
    };

    const DBS: [(&str, &str); 3] = [
        ("app_rw", "superfield_app"),
        ("analytics_w", "superfield_analytics"),
        ("audit_w", "superfield_audit"),
    ];
    /// The admin role's vault entry, imported by the administrator before init-host runs.
    const ADMIN_PATH: &str = "/melt/db/postgres";
    /// Every database init-host touches as the admin: its own, then each role's.
    const ADMIN_DBS: [&str; 4] = [
        DATABASE,
        "superfield_app",
        "superfield_analytics",
        "superfield_audit",
    ];

    /// A direct admin login, for the test's own checks. init-host never gets one.
    fn admin(pg: &TestPg) -> ConnectOptions {
        ConnectOptions {
            host: pg.host.into(),
            port: pg.port,
            user: USER.into(),
            password: Redacted::new(pg.password.clone()),
            database: DATABASE.into(),
            timeout: Some(Duration::from_secs(30)),
            statement_timeout: None,
        }
    }

    fn upstream(pg: &TestPg) -> std::net::SocketAddr {
        format!("{}:{}", pg.host, pg.port).parse().unwrap()
    }

    /// One host: Postgres, CCSD holding the admin's password as the administrator imported it before the first
    /// deploy, and the admin role's brokers on every database init-host touches. Fields drop in order, brokers first.
    struct Fx {
        served: Served,
        c: TestCcsd,
        pg: TestPg,
    }

    /// CCSD's policy lets this UID reach every role's broker path, the admin's included.
    fn fx() -> Fx {
        fx_on(&ADMIN_DBS)
    }

    /// [`fx`] with the admin role's brokers on `databases`.
    fn fx_on(databases: &[&str]) -> Fx {
        let pg = start();
        let c = TestCcsd::start(upstream(&pg), &["/melt/db/**"]);
        c.import(ADMIN_PATH, &pg.password);
        let served = c.admin_brokers(ADMIN_PATH, USER, databases);
        Fx { served, c, pg }
    }

    /// The roles an app declares in its roles file: role, its database, its rights.
    const DECLARED: [(&str, &str, &str); 3] = [
        ("carbon_rw", "carbon_app", "read_write"),
        ("carbon_ingest_w", "carbon_ingest", "insert_only"),
        ("carbon_ro", "carbon_report", "read_only"),
    ];
    /// Every database init-host touches with the declared roles: the admin's own, then each role's.
    const DECLARED_DBS: [&str; 4] = [DATABASE, "carbon_app", "carbon_ingest", "carbon_report"];

    /// A roles file holding `text`, in a scratch directory of its own.
    fn roles_file(tag: &str, text: &str) -> PathBuf {
        let dir = scratch(&format!("roles-{tag}"));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("roles.yaml");
        fs::write(&path, text).unwrap();
        path
    }

    /// The roles file of [`DECLARED`].
    fn declared_yaml() -> String {
        let mut text = String::from("roles:\n");
        for (role, db, rights) in DECLARED {
            text.push_str(&format!(
                "  - role: {role}\n    database: {db}\n    rights: {rights}\n"
            ));
        }
        text
    }

    /// init-host on the brokers of [`DECLARED_DBS`] with the roles file `file`.
    fn declared_host(fx: &Fx, out: &Path, file: &Path) -> InitHost {
        InitHost {
            admin: brokers_of(fx, &DECLARED_DBS),
            roles: Some(file.to_path_buf()),
            ..host(fx, out, 1)
        }
    }

    /// init-host's setting for the brokers of `fx`, only those of `databases`.
    fn brokers_of(fx: &Fx, databases: &[&str]) -> AdminBrokers {
        AdminBrokers {
            user: USER.into(),
            database: DATABASE.into(),
            brokers: fx
                .served
                .endpoints
                .iter()
                .filter(|(db, _)| databases.contains(&db.as_str()))
                .map(|(db, d)| {
                    (
                        db.clone(),
                        BrokerEndpoint {
                            endpoint: d.0.clone(),
                            socket: ADMIN_BROKER_SOCKET,
                        },
                    )
                })
                .collect(),
            timeout: Duration::from_secs(30),
        }
    }

    fn target(c: &TestCcsd, delivery: Delivery) -> CcsdTarget {
        CcsdTarget {
            socket: c.socket.clone(),
            owner_uid: me(),
            delivery,
            timeout: Duration::from_secs(30),
        }
    }

    fn broker() -> Delivery {
        Delivery::Broker {
            provider: PROVIDER.into(),
        }
    }

    fn host(fx: &Fx, out: &Path, epoch: u32) -> InitHost {
        InitHost {
            admin: brokers_of(fx, &ADMIN_DBS),
            out_dir: out.to_path_buf(),
            epoch,
            ccsd: target(&fx.c, broker()),
            roles: None,
            previous_keys: None,
        }
    }

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("melt-init-host-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    fn login(
        pg: &TestPg,
        role: &str,
        password: &str,
        db: &str,
    ) -> Result<Connection, melt_pg::PgError> {
        Connection::connect(&ConnectOptions {
            user: role.into(),
            password: Redacted::new(password.into()),
            database: db.into(),
            ..admin(pg)
        })
    }

    fn phrase() -> Zeroizing<String> {
        mnemonic::generate().unwrap().0
    }

    fn password_of(p: &str, role: &str, epoch: u32) -> Zeroizing<String> {
        role_password(&mnemonic::parse(p).unwrap(), role, epoch)
    }

    /// The versions CCSD holds of the admin's entry. The administrator imported one.
    fn admin_versions(c: &TestCcsd) -> Vec<u64> {
        c.rt.inspect_secret(me(), ADMIN_PATH)
            .unwrap()
            .iter()
            .map(|i| i.version)
            .collect()
    }

    /// How many roles named `role` the cluster has.
    fn roles_named(pg: &TestPg, role: &str) -> String {
        let mut a = Connection::connect(&admin(pg)).unwrap();
        let rows = a
            .query(
                "select count(*)::text from pg_roles where rolname = $1",
                &[Some(role)],
            )
            .unwrap();
        rows.rows[0][0].clone().unwrap()
    }

    /// The first phrase word that `text` holds as a whole token. Tokens split on whitespace and on ':', so a word
    /// inside a path or a sentence is not a token. A secret is one long token and never equals a phrase word.
    fn written_word<'a>(phrase: &'a str, text: &str) -> Option<&'a str> {
        let tokens: Vec<&str> = text
            .split(|c: char| c.is_whitespace() || c == ':')
            .collect();
        phrase.split(' ').find(|w| tokens.contains(w))
    }

    #[test]
    fn a_phrase_word_counts_as_written_only_as_a_whole_token() {
        let phrase = "master abandon abandon";
        assert_eq!(written_word(phrase, "a master b"), Some("master"));
        assert_eq!(written_word(phrase, "1:abandon"), Some("abandon"));
        assert_eq!(
            written_word(phrase, "1:masterhex"),
            None,
            "a word inside a secret is not a leak"
        );
        assert_eq!(
            written_word(phrase, "/x/kms/master.keys"),
            None,
            "a word inside fixed text is not a leak"
        );
        assert_eq!(written_word(phrase, "1:deadbeef"), None);
    }

    #[test]
    fn derivation_is_deterministic_and_separates_purposes_roles_and_epochs() {
        let e = [7u8; 32];
        assert_eq!(*derive(&e, "a", 1), *derive(&e, "a", 1));
        assert_ne!(*derive(&e, "a", 1), *derive(&e, "b", 1), "purposes differ");
        assert_ne!(*derive(&e, "a", 1), *derive(&e, "a", 2), "epochs differ");
        assert_ne!(
            *derive(&e, "a", 1),
            *derive(&[8u8; 32], "a", 1),
            "phrases differ"
        );
        let roles = ["app_rw", "analytics_w", "audit_w"];
        let pw: Vec<_> = roles.iter().map(|r| role_password(&e, r, 1)).collect();
        assert!(
            pw[0] != pw[1] && pw[1] != pw[2] && pw[0] != pw[2],
            "no two roles share a password"
        );
        assert_eq!(pw[0].len(), 43);
        assert!(
            pw[0]
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "needs no quoting"
        );
        assert_ne!(
            *derive(&e, "kms-master", 1),
            *derive(&e, "db-role:kms-master", 1)
        );
    }

    #[test]
    fn the_hkdf_output_matches_an_independent_computation() {
        // Known answer: HKDF-SHA256 with salt "melt-init-host-v1", ikm 32 bytes of 0x07, info "epoch:1:a".
        // Computed with Python's hmac and hashlib, not with this crate.
        let out = derive(&[7u8; 32], "a", 1);
        let hex: String = out.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "3e52db0a29b8156821704595bf765017b1f443abc3a790727592fa85d973063d"
        );
    }

    /// Every role password is a CCSD vault entry for the workload's UID and the broker's provider, and no file
    /// anywhere holds one. The run reached Postgres through the admin brokers alone: it was given no server address
    /// and no admin password, and the admin's entry in CCSD is still the one version the administrator imported.
    #[test]
    fn a_phrase_creates_working_roles_through_admin_brokers_and_stores_every_role_password_in_ccsd_never_in_a_file(
    ) {
        let fx = fx();
        let (pg, c) = (&fx.pg, &fx.c);
        let out = scratch("ok");
        let p = phrase();
        let report = run(&host(&fx, &out, 1), &p).unwrap();
        assert_eq!(report.roles, ["app_rw", "analytics_w", "audit_w"]);
        let paths: Vec<&str> = report.stored.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(
            paths,
            [
                "/melt/db/app_rw",
                "/melt/db/analytics_w",
                "/melt/db/audit_w"
            ],
            "the admin's password is never imported again"
        );
        assert_eq!(admin_versions(c), [1], "the admin's entry is untouched");
        for path in &paths {
            assert_eq!(
                c.entries(path),
                [(me(), BROKER_TIER, PROVIDER.to_string())],
                "{path}"
            );
        }
        // Each password works for its own database and no other.
        for (role, db) in DBS {
            let pw = password_of(&p, role, 1);
            assert!(login(pg, role, &pw, db).is_ok(), "{role}");
            for (_, other) in DBS.iter().filter(|(_, d)| *d != db) {
                assert!(
                    login(pg, role, &pw, other).is_err(),
                    "{role} reached {other}"
                );
            }
        }
        // Postgres holds each role's SCRAM verifier, never the password itself.
        let mut a = Connection::connect(&admin(pg)).unwrap();
        for (role, _) in DBS {
            let rows = a
                .query(
                    "select rolpassword from pg_authid where rolname = $1",
                    &[Some(role)],
                )
                .unwrap();
            let stored = rows.rows[0][0].clone().unwrap();
            assert!(stored.starts_with("SCRAM-SHA-256$4096:"), "{role}");
            assert!(!stored.contains(password_of(&p, role, 1).as_str()));
        }
        // The only file is the key file: no db directory, no password file.
        assert_eq!(report.files, [out.join("kms").join("master.keys")]);
        assert!(!out.join("db").exists(), "a db directory was written");
        for d in [out.clone(), out.join("kms")] {
            assert_eq!(
                fs::metadata(&d).unwrap().permissions().mode() & 0o777,
                0o700,
                "{d:?}"
            );
        }
        assert_eq!(
            fs::metadata(&report.files[0]).unwrap().permissions().mode() & 0o777,
            0o600
        );
        melt_cred::keyfile::load(&out.join("kms").join("master.keys")).unwrap();
        // No password is in any file: not the output, not CCSD's store (it holds ciphertext), not its socket dir,
        // not a broker's endpoint.
        let mut every = vec![pg.password.clone()];
        every.extend(DBS.iter().map(|(r, _)| password_of(&p, r, 1).to_string()));
        let mut dirs = vec![out.clone(), c.store.0.clone(), c.sock_dir.0.clone()];
        dirs.extend(fx.served.endpoints.iter().map(|(_, d)| d.0.clone()));
        for pw in &every {
            for dir in &dirs {
                assert_eq!(
                    files_holding(dir, pw.as_bytes()),
                    Vec::<PathBuf>::new(),
                    "a password is in a file under {dir:?}"
                );
            }
        }
        // The phrase is in no file and not in the report.
        let mut all = String::new();
        for line in fs::read_to_string(&report.files[0])
            .unwrap()
            .lines()
            .filter(|l| !l.starts_with('#'))
        {
            all.push_str(line);
            all.push('\n');
        }
        all.push_str(&format!("{report:?}"));
        if let Some(word) = written_word(&p, &all) {
            panic!("phrase word {word} was written");
        }
        for pw in &every {
            assert!(!all.contains(pw.as_str()), "a password is in the report");
        }
        let _ = fs::remove_dir_all(&out);
    }

    /// A roles file replaces the three defaults: each declared role is made on its own database with its rights on
    /// the tables the admin creates later, logs in with its derived password, and has its password in CCSD.
    #[test]
    fn a_roles_file_creates_each_declared_role_with_its_rights_and_stores_its_password_in_ccsd() {
        let fx = fx_on(&DECLARED_DBS);
        let (pg, c) = (&fx.pg, &fx.c);
        let out = scratch("declared");
        let file = roles_file("declared", &declared_yaml());
        let p = phrase();
        let report = run(&declared_host(&fx, &out, &file), &p).unwrap();
        assert_eq!(report.roles, ["carbon_rw", "carbon_ingest_w", "carbon_ro"]);
        let paths: Vec<&str> = report.stored.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(
            paths,
            [
                "/melt/db/carbon_rw",
                "/melt/db/carbon_ingest_w",
                "/melt/db/carbon_ro"
            ]
        );
        for path in &paths {
            assert_eq!(
                c.entries(path),
                [(me(), BROKER_TIER, PROVIDER.to_string())],
                "{path}"
            );
        }
        assert_eq!(admin_versions(c), [1], "the admin's entry is untouched");
        // The defaults are not made, and CCSD holds nothing for them.
        for (role, _) in DBS {
            assert_eq!(roles_named(pg, role), "0", "{role} was created");
            assert!(c.entries(&format!("/melt/db/{role}")).is_empty(), "{role}");
        }
        // Each role logs in to its own database with its derived password, and to no other.
        for (role, db, _) in DECLARED {
            let pw = password_of(&p, role, 1);
            assert!(login(pg, role, &pw, db).is_ok(), "{role}");
            for (_, other, _) in DECLARED.iter().filter(|(_, d, _)| *d != db) {
                assert!(
                    login(pg, role, &pw, other).is_err(),
                    "{role} reached {other}"
                );
            }
        }
        // The admin creates a table in each database after the run, as a migration does.
        for (_, db, _) in DECLARED {
            let mut a = Connection::connect(&ConnectOptions {
                database: db.into(),
                ..admin(pg)
            })
            .unwrap();
            a.batch_execute("create table t (id serial primary key, v text)")
                .unwrap();
            a.batch_execute("insert into t (v) values ('seed')")
                .unwrap();
        }
        let as_role =
            |role: &str, db: &str| login(pg, role, &password_of(&p, role, 1), db).unwrap();
        let denied = |r: Result<melt_pg::Rows, melt_pg::PgError>, what: &str| {
            let e = r.expect_err(what);
            assert_eq!(e.sqlstate(), Some("42501"), "{what}: {e}");
        };
        let mut rw = as_role("carbon_rw", "carbon_app");
        rw.batch_execute("insert into t (v) values ('a')").unwrap();
        assert_eq!(
            rw.query("select count(*)::text from t", &[]).unwrap().rows[0][0].as_deref(),
            Some("2")
        );
        rw.batch_execute("update t set v = 'b' where v = 'a'")
            .unwrap();
        rw.batch_execute("delete from t where v = 'b'").unwrap();
        let mut ingest = as_role("carbon_ingest_w", "carbon_ingest");
        ingest
            .batch_execute("insert into t (v) values ('a')")
            .unwrap();
        denied(
            ingest.query("select v from t", &[]),
            "the insert_only role read a row",
        );
        let mut ro = as_role("carbon_ro", "carbon_report");
        assert_eq!(
            ro.query("select v from t", &[]).unwrap().rows[0][0].as_deref(),
            Some("seed")
        );
        denied(
            ro.batch_execute("insert into t (v) values ('a')"),
            "the read_only role wrote a row",
        );
        let _ = fs::remove_dir_all(&out);
        let _ = fs::remove_dir_all(file.parent().unwrap());
    }

    /// Every malformed roles file is refused by the name of its fault before any role is made or password stored.
    #[test]
    fn a_bad_roles_file_is_refused_by_name_before_any_change() {
        let fx = fx_on(&DECLARED_DBS);
        let out = scratch("bad-roles");
        let p = phrase();
        let entry = |role: &str, db: &str, rights: &str| {
            format!("  - role: {role}\n    database: {db}\n    rights: {rights}\n")
        };
        let cases = [
            (
                "an unknown field",
                format!(
                    "roles:\n{}    schema: public\n",
                    entry("carbon_rw", "carbon_app", "read_write")
                ),
                "schema",
            ),
            (
                "an unknown top-level field",
                format!(
                    "roles:\n{}extra: 1\n",
                    entry("carbon_rw", "carbon_app", "read_write")
                ),
                "extra",
            ),
            (
                "an unknown rights value",
                format!("roles:\n{}", entry("carbon_rw", "carbon_app", "admin")),
                "admin",
            ),
            (
                "a repeated role",
                format!(
                    "roles:\n{}{}",
                    entry("carbon_rw", "carbon_app", "read_write"),
                    entry("carbon_rw", "carbon_ingest", "insert_only")
                ),
                "role carbon_rw is declared twice",
            ),
            (
                "two roles on one database",
                format!(
                    "roles:\n{}{}",
                    entry("carbon_rw", "carbon_app", "read_write"),
                    entry("carbon_ro", "carbon_app", "read_only")
                ),
                "roles carbon_rw and carbon_ro share database carbon_app",
            ),
            (
                "the admin's database",
                format!(
                    "roles:\n{}{}",
                    entry("carbon_rw", "carbon_app", "read_write"),
                    entry("carbon_ro", DATABASE, "read_only")
                ),
                "role carbon_ro names database postgres, the admin's own database",
            ),
            (
                "the admin role",
                format!("roles:\n{}", entry(USER, "carbon_app", "read_write")),
                "is the admin role",
            ),
            ("no roles", "roles: []\n".to_string(), "declares no roles"),
        ];
        for (i, (label, text, want)) in cases.iter().enumerate() {
            let file = roles_file(&format!("bad{i}"), text);
            let e = run(&declared_host(&fx, &out, &file), &p).unwrap_err();
            assert!(matches!(e, InitHostError::Roles(_)), "{label}: {e}");
            assert!(e.to_string().contains(want), "{label}: {e}");
            let _ = fs::remove_dir_all(file.parent().unwrap());
        }
        // A file that is not there is refused by its path.
        let absent = scratch("roles-absent").join("roles.yaml");
        let e = run(&declared_host(&fx, &out, &absent), &p)
            .unwrap_err()
            .to_string();
        assert!(e.contains("cannot read") && e.contains("roles.yaml"), "{e}");
        // Nothing changed: no role, no database, no password, no file.
        for (role, _, _) in DECLARED {
            assert_eq!(roles_named(&fx.pg, role), "0", "{role} was created");
            assert!(
                fx.c.entries(&format!("/melt/db/{role}")).is_empty(),
                "{role}"
            );
        }
        for (role, _) in DBS {
            assert_eq!(roles_named(&fx.pg, role), "0", "{role} was created");
        }
        let mut a = Connection::connect(&admin(&fx.pg)).unwrap();
        let dbs = a
            .query(
                "select count(*)::text from pg_database where datname like 'carbon_%'",
                &[],
            )
            .unwrap();
        assert_eq!(dbs.rows[0][0].as_deref(), Some("0"), "a database was made");
        assert_eq!(admin_versions(&fx.c), [1]);
        assert!(!out.exists(), "nothing was written");
        // The good file on the same host goes through, so each refusal was the file's fault alone.
        let good = roles_file("bad-good", &declared_yaml());
        run(&declared_host(&fx, &out, &good), &p).unwrap();
        assert_eq!(roles_named(&fx.pg, "carbon_ro"), "1");
        let _ = fs::remove_dir_all(&out);
        let _ = fs::remove_dir_all(good.parent().unwrap());
    }

    /// Defeat run of the file scan above: the same scan finds a password the moment one is written to a file, so
    /// the empty result above is not a blind scan.
    #[test]
    fn defeat_run_a_password_written_to_a_file_is_found_by_the_scan() {
        let out = scratch("defeat-scan");
        fs::create_dir_all(out.join("db")).unwrap();
        let pw = role_password(&[3u8; 32], "app_rw", 1);
        fs::write(out.join("db").join("app_rw.password"), pw.as_bytes()).unwrap();
        assert_eq!(
            files_holding(&out, pw.as_bytes()),
            [out.join("db").join("app_rw.password")]
        );
        let _ = fs::remove_dir_all(&out);
    }

    /// Defeat run of the broker setting: init-host given only the admin's own database broker refuses by name,
    /// before any role is made, any password is stored or any file is written.
    #[test]
    fn defeat_run_only_the_admin_database_broker_is_refused_by_name_before_any_role_is_created() {
        let fx = fx();
        let out = scratch("only-own");
        let mut cfg = host(&fx, &out, 1);
        cfg.admin = brokers_of(&fx, &[DATABASE]);
        let e = run(&cfg, &phrase()).unwrap_err();
        assert!(matches!(e, InitHostError::Broker(_)), "{e}");
        assert!(
            e.to_string()
                .starts_with("no admin broker for database superfield_app"),
            "{e}"
        );
        for (role, _) in DBS {
            assert_eq!(roles_named(&fx.pg, role), "0", "{role} was created");
            assert!(fx.c.entries(&format!("/melt/db/{role}")).is_empty());
        }
        assert!(!out.exists(), "nothing was written");
        // The same host with every broker goes through, so the refusal was the missing brokers alone.
        run(&host(&fx, &out, 1), &phrase()).unwrap();
        assert_eq!(roles_named(&fx.pg, "app_rw"), "1");
        let _ = fs::remove_dir_all(&out);
    }

    /// Every wrong broker setting is refused by name before any change.
    #[test]
    fn wrong_admin_broker_settings_are_refused_by_name_before_any_change() {
        let fx = fx();
        let out = scratch("wrong-brokers");
        let p = phrase();
        let idle = Dir::new("idle");
        let with = |db: &str, b: BrokerEndpoint| {
            let mut cfg = host(&fx, &out, 1);
            cfg.admin.brokers.insert(db.into(), b);
            cfg
        };
        let own = |db: &str| {
            fx.served
                .endpoints
                .iter()
                .find(|(d, _)| d == db)
                .unwrap()
                .1
                 .0
                .clone()
        };
        for (label, cfg, want) in [
            (
                "a database init-host does not touch",
                with(
                    "template1",
                    BrokerEndpoint {
                        endpoint: idle.0.clone(),
                        socket: 7,
                    },
                ),
                "--admin-broker template1: init-host touches no database template1",
            ),
            (
                "nothing listening",
                with(
                    "superfield_audit",
                    BrokerEndpoint {
                        endpoint: idle.0.clone(),
                        socket: 7,
                    },
                ),
                "--admin-broker superfield_audit: no CCSD Postgres broker listens at",
            ),
            (
                "a relative endpoint",
                with(
                    "superfield_audit",
                    BrokerEndpoint {
                        endpoint: "pg/audit".into(),
                        socket: 7,
                    },
                ),
                "--admin-broker superfield_audit: the endpoint must be an absolute path",
            ),
            (
                "socket zero",
                with(
                    "superfield_audit",
                    BrokerEndpoint {
                        endpoint: idle.0.clone(),
                        socket: 0,
                    },
                ),
                "--admin-broker superfield_audit: the socket number must be 1 to 65535",
            ),
            (
                "a socket path too long",
                with(
                    "superfield_audit",
                    BrokerEndpoint {
                        endpoint: idle.0.join("x".repeat(120)),
                        socket: 7,
                    },
                ),
                "is longer than 107 bytes",
            ),
            (
                "two databases on one broker",
                with(
                    "superfield_audit",
                    BrokerEndpoint {
                        endpoint: own("superfield_app"),
                        socket: ADMIN_BROKER_SOCKET,
                    },
                ),
                "--admin-broker superfield_app and superfield_audit name one socket",
            ),
        ] {
            let e = run(&cfg, &p).unwrap_err();
            assert!(matches!(e, InitHostError::Broker(_)), "{label}: {e}");
            assert!(e.to_string().contains(want), "{label}: {e}");
        }
        for (role, _) in DBS {
            assert_eq!(roles_named(&fx.pg, role), "0", "{role} was created");
        }
        assert!(fx.c.entries("/melt/db/app_rw").is_empty());
        assert!(!out.exists());
    }

    /// The lower-security opt-in stores each password as a static secret CCSD may release, at its own paths.
    #[test]
    fn the_lower_security_opt_in_stores_static_secrets_at_their_own_paths() {
        let fx = fx();
        let c = &fx.c;
        let out = scratch("env");
        let p = phrase();
        let mut cfg = host(&fx, &out, 1);
        cfg.ccsd.delivery = Delivery::EnvLowerSecurity;
        let report = run(&cfg, &p).unwrap();
        assert_eq!(report.stored.len(), 3);
        for (path, _) in &report.stored {
            assert!(path.starts_with(ENV_PATH_PREFIX), "{path}");
            let e = c.entries(path);
            assert_eq!(e.len(), 1, "{path}");
            assert_eq!((e[0].0, e[0].1), (me(), 0), "a Tier 0 secret for this UID");
            assert_ne!(e[0].2, PROVIDER, "not a broker entry");
        }
        assert!(c.entries("/melt/db/app_rw").is_empty(), "no broker entry");
        let pw = password_of(&p, "app_rw", 1);
        assert_eq!(
            files_holding(&c.store.0, pw.as_bytes()),
            Vec::<PathBuf>::new()
        );
        assert!(!out.join("db").exists());
        let _ = fs::remove_dir_all(&out);
    }

    #[test]
    fn running_again_with_the_same_phrase_stores_the_same_passwords_and_a_new_epoch_rotates_them() {
        let fx = fx();
        let pg = &fx.pg;
        let p = phrase();
        let first = scratch("again1");
        let one = run(&host(&fx, &first, 1), &p).unwrap();
        // The vault exists now. A second run uses it and adds a version.
        let second = scratch("again2");
        let two = run(&host(&fx, &second, 1), &p).unwrap();
        assert_eq!(one.stored[0].0, two.stored[0].0);
        assert_eq!(two.stored[0].1, one.stored[0].1 + 1, "a new version");
        assert_eq!(
            fs::read_to_string(first.join("kms/master.keys")).unwrap(),
            fs::read_to_string(second.join("kms/master.keys")).unwrap(),
            "the key file is stable"
        );
        // Epoch two rotates the passwords in the database and in CCSD together.
        let third = scratch("again3");
        let cfg = InitHost {
            previous_keys: Some(first.join("kms/master.keys")),
            ..host(&fx, &third, 2)
        };
        run(&cfg, &p).unwrap();
        let (old, new) = (password_of(&p, "app_rw", 1), password_of(&p, "app_rw", 2));
        assert_ne!(old, new);
        assert!(
            login(pg, "app_rw", &old, "superfield_app").is_err(),
            "the old password no longer works"
        );
        assert!(login(pg, "app_rw", &new, "superfield_app").is_ok());
        assert_ne!(
            fs::read_to_string(first.join("kms/master.keys")).unwrap(),
            fs::read_to_string(third.join("kms/master.keys")).unwrap()
        );
        assert_eq!(admin_versions(&fx.c), [1], "three runs, no admin import");
        for d in [first, second, third] {
            let _ = fs::remove_dir_all(d);
        }
    }

    #[test]
    fn bad_input_is_refused_before_the_database_is_touched() {
        let fx = fx();
        let good = phrase();
        let out = scratch("bad");
        // A bad phrase and a zero epoch.
        assert!(matches!(
            run(&host(&fx, &out, 1), "not a phrase"),
            Err(InitHostError::Phrase(_))
        ));
        assert!(matches!(
            run(&host(&fx, &out, 0), &good),
            Err(InitHostError::Epoch)
        ));
        assert!(!out.exists(), "nothing was created");
        // A non-empty directory is never overwritten.
        fs::create_dir_all(&out).unwrap();
        fs::write(out.join("keep.txt"), "mine").unwrap();
        assert!(
            matches!(run(&host(&fx, &out, 1), &good), Err(InitHostError::OutDir(m)) if m.contains("not empty"))
        );
        assert_eq!(fs::read_to_string(out.join("keep.txt")).unwrap(), "mine");
        // A symbolic link and a file are refused.
        let link = scratch("link");
        std::os::unix::fs::symlink(&out, &link).unwrap();
        assert!(
            matches!(run(&host(&fx, &link, 1), &good), Err(InitHostError::OutDir(m)) if m.contains("symbolic"))
        );
        let file = scratch("file");
        fs::write(&file, "x").unwrap();
        assert!(
            matches!(run(&host(&fx, &file, 1), &good), Err(InitHostError::OutDir(m)) if m.contains("file"))
        );
        // Nothing above created a role or stored a password.
        assert_eq!(roles_named(&fx.pg, "app_rw"), "0");
        assert!(fx.c.entries("/melt/db/app_rw").is_empty());
        for p in [out, link, file] {
            let _ = fs::remove_dir_all(&p);
            let _ = fs::remove_file(&p);
        }
    }

    /// Brokers whose upstream is down: the setup fails, nothing is stored and no file is written.
    #[test]
    fn an_unreachable_database_stores_nothing_and_writes_no_files() {
        let fx = fx();
        // A second CCSD whose brokers dial a port nothing serves.
        let dead = TestCcsd::start("127.0.0.1:1".parse().unwrap(), &["/melt/db/**"]);
        dead.import(ADMIN_PATH, "unused");
        let served = dead.admin_brokers(ADMIN_PATH, USER, &ADMIN_DBS);
        let out = scratch("down");
        let mut cfg = host(&fx, &out, 1);
        for (db, d) in &served.endpoints {
            cfg.admin.brokers.get_mut(db).unwrap().endpoint = d.0.clone();
        }
        cfg.ccsd = target(&dead, broker());
        let e = run(&cfg, &phrase()).unwrap_err();
        assert!(matches!(e, InitHostError::Init(_)), "{e}");
        assert!(
            !out.exists(),
            "a database failure leaves no output directory"
        );
        assert!(dead.entries("/melt/db/app_rw").is_empty());
        assert_eq!(roles_named(&fx.pg, "app_rw"), "0");
    }

    /// A CCSD that is not there, or that refuses this UID as administrator, stores nothing and writes no file.
    #[test]
    fn an_unreachable_or_refusing_ccsd_writes_no_files_and_names_the_path_never_the_password() {
        let fx = fx();
        let p = phrase();
        let out = scratch("noccsd");
        let mut cfg = host(&fx, &out, 1);
        cfg.ccsd.socket = fx.c.sock_dir.0.join("absent.sock");
        let e = run(&cfg, &p).unwrap_err();
        assert!(matches!(e, InitHostError::Ccsd(_)), "{e}");
        assert!(e.to_string().contains("absent.sock"), "{e}");
        assert!(!out.exists(), "no output directory");
        // A provider CCSD refuses (the reserved static-release identity) fails on the first store, by path.
        let mut cfg = host(&fx, &out, 1);
        cfg.ccsd.delivery = Delivery::Broker {
            provider: "ccsd-static-release".into(),
        };
        let e = run(&cfg, &p).unwrap_err().to_string();
        assert!(e.contains("/melt/db/app_rw"), "{e}");
        assert!(!e.contains(&fx.pg.password), "{e}");
        assert!(!e.contains(password_of(&p, "app_rw", 1).as_str()), "{e}");
        assert!(!out.exists(), "no output directory");
    }

    #[test]
    fn this_module_starts_no_process_and_touches_no_environment() {
        // The phrase can only leak through argv, the environment, or a child, and this file has none of the three.
        let source = include_str!("init_host.rs");
        let production = source.split("#[cfg(test)]").next().unwrap();
        for banned in [
            ["std::process::", "Command"].concat(),
            ["set", "_var"].concat(),
            ["env::", "var"].concat(),
            [".", "env(", "\""].concat(),
        ] {
            assert!(!production.contains(&banned), "found {banned}");
        }
        // And it writes no password file: the only file it names is the key file.
        assert!(!production.contains(&[".pass", "word\""].concat()));
    }

    fn a(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| w.to_string()).collect()
    }

    #[test]
    fn the_command_line_refuses_bad_input_before_doing_anything() {
        let tmp = scratch("cli-bad");
        let out = tmp.display().to_string();
        let good = phrase();
        let input = format!("{}\n", good.as_str());
        let base = [
            "--ccsd-socket",
            "/run/ccsd/core.sock",
            "--owner-uid",
            "4242",
            "--admin-broker",
            "postgres=/run/ccsd/pg/admin:6561",
        ];
        let with = |more: &[&str]| -> Vec<String> {
            let mut v = a(&base);
            v.extend(a(more));
            v
        };
        let two_lines = format!("{}\nadminpw\n", good.as_str());
        for (label, args, stdin, want) in [
            (
                "no out",
                with(&[]),
                input.as_str(),
                "--out is required",
            ),
            (
                "no ccsd",
                a(&["--out", &out, "--owner-uid", "4242"]),
                input.as_str(),
                "--ccsd-socket is required",
            ),
            (
                "relative ccsd",
                a(&["--out", &out, "--owner-uid", "4242", "--ccsd-socket", "c.sock"]),
                input.as_str(),
                "--ccsd-socket must be an absolute path",
            ),
            (
                "no owner",
                a(&["--out", &out, "--ccsd-socket", "/run/c.sock"]),
                input.as_str(),
                "--owner-uid is required",
            ),
            (
                "root owner",
                a(&[
                    "--out",
                    &out,
                    "--ccsd-socket",
                    "/run/c.sock",
                    "--owner-uid",
                    "0",
                ]),
                input.as_str(),
                "--owner-uid must not be root",
            ),
            (
                "owner text",
                with(&["--out", &out, "--owner-uid", "app"]),
                input.as_str(),
                "--owner-uid must be a numeric UID",
            ),
            (
                "provider with env",
                with(&[
                    "--out",
                    &out,
                    "--provider",
                    "p",
                    "--ccsd-env-lower-security",
                ]),
                input.as_str(),
                "--ccsd-env-lower-security uses no broker",
            ),
            (
                "no admin broker",
                a(&[
                    "--out",
                    &out,
                    "--ccsd-socket",
                    "/run/c.sock",
                    "--owner-uid",
                    "4242",
                ]),
                input.as_str(),
                "--admin-broker is required",
            ),
            (
                "a server port",
                with(&["--out", &out, "--port", "5"]),
                input.as_str(),
                "--port is refused: init-host reaches Postgres only through the admin role's CCSD brokers",
            ),
            (
                "a server host",
                with(&["--out", &out, "--host", "127.0.0.1"]),
                input.as_str(),
                "--host is refused",
            ),
            (
                "broker without database",
                with(&["--out", &out, "--admin-broker", "/run/pg:5"]),
                input.as_str(),
                "--admin-broker must be <database>=<endpoint>:<socket>",
            ),
            (
                "broker without socket",
                with(&["--out", &out, "--admin-broker", "superfield_app=/run/pg"]),
                input.as_str(),
                "--admin-broker must be <database>=<endpoint>:<socket>",
            ),
            (
                "broker socket text",
                with(&["--out", &out, "--admin-broker", "superfield_app=/run/pg:x"]),
                input.as_str(),
                "--admin-broker must be <database>=<endpoint>:<socket>",
            ),
            (
                "broker named twice",
                with(&["--out", &out, "--admin-broker", "postgres=/run/pg2:5"]),
                input.as_str(),
                "--admin-broker postgres is named twice",
            ),
            (
                "epoch text",
                with(&["--out", &out, "--epoch", "x"]),
                input.as_str(),
                "--epoch must be",
            ),
            (
                "unknown flag",
                with(&["--out", &out, "--password", "x"]),
                input.as_str(),
                "unknown option --password",
            ),
            (
                "flag without value",
                a(&["--admin-broker"]),
                input.as_str(),
                "--admin-broker needs a value",
            ),
            (
                "no stdin",
                with(&["--out", &out]),
                "",
                "recovery phrase must be the first line",
            ),
            (
                "an admin password after the phrase",
                with(&["--out", &out]),
                two_lines.as_str(),
                "standard input holds only the recovery phrase. init-host reads no admin password",
            ),
            (
                "an admin password with generate",
                with(&["--out", &out, "--generate"]),
                "adminpw\n",
                "standard input must be empty with --generate",
            ),
            (
                "only the admin's own broker",
                with(&["--out", &out]),
                input.as_str(),
                "no admin broker for database superfield_app",
            ),
        ] {
            let e = cli(&args, stdin).unwrap_err();
            assert!(e.contains(want), "{label}: {e}");
            assert!(!e.contains("adminpw"), "{label}: {e}");
        }
        assert!(!tmp.exists(), "nothing was created");
    }

    #[test]
    fn the_command_line_initialises_through_admin_brokers_and_shows_a_generated_phrase_once_only_on_success(
    ) {
        let fx = fx();
        let (pg, c) = (&fx.pg, &fx.c);
        let out = scratch("cli-ok");
        let socket = c.socket.display().to_string();
        let uid = me().to_string();
        let args = |out: &Path, more: &[&str]| -> Vec<String> {
            let mut v = a(&[
                "--out",
                &out.display().to_string(),
                "--ccsd-socket",
                &socket,
                "--owner-uid",
                &uid,
            ]);
            v.extend(fx.served.args());
            v.extend(a(more));
            v
        };
        // No admin password anywhere on standard input: it is empty with --generate.
        let text = cli(&args(&out, &["--generate"]), "").unwrap();
        assert!(text.contains("initialised 3 roles at epoch 1"), "{text}");
        assert!(text.contains("/melt/db/app_rw version 1"), "{text}");
        assert!(!text.contains("/melt/db/postgres"), "{text}");
        assert!(text.contains("ccsd-broker"), "{text}");
        let phrase_line = text.lines().last().unwrap();
        assert_eq!(phrase_line.split(' ').count(), 24, "{text}");
        assert!(!text.contains(&pg.password));
        assert!(!text.contains(password_of(phrase_line, "app_rw", 1).as_str()));
        // The printed phrase reproduces the same passwords, so it is the real root: the role still logs in with it.
        assert!(login(
            pg,
            "app_rw",
            &password_of(phrase_line, "app_rw", 1),
            "superfield_app"
        )
        .is_ok());
        let again = scratch("cli-again");
        let text2 = cli(
            &args(&again, &["--ccsd-env-lower-security"]),
            &format!("{phrase_line}\n"),
        )
        .unwrap();
        assert!(
            !text2.contains("RECOVERY PHRASE"),
            "an existing phrase is never echoed"
        );
        assert!(text2.contains("ccsd-env-lower-security"), "{text2}");
        assert!(text2.contains("Lower security"), "{text2}");
        assert!(text2.contains("/melt/db-env/app_rw version 1"), "{text2}");
        assert_eq!(admin_versions(c), [1], "the admin's entry is untouched");
        // A failed run shows no phrase: here a database whose broker is not named.
        let bad_out = scratch("cli-fail");
        let bad = a(&[
            "--out",
            &bad_out.display().to_string(),
            "--ccsd-socket",
            &socket,
            "--owner-uid",
            &uid,
            "--admin-broker",
            &format!(
                "postgres={}:{ADMIN_BROKER_SOCKET}",
                fx.served.endpoints[0].1 .0.display()
            ),
            "--generate",
        ]);
        let e = cli(&bad, "").unwrap_err();
        assert!(!e.contains("RECOVERY PHRASE"), "{e}");
        assert!(
            e.contains("no admin broker for database superfield_app"),
            "{e}"
        );
        for d in [out, again, bad_out] {
            let _ = fs::remove_dir_all(d);
        }
    }

    #[test]
    fn a_secret_is_never_written_over_an_existing_file() {
        let dir = scratch("nooverwrite");
        fs::create_dir_all(&dir).unwrap();
        let f = dir.join("x.keys");
        fs::write(&f, "original").unwrap();
        let key = vec![(1, Zeroizing::new([5u8; 32]))];
        assert!(melt_cred::keyfile::write_atomic(&f, &key).is_err());
        assert_eq!(fs::read_to_string(&f).unwrap(), "original");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_role_that_cannot_log_in_stops_the_run_and_stores_nothing() {
        let fx = fx();
        // A role that exists already and may not connect, so the derived password cannot log in.
        let mut a = Connection::connect(&admin(&fx.pg)).unwrap();
        a.batch_execute("create role app_rw login connection limit 0")
            .unwrap();
        let out = scratch("verify");
        let e = run(&host(&fx, &out, 1), &phrase()).unwrap_err();
        assert!(matches!(e, InitHostError::Verify(_)), "{e}");
        assert!(
            e.to_string().contains("app_rw: the role may not log in"),
            "{e}"
        );
        assert!(
            !out.exists(),
            "verification failure leaves no output directory"
        );
        assert!(
            fx.c.entries("/melt/db/app_rw").is_empty(),
            "nothing was stored in CCSD"
        );
        assert_eq!(admin_versions(&fx.c), [1]);
        let _ = fs::remove_dir_all(&out);
    }

    /// The verifier check is not blind: a role whose stored password is not its derived one is refused by name.
    #[test]
    fn a_role_that_does_not_hold_its_derived_password_is_refused() {
        let fx = fx();
        let mut a = Connection::connect(&admin(&fx.pg)).unwrap();
        a.batch_execute("create role audit_w login password 'another'")
            .unwrap();
        let mut verifier_admin = Connection::connect(&admin(&fx.pg)).unwrap();
        let e = verify_role(
            &mut verifier_admin,
            "audit_w",
            &melt_pg::scram_verifier("another"),
            "postgres",
        )
        .unwrap_err()
        .to_string();
        assert!(
            e.contains("audit_w: Postgres does not hold the verifier of its derived password"),
            "{e}"
        );
        let e = verify_role(&mut verifier_admin, "absent_role", "x", "postgres")
            .unwrap_err()
            .to_string();
        assert!(e.contains("absent_role: the role does not exist"), "{e}");
    }

    #[test]
    fn the_key_file_holds_the_derived_master_key_at_the_epoch_as_its_version() {
        let fx = fx();
        let out = scratch("keyfile");
        let p = phrase();
        let prev = previous_file("keyfile-prev", &[(1, [9u8; 32])]);
        let cfg = InitHost {
            previous_keys: Some(prev.clone()),
            ..host(&fx, &out, 3)
        };
        run(&cfg, &p).unwrap();
        let text = fs::read_to_string(out.join("kms/master.keys")).unwrap();
        let keys = melt_cred::keyfile::parse(&text).unwrap();
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0], (1, [9u8; 32]), "the previous key is carried over");
        assert_eq!(keys[1].0, 3, "the version is the epoch");
        let entropy = mnemonic::parse(&p).unwrap();
        assert_eq!(
            keys[1].1,
            *derive(&entropy, "kms-master", 3),
            "and the key is the derived one"
        );
        assert_ne!(keys[1].1, *derive(&entropy, "db-role:app_rw", 3));
        let _ = fs::remove_dir_all(&out);
        let _ = fs::remove_dir_all(prev.parent().unwrap());
    }

    /// A key file at mode 0600 holding `keys`, in a scratch directory of its own.
    fn previous_file(tag: &str, keys: &[(u32, [u8; 32])]) -> PathBuf {
        let dir = scratch(tag);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("master.keys");
        let keys: Vec<_> = keys.iter().map(|(v, k)| (*v, Zeroizing::new(*k))).collect();
        melt_cred::keyfile::write_atomic(&path, &keys).unwrap();
        path
    }

    #[test]
    fn rotation_carries_every_prior_key_version_forward() {
        let fx = fx();
        let p = phrase();
        let first = scratch("rotate1");
        run(&host(&fx, &first, 1), &p).unwrap();
        let old = melt_cred::keyfile::load(&first.join("kms/master.keys")).unwrap();
        let sealed = old
            .encrypt("tenant", "ctx", b"sealed at epoch one")
            .unwrap();
        let second = scratch("rotate2");
        let cfg = InitHost {
            previous_keys: Some(first.join("kms/master.keys")),
            ..host(&fx, &second, 2)
        };
        let report = run(&cfg, &p).unwrap();
        assert_eq!(report.files, [second.join("kms/master.keys")]);
        let new = melt_cred::keyfile::load(&second.join("kms/master.keys")).unwrap();
        assert_eq!(
            new.versions(),
            [1, 2],
            "every prior version is carried forward"
        );
        assert_eq!(new.current_version(), 2, "the new epoch encrypts");
        assert_eq!(
            new.decrypt("tenant", "ctx", &sealed).unwrap().as_slice(),
            b"sealed at epoch one",
            "data sealed under epoch one still opens"
        );
        let fresh = new.encrypt("tenant", "ctx", b"x").unwrap();
        assert_eq!(melt_cred::kms::Kms::version_of(&fresh).unwrap(), 2);
        assert_eq!(
            fs::metadata(&report.files[0]).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // A third epoch carries both forward.
        let third = scratch("rotate3");
        let cfg = InitHost {
            previous_keys: Some(second.join("kms/master.keys")),
            ..host(&fx, &third, 3)
        };
        run(&cfg, &p).unwrap();
        let newest = melt_cred::keyfile::load(&third.join("kms/master.keys")).unwrap();
        assert_eq!(newest.versions(), [1, 2, 3]);
        assert_eq!(
            newest.decrypt("tenant", "ctx", &sealed).unwrap().as_slice(),
            b"sealed at epoch one"
        );
        for d in [first, second, third] {
            let _ = fs::remove_dir_all(d);
        }
    }

    #[test]
    fn an_unusable_previous_key_file_is_refused_before_the_database_is_touched() {
        let fx = fx();
        let p = phrase();
        let out = scratch("prev-bad");
        let dir = scratch("prev-bad-files");
        fs::create_dir_all(&dir).unwrap();
        let hex = "07".repeat(32);
        let file = |name: &str, body: &str, mode: u32| {
            let path = dir.join(name);
            fs::write(&path, body).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            path
        };
        let cases = [
            (dir.join("missing.keys"), "No such file"),
            (file("loose.keys", &format!("1:{hex}\n"), 0o644), "mode 644"),
            (
                file("bad.keys", &format!("1:{hex}\nnot a key\n"), 0o600),
                "line 2",
            ),
            (
                file("same.keys", &format!("1:{hex}\n2:{hex}\n"), 0o600),
                "key version 2, at or above the new epoch 2",
            ),
            (
                file("above.keys", &format!("5:{hex}\n"), 0o600),
                "key version 5, at or above the new epoch 2",
            ),
            (dir.clone(), "regular file"),
        ];
        for (path, cause) in &cases {
            let cfg = InitHost {
                previous_keys: Some(path.clone()),
                ..host(&fx, &out, 2)
            };
            let e = run(&cfg, &p).unwrap_err();
            assert!(matches!(e, InitHostError::PreviousKeys(_)), "{path:?}: {e}");
            let text = e.to_string();
            assert!(text.contains("--previous-keys"), "{text}");
            assert!(text.contains(cause), "{path:?}: {text}");
            assert!(!text.contains(&hex), "a key is never echoed: {text}");
            assert!(!out.exists(), "--out stays empty: {path:?}");
        }
        // Nothing above created a role or stored a password.
        assert_eq!(roles_named(&fx.pg, "app_rw"), "0");
        assert!(fx.c.entries("/melt/db/app_rw").is_empty());
        assert_eq!(admin_versions(&fx.c), [1]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_new_epoch_without_previous_keys_is_refused() {
        let fx = fx();
        let out = scratch("prev-none");
        let e = run(&host(&fx, &out, 2), &phrase()).unwrap_err();
        assert!(matches!(e, InitHostError::PreviousKeys(_)), "{e}");
        assert!(e.to_string().contains("--previous-keys"), "{e}");
        assert!(!out.exists(), "nothing was written");
        assert_eq!(roles_named(&fx.pg, "app_rw"), "0");
        assert!(fx.c.entries("/melt/db/app_rw").is_empty());
        // The command line says the same before it reads anything else.
        let tmp = scratch("prev-none-cli");
        let e = cli(
            &a(&[
                "--out",
                &tmp.display().to_string(),
                "--ccsd-socket",
                &fx.c.socket.display().to_string(),
                "--owner-uid",
                &me().to_string(),
                "--admin-broker",
                &format!("{DATABASE}=/nowhere:1"),
                "--epoch",
                "2",
            ]),
            &format!("{}\n", phrase().as_str()),
        )
        .unwrap_err();
        assert!(e.contains("--previous-keys"), "{e}");
        assert!(!tmp.exists());
        assert_eq!(roles_named(&fx.pg, "app_rw"), "0");
    }
}
