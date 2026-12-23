//! First-boot setup of a host (blueprint ENV-C-026, C-027, C-028, DEPLOY-D on init). One recovery phrase becomes every
//! secret the app needs. Nothing else is stored, so the phrase is the root of trust and losing it means re-initialising.
//!
//! The phrase is read by this process and used in this process. It is never put in argv or the environment. The only
//! processes a run starts are the keeper of the CCSD roles and, from it, the roles the settings file lists
//! ([`cred_stage`]). They start before standard input is read, with an empty environment, `/dev/null` as standard input
//! and arguments from the settings alone, so the phrase reaches none of them. Each database role password is 32 bytes from HKDF-SHA256 over
//! the phrase's entropy, bound to a purpose and an epoch. A new epoch rotates everything at once. The phrase, the
//! entropy, and every derived value are wiped when dropped.
//!
//! A database password always comes from a credential manager, and CCSD is Superfield's own (owner decisions of
//! 6 November 2026, `docs/decisions.md`). So every role password goes to CCSD over its socket and never to a file
//! (`docs/design/deploy.md`, "Database passwords"). By default each is a vault entry the CCSD Postgres broker reads
//! (`VaultImport`, ccsd ADR 0013). With the lower-security opt-in each is a static secret CCSD may set as an
//! environment variable at activation (`SecretStore`, ccsd ADR 0012). Without `--kms-ccsd-path` (below), what lands
//! on disk is the KMS master key only, which is a key and not a password.
//!
//! The admin's password is never read here. It is in CCSD before the database is deployed, and this process reaches
//! Postgres only as the admin role through that role's CCSD brokers, one per database it touches (ccsd ADR 0013,
//! step 11; `docs/decisions.md`, 7 November 2026). A role's password goes to Postgres only as its SCRAM-SHA-256
//! verifier, and the run proves each role through the admin broker: Postgres holds exactly that verifier, and the role
//! may log in to its own database.
//!
//! With `--kms-ccsd-path PATH` the master keys go to CCSD too, and no file is written: one static secret at PATH for
//! the app's UID, holding the key file's text (`melt_cred::keyfile::render`) with every version from 1 to the epoch,
//! each derived from the one phrase. So that form takes no `--out` and no `--previous-keys`. This process only stores
//! the keyring and never reads it back (`docs/design/deploy.md`, "Rotating the master key").
//!
//! CCSD erases the keyring a store replaces, and releases it only to its owner, so init-host cannot compare a new one
//! with it. A run that could drop a stored key is refused before any change. init-host records in CCSD each epoch it
//! uses and the phrase it came from, as entries it can only ask the existence of, and it requires an epoch above every
//! recorded one, that phrase, and a declared role whose password the phrase derives.
//! `--recover-failed-generate` is the one override, for a new host whose generated phrase was never shown, and it is
//! refused where CCSD holds anything at PATH.
//!
//! The roles are the blueprint's three (`default_roles`) unless `--roles FILE` declares the app's own. The file is
//! YAML: a `roles` list whose entries name a `role`, its own `database`, and its `rights` on every table in it
//! (`read_write`, `insert_only` or `read_only`), the tables the admin creates later included. A bad file is refused by
//! name before any Postgres or CCSD change (`docs/design/deploy.md`, "Declared roles").
//!
//! A new epoch rotates the KMS master key without losing the old ones. Kms opens an envelope only with the version its
//! header names, so in the file form `--previous-keys FILE` hands init-host the key file of the epoch before, and the
//! new `kms/master.keys` holds every version from it plus the derived key at the new epoch, which is the highest and
//! so encrypts. Above epoch 1 the file form requires the flag. The file is loaded and checked before Postgres or CCSD
//! is touched, and the new file is written atomically through `melt_cred::keyfile::write_atomic`
//! (`docs/design/deploy.md`, "Rotating the master key").

pub mod cred_stage;
mod cred_user;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hkdf::Hkdf;
use melt_auth::mnemonic::{self, MnemonicError};
use melt_core::Redacted;
use melt_cred::ccsd::{CcsdClient, CcsdError, MAX_MESSAGE_LEN};
use melt_cred::keyfile::{self, MasterKeys};
use melt_data::init::{
    databases, default_roles, run_through, Access, InitError, InitPlan, Rights, RoleSpec,
};
use melt_pg::{ConnectOptions, Connection};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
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
    /// Where the KMS master key file is written. It must not exist yet, or be an empty directory. With `kms_target`
    /// nothing is written and this is not used.
    pub out_dir: PathBuf,
    /// Rotation counter, at least 1. A new epoch gives new passwords and a new master key.
    pub epoch: u32,
    pub ccsd: CcsdTarget,
    /// The roles file. `None` creates the blueprint's three default roles.
    pub roles: Option<PathBuf>,
    /// The key file of the epoch before. In the file form it is required above epoch 1: its every version is carried
    /// into the new file. Refused with `kms_target`.
    pub previous_keys: Option<PathBuf>,
    /// The CCSD static-secret path the master keys are stored at, for `ccsd.owner_uid`, in place of a key file.
    pub kms_target: Option<String>,
    /// The override of the refusals that protect a stored keyring, for a run whose generated phrase was never shown.
    /// Refused without `kms_target`, and where CCSD holds an entry there. The command line takes it only with
    /// `--generate`, and only where CCSD records a `--generate` run on the path that stored no keyring.
    pub recover_failed_generate: bool,
    /// This run made its phrase itself, as `--generate` does, so the phrase is lost unless the run reports it. With
    /// `kms_target` the run records that in CCSD before its first change, and a fault after the keyring is stored is a
    /// warning in the report, never a failure that hides the phrase.
    pub generated_phrase: bool,
}

#[derive(Debug)]
pub struct Report {
    pub roles: Vec<String>,
    /// Each CCSD path a password was stored at, with the version CCSD gave it. Never a value.
    pub stored: Vec<(String, u64)>,
    pub files: Vec<PathBuf>,
    /// The CCSD path of the master keyring and the version CCSD gave it, when it went there. Never a key.
    pub kms: Option<(String, u64)>,
    pub epoch: u32,
    /// Faults found after a generated phrase's keyring was stored. Never a value.
    pub warnings: Vec<String>,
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
    /// The master keys cannot go to CCSD as asked. Refused before any change, by name.
    KmsTarget(String),
    /// CCSD did not store the master keyring. Names `--kms-ccsd-path PATH` and the cause, never a key.
    KmsStore(String),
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
            InitHostError::KmsTarget(m) => f.write_str(m),
            InitHostError::KmsStore(m) => {
                write!(f, "could not store the master keys in CCSD: {m}")
            }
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

/// Make the output directory and write the key file: every previous version plus the derived key at the epoch. No
/// password is ever a file.
fn write_files(
    cfg: &InitHost,
    entropy: &[u8; mnemonic::ENTROPY_LEN],
    previous: &MasterKeys,
) -> Result<Vec<PathBuf>, InitHostError> {
    prepare_out_dir(&cfg.out_dir)?;
    let mut keys: MasterKeys = previous.iter().map(|(v, k)| (*v, k.clone())).collect();
    keys.push((cfg.epoch, derive(entropy, "kms-master", cfg.epoch)));
    let path = cfg.out_dir.join("kms").join("master.keys");
    keyfile::write_atomic(&path, &keys).map_err(|e| InitHostError::Io(e.to_string()))?;
    Ok(vec![path])
}

/// The highest epoch whose keyring, versions 1 to it, fits one CCSD static secret. It is found from the length of the
/// text alone, so no key is derived, and the count stops at the limit whatever epoch was asked for.
fn highest_ccsd_epoch() -> u32 {
    let mut len = keyfile::rendered_len([]);
    let mut epoch = 0;
    while len + keyfile::line_len(epoch + 1) <= MAX_MESSAGE_LEN {
        epoch += 1;
        len += keyfile::line_len(epoch);
    }
    epoch
}

/// The most parts CCSD takes in a secret's path.
const CCSD_PATH_PARTS: usize = 16;
/// The most bytes of a path a CCSD release rule names (a policy string of ccsd-core). CCSD stores a longer path, and
/// then only a pattern could release it.
const CCSD_RULE_PATH_BYTES: usize = 128;
/// The paths of CCSD's own signing keys, where it stores no secret for anyone.
const CCSD_SIGNING_KEY_PREFIX: &str = "/ccsd/signing-keys/";

/// Why CCSD cannot take `path` for the keyring, or `None` when it can: it would store nothing there, or no release rule
/// could name it. These are CCSD core's rules, repeated here because only `src/cred.rs` uses `ccsd-core`. The test
/// `the_path_rules_match_what_a_real_ccsd_stores_and_refuses_at_each_edge` pins them to a real core.
fn ccsd_path_fault(path: &str) -> Option<&'static str> {
    let Some(rest) = path.strip_prefix('/') else {
        return Some("it does not start with /");
    };
    if path.starts_with(CCSD_SIGNING_KEY_PREFIX) {
        return Some("the paths under /ccsd/signing-keys/ are CCSD's own signing keys");
    }
    if path.len() > CCSD_RULE_PATH_BYTES {
        return Some("it is longer than 128 bytes, so no release rule can name it");
    }
    if rest.split('/').count() > CCSD_PATH_PARTS {
        return Some("it has more than 16 parts");
    }
    rest.split('/').find_map(|part| {
        if part.is_empty() {
            Some("it has an empty part")
        } else if !part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            Some("a part holds a character other than a letter, a digit, _ or -")
        } else {
            None
        }
    })
}

/// Refuses, before anything is changed, a CCSD target for the master keys that cannot be used safely: previous keys it
/// would drop, a path that is not absolute, holds database passwords or epoch records or is one CCSD cannot take, and
/// an epoch whose keyring does not fit.
fn check_kms_target(cfg: &InitHost, path: &str) -> Result<(), InitHostError> {
    let refuse = |m: String| Err(InitHostError::KmsTarget(m));
    if cfg.previous_keys.is_some() {
        return refuse("--previous-keys is refused with --kms-ccsd-path: the keyring CCSD stores holds the keys derived from the phrase and no other. A host that needs the keys of a key file stays on --out".into());
    }
    if !path.starts_with('/') {
        return refuse(format!("--kms-ccsd-path must start with /, not {path}"));
    }
    // A database password's path would put the master keys where a broker or, with the opt-in, a workload's
    // environment variable reads a password.
    if let Some(prefix) = [BROKER_PATH_PREFIX, ENV_PATH_PREFIX]
        .into_iter()
        .find(|p| path.starts_with(p))
    {
        return refuse(format!(
            "--kms-ccsd-path {path} is refused: the paths under {prefix} hold database passwords"
        ));
    }
    if path.starts_with(MARKER_PREFIX) {
        return refuse(format!(
            "--kms-ccsd-path {path} is refused: the paths under {MARKER_PREFIX} hold init-host's epoch records"
        ));
    }
    // The keyring is stored last, so a path CCSD refuses would be found only after every role is changed.
    if let Some(why) = ccsd_path_fault(path) {
        return refuse(format!(
            "--kms-ccsd-path {path} is refused: CCSD cannot accept it, because {why}"
        ));
    }
    let highest = highest_ccsd_epoch();
    if cfg.epoch > highest {
        return refuse(format!(
            "--epoch {} is refused with --kms-ccsd-path: the keyring of every version up to it does not fit one CCSD secret of {MAX_MESSAGE_LEN} bytes. The highest epoch that fits is {highest}",
            cfg.epoch
        ));
    }
    Ok(())
}

/// The master keys of versions 1 to `epoch`, each derived from the phrase as the key of that epoch is. The list is
/// sized once, so it leaves no key behind in memory it outgrew.
fn keyring(entropy: &[u8; mnemonic::ENTROPY_LEN], epoch: u32) -> MasterKeys {
    let mut keys = MasterKeys::with_capacity(epoch as usize);
    keys.extend((1..=epoch).map(|v| (v, derive(entropy, "kms-master", v))));
    keys
}

/// Store the keyring of every version up to the epoch at `path`, as one static secret for the owner UID. Its text is
/// the key file's. No file is written, and a refusal names the path and the cause, never a key. Returns the version
/// CCSD gave it.
fn store_keyring(
    cfg: &InitHost,
    entropy: &[u8; mnemonic::ENTROPY_LEN],
    path: &str,
) -> Result<u64, InitHostError> {
    let refuse = |e: String| InitHostError::KmsStore(format!("--kms-ccsd-path {path}: {e}"));
    let text = keyfile::render(&keyring(entropy, cfg.epoch));
    connect(&cfg.ccsd)
        .map_err(refuse)?
        .secret_store(cfg.ccsd.owner_uid, path, text.as_bytes())
        .map_err(|e| refuse(e.to_string()))
}

/// Where init-host records the epochs it has used for a keyring, `/melt/kms-epoch/<SHA-256 of PATH>/<epoch>`, and the
/// phrase they came from beside them. Every such path is short, whatever PATH is.
const MARKER_PREFIX: &str = "/melt/kms-epoch/";
/// The provider identity of those entries. CCSD releases none of them unless an operator names a broker for it, and
/// none holds a secret.
const MARKER_PROVIDER: &str = "melt-kms-epoch";
const MARKER_TIER: u8 = 1;

fn lower_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The directory of the records of the keyring at `path`.
fn marker_dir(path: &str) -> String {
    format!(
        "{MARKER_PREFIX}{}",
        lower_hex(&Sha256::digest(path.as_bytes()))
    )
}

/// The record that `epoch` has been used for the keyring at `path`.
fn epoch_marker(path: &str, epoch: u32) -> String {
    format!("{}/{epoch}", marker_dir(path))
}

/// The record of the phrase the keyring at `path` comes from: 16 bytes derived from the phrase for this purpose alone,
/// which give back neither the phrase nor any key.
fn phrase_marker(path: &str, entropy: &[u8; mnemonic::ENTROPY_LEN]) -> String {
    let id = derive(entropy, "kms-phrase-marker", 0);
    format!("{}/phrase-{}", marker_dir(path), lower_hex(&id[..16]))
}

/// The record that a run which made its own phrase started on the keyring at `path`.
fn generate_marker(path: &str) -> String {
    format!("{}/generate-started", marker_dir(path))
}

/// The record that a run with a phrase its operator gave started on the keyring at `path`. It closes the path to the
/// override and to every `--generate` run: such a run's phrase is known, whatever an older `--generate` run left.
fn given_marker(path: &str) -> String {
    format!("{}/given-phrase-started", marker_dir(path))
}

/// The record that a keyring has been stored at `path`. It stays when the keyring is retired.
fn stored_marker(path: &str) -> String {
    format!("{}/keyring-stored", marker_dir(path))
}

/// Whether CCSD holds an active entry at `path`. It changes nothing, and an answer it does not know is an error.
fn ccsd_holds(target: &CcsdTarget, path: &str) -> Result<bool, String> {
    connect(target)?
        .vault_holds(path)
        .map_err(|e| format!("cannot tell whether CCSD holds {path}: {e}"))
}

/// Make the record `marker`, which is never replaced. True when this call made it, false when it was there.
fn make_marker(cfg: &InitHost, marker: &str, value: &[u8]) -> Result<bool, String> {
    let made = connect(&cfg.ccsd)?.vault_import_new(
        cfg.ccsd.owner_uid,
        marker,
        MARKER_TIER,
        MARKER_PROVIDER,
        value,
    );
    match made {
        Ok(_) => Ok(true),
        Err(e) if e.is_already_imported() => Ok(false),
        Err(e) => Err(format!("cannot record {marker}: {e}")),
    }
}

/// Refuses, before anything is changed, a run that could replace a stored master key with a keyring that lacks it. CCSD
/// releases the keyring only to its owner, so init-host, an administrator, cannot read it. It decides from the epochs
/// and the phrase it recorded, and from the passwords the declared roles hold. A recovery asks other things: that CCSD
/// holds nothing at `path`, records a run there that made its own phrase, and records no keyring ever stored there.
fn check_no_key_is_lost(
    cfg: &InitHost,
    path: &str,
    specs: &[RoleSpec],
    entropy: &[u8; mnemonic::ENTROPY_LEN],
) -> Result<(), InitHostError> {
    let refuse = |m: String| Err(InitHostError::KmsTarget(m));
    let holds = |entry: &str| {
        ccsd_holds(&cfg.ccsd, entry).map_err(|e| {
            InitHostError::KmsTarget(format!(
                "--kms-ccsd-path {path} is refused, and nothing was changed: {e}"
            ))
        })
    };
    let keyring = holds(path)?;
    if cfg.recover_failed_generate {
        if keyring {
            return refuse(format!(
                "--recover-failed-generate is refused: CCSD holds an entry at {path}, and a recovery never replaces a stored key"
            ));
        }
        if !holds(&generate_marker(path))? {
            return refuse(format!(
                "--recover-failed-generate is refused: CCSD records no --generate run on --kms-ccsd-path {path}, and the override recovers only such a run"
            ));
        }
        if holds(&stored_marker(path))? {
            return refuse(format!(
                "--recover-failed-generate is refused: CCSD records that a keyring was stored at {path}, so no failed --generate run is left to recover and a new phrase would lose its keys"
            ));
        }
        if holds(&given_marker(path))? {
            return refuse(format!(
                "--recover-failed-generate is refused: CCSD records a run with a given phrase on {path}. Run again with that phrase, or choose another --kms-ccsd-path"
            ));
        }
        return Ok(());
    }
    // The epochs recorded are 1 to the newest with no gap, so this one is recorded exactly when it is not higher.
    if holds(&epoch_marker(path, cfg.epoch))? {
        return refuse(format!(
            "--epoch {} is refused: it is not higher than the newest epoch CCSD has recorded for --kms-ccsd-path {path}, so its keyring could drop a newer key. Give a higher --epoch",
            cfg.epoch
        ));
    }
    let recorded = holds(&epoch_marker(path, 1))?;
    if keyring && !recorded {
        return refuse(format!(
            "--kms-ccsd-path {path} is refused: CCSD already holds an entry there that init-host did not store"
        ));
    }
    check_phrase_matches_a_role(cfg, specs, entropy, keyring || recorded)?;
    // A role's password can be set by a run that stores no keyring, such as the file form with another phrase.
    if recorded && !holds(&phrase_marker(path, entropy))? {
        return refuse(format!(
            "the recovery phrase is refused: it is not the phrase init-host recorded for --kms-ccsd-path {path}, so its keyring would replace every stored key with a wrong one"
        ));
    }
    // The override never opens beside that record, so a new phrase here could be lost with no way back.
    if cfg.generated_phrase && holds(&given_marker(path))? {
        return refuse(format!(
            "--generate is refused: CCSD records a run with a given phrase on --kms-ccsd-path {path}. Run with that phrase on standard input, or choose another --kms-ccsd-path"
        ));
    }
    Ok(())
}

/// Refuses a phrase that matches no password a declared role holds. Where any declared role has a password, at least one
/// must be the one the phrase derives for it at an epoch up to this one. Where CCSD holds the keyring or an epoch
/// (`stored`), one must match even when no role has a password. Where CCSD holds neither, nothing else says how far
/// the phrase has been used, so a role that matches at no epoch up to this one is searched above it, and a password of
/// a higher epoch refuses the run. It reads each role's verifier through the admin's broker.
fn check_phrase_matches_a_role(
    cfg: &InitHost,
    specs: &[RoleSpec],
    entropy: &[u8; mnemonic::ENTROPY_LEN],
    stored: bool,
) -> Result<(), InitHostError> {
    let database = &cfg.admin.database;
    let unread = |e: String| {
        InitHostError::KmsTarget(format!(
            "cannot read the roles' passwords through the admin broker of {database}, and nothing was changed: {e}"
        ))
    };
    let options = cfg.admin.options(database, &cfg.admin.brokers[database]);
    let mut admin = Connection::connect(&options).map_err(|e| unread(e.to_string()))?;
    let mut held = Vec::new();
    for spec in specs {
        let rows = admin
            .query(
                "select rolpassword from pg_catalog.pg_authid where rolname = $1",
                &[Some(spec.role.as_str())],
            )
            .map_err(|e| unread(e.to_string()))?;
        if let Some(verifier) = rows.rows.first().and_then(|r| r.first().cloned().flatten()) {
            held.push((spec.role.as_str(), verifier));
        }
    }
    let derives = |role: &str, verifier: &str, epoch: u32| {
        melt_pg::scram_verifier_matches(&role_password(entropy, role, epoch), verifier)
    };
    // Newest first: a rotation finds the epoch before this one at once.
    let mut unmatched = Vec::new();
    for (role, verifier) in &held {
        if !(1..=cfg.epoch).rev().any(|e| derives(role, verifier, e)) {
            unmatched.push((*role, verifier.as_str()));
        }
    }
    if held.is_empty() && !stored {
        return Ok(());
    }
    if unmatched.len() == held.len() {
        return Err(InitHostError::KmsTarget(format!(
            "the recovery phrase is refused: it matches no password a declared role holds, at any epoch from 1 to {}. Another phrase would replace the stored keys with wrong ones",
            cfg.epoch
        )));
    }
    if stored {
        return Ok(());
    }
    for (role, verifier) in unmatched {
        if let Some(higher) =
            (cfg.epoch + 1..=highest_ccsd_epoch()).find(|e| derives(role, verifier, *e))
        {
            return Err(InitHostError::KmsTarget(format!(
                "--epoch {} is refused: role {role} holds the password of epoch {higher}, so the keyring would lack that epoch's key. Give an --epoch of at least {higher}",
                cfg.epoch
            )));
        }
    }
    Ok(())
}

/// Key of the Postgres advisory lock a run with the CCSD form holds on the admin's database from before its checks to
/// its end, so that two such runs on one server never overlap.
const CCSD_RUN_LOCK: i64 = 0x6d65_6c74_6b6d_7372;

/// The session that holds [`CCSD_RUN_LOCK`]. Dropping it releases the lock.
struct RunLock(Connection);

impl RunLock {
    /// Take the lock through the admin's broker, or refuse, with nothing changed.
    fn take(cfg: &InitHost) -> Result<RunLock, InitHostError> {
        let database = &cfg.admin.database;
        let refuse = |m: String| {
            InitHostError::KmsTarget(format!(
                "--kms-ccsd-path is refused, and nothing was changed: {m}"
            ))
        };
        let options = cfg.admin.options(database, &cfg.admin.brokers[database]);
        let mut session = Connection::connect(&options).map_err(|e| {
            refuse(format!(
                "cannot take init-host's lock through the admin broker of {database}: {e}"
            ))
        })?;
        let rows = session
            .query(
                "select pg_try_advisory_lock($1::bigint)::text",
                &[Some(&CCSD_RUN_LOCK.to_string())],
            )
            .map_err(|e| refuse(format!("cannot take init-host's lock: {e}")))?;
        if rows.rows.first().and_then(|r| r[0].as_deref()) != Some("true") {
            return Err(refuse(
                "another init-host run holds the lock on this server. Wait for it to end".into(),
            ));
        }
        Ok(RunLock(session))
    }

    /// Fails unless the session still answers and still holds the lock.
    fn prove(&mut self, path: &str) -> Result<(), InitHostError> {
        let refuse = |m: String| {
            InitHostError::KmsStore(format!(
                "--kms-ccsd-path {path}: no keyring is stored, because init-host's lock is no longer proven held: {m}. Run again with a higher --epoch"
            ))
        };
        // A `bigint` advisory lock is shown as its high and low halves, with `objsubid` 1.
        let rows = self
            .0
            .query(
                "select count(*)::text from pg_catalog.pg_locks \
                 where locktype = 'advisory' and granted and pid = pg_catalog.pg_backend_pid() and objsubid = 1 \
                 and ((classid::bigint << 32) | objid::bigint) = $1::bigint",
                &[Some(&CCSD_RUN_LOCK.to_string())],
            )
            .map_err(|e| refuse(e.to_string()))?;
        if rows.rows.first().and_then(|r| r[0].as_deref()) != Some("1") {
            return Err(refuse("the session does not hold it".into()));
        }
        Ok(())
    }
}

impl Drop for RunLock {
    fn drop(&mut self) {
        // The end of the session releases it too. This releases it before the broker closes that session.
        let _ = self.0.query(
            "select pg_advisory_unlock($1::bigint)::text",
            &[Some(&CCSD_RUN_LOCK.to_string())],
        );
    }
}

/// Record in CCSD, before the keyring is stored, every epoch up to this one, in ascending order, so the recorded
/// epochs are always 1 to the newest with no gap. The run that records epoch 1 records its phrase beside it, and so
/// does a recovery. It fails, and no keyring is stored, when another run got there first: this epoch is recorded
/// already, or epoch 1 is recorded and this phrase is not. A recovery takes the records of the run that failed as they
/// are.
fn record_epochs(
    cfg: &InitHost,
    entropy: &[u8; mnemonic::ENTROPY_LEN],
    path: &str,
) -> Result<(), InitHostError> {
    let refuse = |e: String| InitHostError::KmsStore(format!("--kms-ccsd-path {path}: {e}"));
    for epoch in 1..=cfg.epoch {
        let marker = epoch_marker(path, epoch);
        let made = make_marker(cfg, &marker, epoch.to_string().as_bytes()).map_err(refuse)?;
        if epoch == cfg.epoch && !made && !cfg.recover_failed_generate {
            return Err(refuse(format!(
                "another run recorded epoch {epoch} while this one ran, so no keyring is stored. Run again with a higher --epoch"
            )));
        }
        if epoch == 1 {
            let phrase = phrase_marker(path, entropy);
            if made || cfg.recover_failed_generate {
                make_marker(cfg, &phrase, b"1").map_err(refuse)?;
            } else if !ccsd_holds(&cfg.ccsd, &phrase).map_err(refuse)? {
                return Err(refuse(
                    "this phrase is not the one recorded with epoch 1, so no keyring is stored"
                        .into(),
                ));
            }
        }
    }
    Ok(())
}

/// Fails when CCSD records the next epoch after the keyring was stored. Only a run at the same time can have recorded
/// it, and this run's keyring may have replaced that run's newer one. A run at a higher epoch stores every key again.
fn refuse_if_overtaken(cfg: &InitHost, path: &str) -> Result<(), InitHostError> {
    if cfg.recover_failed_generate {
        return Ok(());
    }
    let refuse = |e: String| InitHostError::KmsStore(format!("--kms-ccsd-path {path}: {e}"));
    if ccsd_holds(&cfg.ccsd, &epoch_marker(path, cfg.epoch + 1)).map_err(refuse)? {
        return Err(refuse(format!(
            "another run recorded an epoch above {} while this one ran, so CCSD may hold the older keyring. Run again with an --epoch above both",
            cfg.epoch
        )));
    }
    Ok(())
}

/// Record that the keyring is stored, and fail if another run overtook this one.
fn after_keyring_store(cfg: &InitHost, path: &str) -> Result<(), InitHostError> {
    let recorded = make_marker(cfg, &stored_marker(path), b"1").map_err(|e| {
        InitHostError::KmsStore(format!(
            "--kms-ccsd-path {path}: the keyring is stored, but {e}"
        ))
    });
    let overtaken = refuse_if_overtaken(cfg, path);
    recorded.and(overtaken)
}

/// One connection to the target's CCSD, or why there is none.
fn connect(target: &CcsdTarget) -> Result<CcsdClient, String> {
    CcsdClient::connect(&target.socket, target.timeout)
        .map_err(|e| format!("cannot reach {}: {e}", target.socket.display()))
}

/// Refuses, before any password changes, a CCSD that does not answer, refuses this caller the vault, or can hold
/// nothing at a role's path. It changes no entry, and makes the vault where there is none. It cannot tell that CCSD
/// will take the owner UID or the provider, and CCSD can still fail after it: [`rerun_after_a_change`].
fn check_ccsd_can_store(target: &CcsdTarget, specs: &[RoleSpec]) -> Result<(), InitHostError> {
    let refuse = |e: String| InitHostError::Ccsd(format!("{e}. No password was changed"));
    match connect(target).map_err(refuse)?.vault_init() {
        Err(e) if !e.is_vault_exists() => return Err(refuse(format!("vault init: {e}"))),
        _ => {}
    }
    for spec in specs {
        ccsd_holds(target, &target.delivery.path(&spec.role)).map_err(refuse)?;
    }
    Ok(())
}

/// What a password store that failed leaves, and the run that repairs it. The epoch of a keyring is recorded only
/// after every password is stored, so that run may give the same one. A phrase this run made is lost with it.
fn rerun_after_a_change(cfg: &InitHost) -> String {
    let with = match (cfg.generated_phrase, &cfg.kms_target) {
        (false, _) => "the same recovery phrase",
        (true, None) => "--generate",
        (true, Some(_)) => "--generate --recover-failed-generate",
    };
    let then = if cfg.generated_phrase {
        "The phrase this run made was never shown, so that run makes another, and sets and stores new passwords"
    } else {
        "That run sets and stores the same passwords again"
    };
    format!(
        "Postgres and CCSD can differ now: Postgres holds every role's new password, and CCSD can still hold older ones. Fix the cause, then run melt init-host again with {with}, --epoch {} and the same other arguments. {then}",
        cfg.epoch
    )
}

/// Store every `(role, password)` in CCSD as `cfg` says, in order. Each store is one CCSD commit, so a failure part
/// way leaves the earlier ones stored, and the error says how to repair that.
fn store_in_ccsd(
    cfg: &InitHost,
    passwords: &[(String, Zeroizing<String>)],
) -> Result<Vec<(String, u64)>, InitHostError> {
    let target = &cfg.ccsd;
    let refuse = |e: String| InitHostError::Ccsd(format!("{e}. {}", rerun_after_a_change(cfg)));
    let mut client = connect(target).map_err(refuse)?;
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
        .map_err(|e: CcsdError| refuse(format!("{path}: {e}")))?;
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

/// Check that CCSD can store the passwords, create the roles and databases through the admin brokers, prove each role holds its derived password, store every
/// role password in CCSD, and write the KMS key file or, with `kms_target`, store the master keys in CCSD instead. The
/// admin's password is never read.
pub fn run(cfg: &InitHost, phrase: &str) -> Result<Report, InitHostError> {
    if cfg.epoch == 0 {
        return Err(InitHostError::Epoch);
    }
    if cfg.recover_failed_generate && cfg.kms_target.is_none() {
        return Err(InitHostError::KmsTarget(
            "--recover-failed-generate is refused without --kms-ccsd-path: it recovers only a keyring CCSD was to hold"
                .into(),
        ));
    }
    if cfg.recover_failed_generate && !cfg.generated_phrase {
        return Err(InitHostError::KmsTarget(
            "--recover-failed-generate is refused without --generate: it recovers a run whose new phrase was never shown, and makes another"
                .into(),
        ));
    }
    if let Some(path) = &cfg.kms_target {
        check_kms_target(cfg, path)?;
    }
    let specs = roles_of(cfg)?;
    let entropy = mnemonic::parse(phrase).map_err(InitHostError::Phrase)?;
    // Only the file form carries keys over and has an output directory.
    let previous = match cfg.kms_target {
        None => {
            let previous = previous_keys_of(cfg)?;
            check_out_dir(&cfg.out_dir)?;
            previous
        }
        Some(_) => Vec::new(),
    };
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
    // Held from before the checks to the end of the run, so no other run changes what they found.
    let mut lock = match &cfg.kms_target {
        Some(_) => Some(RunLock::take(cfg)?),
        None => None,
    };
    // The last checks before the first change.
    if let Some(path) = &cfg.kms_target {
        check_no_key_is_lost(cfg, path, &specs, &entropy)?;
    }
    check_ccsd_can_store(&cfg.ccsd, &specs)?;
    if let Some(path) = &cfg.kms_target {
        // Recorded before any password changes: only a run that left the first record can be recovered, and a run
        // that left the second ends that.
        let started = if cfg.generated_phrase {
            generate_marker(path)
        } else {
            given_marker(path)
        };
        make_marker(cfg, &started, b"1").map_err(|e| {
            InitHostError::KmsTarget(format!(
                "--kms-ccsd-path {path} is refused, and no password was changed: {e}"
            ))
        })?;
    }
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
    let stored = store_in_ccsd(cfg, &to_store)?;

    let mut warnings = Vec::new();
    let (files, kms) = match &cfg.kms_target {
        None => (write_files(cfg, &entropy, &previous)?, None),
        Some(path) => {
            record_epochs(cfg, &entropy, path)?;
            #[cfg(test)]
            tests::before_keyring_store();
            if let Some(lock) = &mut lock {
                lock.prove(path)?;
            }
            let version = store_keyring(cfg, &entropy, path)?;
            #[cfg(test)]
            tests::after_the_keyring_store();
            if let Err(e) = after_keyring_store(cfg, path) {
                // Failing here would hide the only copy of a generated phrase of a keyring CCSD holds.
                if !cfg.generated_phrase {
                    return Err(e);
                }
                warnings.push(e.to_string());
            }
            (Vec::new(), Some((path.clone(), version)))
        }
    };
    Ok(Report {
        roles: specs.iter().map(|s| s.role.clone()).collect(),
        stored,
        files,
        kms,
        epoch: cfg.epoch,
        warnings,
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

/// Why the command line failed: what to print, and the exit code. The code is 1 when CCSD did not store the master
/// keys (`--kms-ccsd-path`), which happens after the roles are set up, and 2 for everything else.
#[derive(Debug)]
pub struct Failure {
    pub code: u8,
    pub message: String,
}

impl From<String> for Failure {
    fn from(message: String) -> Failure {
        Failure { code: 2, message }
    }
}

impl From<&str> for Failure {
    fn from(message: &str) -> Failure {
        Failure::from(message.to_string())
    }
}

impl From<InitHostError> for Failure {
    fn from(e: InitHostError) -> Failure {
        let code = if matches!(e, InitHostError::KmsStore(_)) {
            1
        } else {
            2
        };
        Failure {
            code,
            message: e.to_string(),
        }
    }
}

/// The command line of the database part: `melt init-host [--settings FILE] (--out DIR | --kms-ccsd-path PATH)
/// [--ccsd-socket PATH] --owner-uid UID --admin-broker DB=ENDPOINT:SOCKET... [--roles FILE] [--provider NAME] [--ccsd-env-lower-security] [--user U]
/// [--database D] [--epoch N] [--previous-keys FILE] [--generate] [--recover-failed-generate]`.
/// `--settings` names the project's CCSD settings file, `deploy/cred.yaml` when it exists. The CCSD roles it lists under
/// `start` are started first ([`cred_stage`]). Its `socket` is core's socket unless `--ccsd-socket` names one.
/// `--roles` declares the app's roles. Without it init-host creates the blueprint's three.
/// `--out` is where the KMS key file is written, and `--previous-keys` names the key file of the epoch before, required
/// above epoch 1. `--kms-ccsd-path` stores the master keys in CCSD at PATH for `--owner-uid` instead: it writes no
/// file, takes neither `--out` nor `--previous-keys`, and refuses `--generate` above epoch 1. With it `--epoch` is
/// required, and no flag but `--admin-broker` may be given twice. `--recover-failed-generate` is taken only with it and
/// `--generate`, for a run whose new phrase was never shown, where CCSD holds nothing at PATH.
/// One `--admin-broker` names the admin role's CCSD broker for each database init-host touches: the admin's own
/// database and each role's. The phrase comes from standard input, and never from an argument or the environment.
/// Standard input holds nothing else, and nothing at all with `--generate`: no admin password is read. `input` reads it,
/// and is called once every flag is checked and every role to start runs. Returns what to print. With `--generate` that is the new phrase, shown once, after everything succeeded.
pub fn cli(
    args: &[String],
    input: impl FnOnce() -> std::io::Result<String>,
) -> Result<String, Failure> {
    let (mut out, mut generate) = (None::<String>, false);
    let mut brokers: BTreeMap<String, BrokerEndpoint> = BTreeMap::new();
    let (mut user, mut database, mut epoch) =
        ("postgres".to_string(), "postgres".to_string(), 1u32);
    let (mut socket, mut owner_uid, mut provider, mut env_opt_in) =
        (None::<String>, None::<u32>, None::<String>, false);
    let (mut roles, mut previous_keys) = (None::<PathBuf>, None::<PathBuf>);
    let (mut kms_target, mut recover) = (None::<String>, false);
    let mut settings = None::<PathBuf>;
    // Each flag given, and the first given twice. One broker per database is given with one --admin-broker each.
    let (mut given, mut repeated) = (BTreeSet::<&str>::new(), None::<&str>);
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        if flag != "--admin-broker" && !given.insert(flag) {
            repeated.get_or_insert(flag);
        }
        let mut value = |name: &str| {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{name} needs a value"))
        };
        match flag.as_str() {
            "--generate" => generate = true,
            "--host" | "--port" => return Err(format!(
                "{flag} is refused: init-host reaches Postgres only through the admin role's CCSD brokers. Name one per database with --admin-broker <database>=<endpoint>:<socket>"
            )
            .into()),
            "--admin-broker" => {
                let (db, b) = parse_admin_broker(&value("--admin-broker")?)?;
                if brokers.insert(db.clone(), b).is_some() {
                    return Err(format!(
                        "--admin-broker {db} is named twice. A database has one admin broker"
                    )
                    .into());
                }
            }
            "--user" => user = value("--user")?,
            "--database" => database = value("--database")?,
            "--out" => out = Some(value("--out")?),
            "--settings" => settings = Some(PathBuf::from(value("--settings")?)),
            "--ccsd-socket" => socket = Some(value("--ccsd-socket")?),
            "--provider" => provider = Some(value("--provider")?),
            "--roles" => roles = Some(PathBuf::from(value("--roles")?)),
            "--previous-keys" => previous_keys = Some(PathBuf::from(value("--previous-keys")?)),
            "--kms-ccsd-path" => kms_target = Some(value("--kms-ccsd-path")?),
            "--ccsd-env-lower-security" => env_opt_in = true,
            "--recover-failed-generate" => recover = true,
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
            other => return Err(format!("unknown option {other}").into()),
        }
    }
    let out_dir = match (&kms_target, out) {
        (Some(_), Some(_)) => return Err(
            "--out is refused with --kms-ccsd-path: the master keys go to CCSD, never to a file"
                .into(),
        ),
        // Nothing is written, so there is no directory.
        (Some(_), None) => PathBuf::new(),
        (None, Some(out)) => PathBuf::from(out),
        (None, None) => return Err("--out is required".into()),
    };
    // A stored keyring is replaced for good, so nothing about this form is left to a default or to the last of two.
    if kms_target.is_some() {
        if let Some(flag) = repeated {
            return Err(format!(
                "{flag} is given twice. With --kms-ccsd-path each flag but --admin-broker is given once"
            )
            .into());
        }
        if !given.contains("--epoch") {
            return Err("--epoch is required with --kms-ccsd-path: the keyring holds every version up to it, so name it".into());
        }
    }
    if recover && kms_target.is_none() {
        return Err("--recover-failed-generate is refused without --kms-ccsd-path: it recovers only a keyring CCSD was to hold".into());
    }
    if recover && !generate {
        return Err("--recover-failed-generate is refused without --generate: it recovers a run whose new phrase was never shown, and makes another".into());
    }
    // A new phrase derives none of the earlier versions, so its keyring would replace each of them with a wrong key.
    if kms_target.is_some() && generate && epoch > 1 {
        return Err("--generate is refused with --kms-ccsd-path above epoch 1: a new phrase holds no earlier key version, so its keyring would replace every older key with a wrong one. Give the phrase of the epochs before on standard input".into());
    }
    let (settings_file, settings) = cred_stage::settings(settings)?;
    let socket = socket.or_else(|| settings.socket.clone()).ok_or_else(|| {
        format!(
            "--ccsd-socket is required, or the key `socket` in {}: every database password is stored in CCSD, never in a file",
            settings_file.display()
        )
    })?;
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
    if !settings.start.is_empty() {
        cred_stage::Stage::new(settings, &settings_file)?.start()?;
    }
    let input = input().map_err(|_| "could not read standard input")?;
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
        out_dir,
        epoch,
        ccsd: CcsdTarget {
            socket: PathBuf::from(socket),
            owner_uid,
            delivery,
            timeout: Duration::from_secs(30),
        },
        roles,
        previous_keys,
        kms_target,
        recover_failed_generate: recover,
        generated_phrase: generated,
    };
    let report = run(&cfg, &phrase)?;
    // Where the master keys went: the key file, or CCSD.
    let keys = match &report.kms {
        Some((path, version)) => format!(
            "stored kms master keys at {path} version {version} for UID {} (epochs 1 to {})",
            cfg.ccsd.owner_uid, report.epoch
        ),
        None => report
            .files
            .iter()
            .map(|f| f.display().to_string())
            .collect::<Vec<_>>()
            .join("\n"),
    };
    let mut text = format!(
        "initialised {} roles at epoch {}\nstored in CCSD for UID {} as {}:\n{}\n{keys}\n",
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
    );
    for warning in &report.warnings {
        text.push_str(&format!("\nWARNING: {warning}\n"));
    }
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

    /// [`super::cli`] with `input` on standard input.
    fn cli(args: &[String], input: &str) -> Result<String, Failure> {
        super::cli(args, || Ok(input.to_string()))
    }
    use ccsd_protocol::{read_frame, write_frame, Message};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    use super::ccsd_support::{
        files_holding, me, AdminBrokers as Served, Dir, TestCcsd, ADMIN_BROKER_SOCKET, PROVIDER,
        SCOPE, STORE_ID,
    };
    use ccsd_core::policy::{
        Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
    };
    use melt_test::ccsd::SESSION_SECS;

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
            kms_target: None,
            recover_failed_generate: false,
            generated_phrase: false,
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

    /// Each default role's verifier in Postgres. Every role must have one.
    fn verifiers(fx: &Fx) -> Vec<String> {
        let held = held_by(fx).passwords;
        held.into_iter().map(|v| v.unwrap()).collect()
    }

    /// Whether the password CCSD holds for `role` logs in to Postgres, through a broker of that role's own.
    fn ccsd_password_works(fx: &Fx, role: &str, db: &str) -> bool {
        let path = format!("{BROKER_PATH_PREFIX}{role}");
        let served = fx.c.admin_brokers(&path, role, &[db]);
        Connection::connect(&ConnectOptions {
            host: served.endpoints[0].1 .0.display().to_string(),
            port: ADMIN_BROKER_SOCKET,
            user: role.into(),
            password: Redacted::new(String::new()),
            database: db.into(),
            ..admin(&fx.pg)
        })
        .is_ok()
    }

    fn assert_both_sides_equal(fx: &Fx) {
        for (role, db) in DBS {
            assert!(ccsd_password_works(fx, role, db), "{role} differs");
        }
    }

    /// A socket in front of `c` that passes each message on. While the flag is up, it closes a connection in place of
    /// answering its second `VaultImport`, as a CCSD that dies after it stored one role password.
    fn dies_after_one_store(c: &TestCcsd) -> (PathBuf, Arc<AtomicBool>) {
        let socket = c.sock_dir.0.join("dies.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let dies = Arc::new(AtomicBool::new(true));
        let (core, up) = (c.socket.clone(), dies.clone());
        std::thread::spawn(move || {
            for client in listener.incoming() {
                let (Ok(mut client), Ok(mut core)) = (client, UnixStream::connect(&core)) else {
                    return;
                };
                let mut stores = 0;
                while let Ok(request) = read_frame(&mut client) {
                    stores += usize::from(matches!(request.message, Message::VaultImport { .. }));
                    if stores > 1 && up.load(Ordering::SeqCst) {
                        break;
                    }
                    if write_frame(&mut core, &request).is_err() {
                        break;
                    }
                    let Ok(reply) = read_frame(&mut core) else {
                        break;
                    };
                    if write_frame(&mut client, &reply).is_err() {
                        break;
                    }
                }
            }
        });
        (socket, dies)
    }

    /// A CCSD that is down is found before any password changes, on a host whose roles have passwords.
    #[test]
    fn a_ccsd_nothing_listens_on_fails_the_run_before_any_password_changes() {
        let fx = fx();
        let (p, first, out) = (phrase(), scratch("dead1"), scratch("dead2"));
        run(&host(&fx, &first, 1), &p).unwrap();
        let before = verifiers(&fx);
        let dead = fx.c.sock_dir.0.join("dead.sock");
        drop(UnixListener::bind(&dead).unwrap());
        let mut cfg = InitHost {
            previous_keys: Some(first.join("kms/master.keys")),
            ..host(&fx, &out, 2)
        };
        cfg.ccsd.socket = dead.clone();
        let e = run(&cfg, &p).unwrap_err().to_string();
        assert!(verifiers(&fx) == before, "a password changed: {e}");
        assert!(e.contains(&dead.display().to_string()), "{e}");
        assert!(e.contains("No password was changed"), "{e}");
        assert!(!out.exists(), "no output directory");
        let _ = fs::remove_dir_all(first);
    }

    /// A CCSD that answers and refuses this UID the vault, or can hold nothing at a role's path, is found before any
    /// password changes. One with no vault yet gets its vault and the passwords.
    #[test]
    fn a_ccsd_that_refuses_the_vault_fails_the_run_before_any_password_changes() {
        let fx = fx();
        let (p, first, out) = (phrase(), scratch("refuse1"), scratch("refuse2"));
        run(&host(&fx, &first, 1), &p).unwrap();
        let before = verifiers(&fx);

        // A real core with a vault, whose one administrator is another UID.
        let (store, sock) = (Dir::new("nadm"), Dir::new("nads"));
        let mut config = ccsd_core::runtime::Config::new(&store.0, STORE_ID);
        config.admins = [me() + 1].into();
        let core = Arc::new(ccsd_core::runtime::Runtime::bootstrap(config).unwrap());
        core.init_vault(me() + 1).unwrap();
        let socket = sock.0.join("core.sock");
        let tokio = tokio::runtime::Runtime::new().unwrap();
        {
            let _entered = tokio.enter();
            let daemon = ccsd_core::daemon::Daemon::bind(ccsd_core::daemon::Config {
                socket_path: socket.clone(),
                allowed_uids: [me()].into(),
                frame_deadline: Duration::from_secs(5),
            });
            tokio.spawn(daemon.unwrap().with_runtime(core).run());
        }
        let mut cfg = InitHost {
            previous_keys: Some(first.join("kms/master.keys")),
            ..host(&fx, &out, 2)
        };
        cfg.ccsd.socket = socket;
        let e = run(&cfg, &p).unwrap_err().to_string();
        assert!(verifiers(&fx) == before, "a password changed: {e}");
        assert!(e.contains("Unauthorized"), "{e}");
        assert!(e.contains("No password was changed"), "{e}");
        assert!(!out.exists(), "no output directory");

        // CCSD takes no '.' in a path.
        let file = roles_file(
            "dot",
            "roles:\n  - {role: app.rw, database: superfield_app, rights: read_write}\n",
        );
        let cfg = InitHost {
            admin: brokers_of(&fx, &[DATABASE, "superfield_app"]),
            roles: Some(file),
            ..host(&fx, &out, 1)
        };
        let e = run(&cfg, &p).unwrap_err().to_string();
        assert_eq!(roles_named(&fx.pg, "app.rw"), "0", "{e}");
        assert!(e.contains("/melt/db/app.rw"), "{e}");
        assert!(e.contains("No password was changed"), "{e}");

        let fresh = TestCcsd::start(upstream(&fx.pg), &["/melt/db/**"]);
        let cfg = InitHost {
            ccsd: target(&fresh, broker()),
            ..host(&fx, &out, 1)
        };
        run(&cfg, &p).unwrap();
        assert_eq!(fresh.entries("/melt/db/audit_w").len(), 1);
        for d in [first, out] {
            let _ = fs::remove_dir_all(d);
        }
    }

    /// CCSD dies after it stored one role password. The error names the rerun, and that rerun repairs the host, with
    /// the key file and with the keyring in CCSD.
    #[test]
    fn a_ccsd_that_dies_between_two_stores_is_repaired_by_the_rerun_the_error_names() {
        for kms in [false, true] {
            let fx = fx();
            let (p, first, out) = (phrase(), scratch("part1"), scratch("part2"));
            let form = |dir: &Path, epoch: u32| InitHost {
                kms_target: kms.then(|| KMS_PATH.into()),
                previous_keys: (!kms && epoch > 1).then(|| first.join("kms/master.keys")),
                ..host(&fx, dir, epoch)
            };
            run(&form(&first, 1), &p).unwrap();
            let (socket, dies) = dies_after_one_store(&fx.c);
            let mut cfg = form(&out, 2);
            cfg.ccsd.socket = socket;
            let e = run(&cfg, &p).unwrap_err();
            assert!(matches!(e, InitHostError::Ccsd(_)), "{e}");
            let e = e.to_string();
            for want in [
                "/melt/db/analytics_w",
                "Postgres and CCSD can differ",
                "with the same recovery phrase, --epoch 2 and the same other arguments",
            ] {
                assert!(e.contains(want), "no {want:?} in: {e}");
            }
            assert!(!e.contains(p.as_str()), "the phrase is shown");
            for (role, _) in DBS {
                let shown = e.contains(password_of(&p, role, 2).as_str());
                assert!(!shown, "a password is shown");
            }
            assert!(!out.exists(), "no output directory");
            assert!(ccsd_password_works(&fx, "app_rw", "superfield_app"));
            assert!(
                !ccsd_password_works(&fx, "analytics_w", "superfield_analytics"),
                "the two sides must differ here, or the rerun proves nothing"
            );

            dies.store(false, Ordering::SeqCst);
            run(&cfg, &p).unwrap();
            assert_both_sides_equal(&fx);
            for d in [first, out] {
                let _ = fs::remove_dir_all(d);
            }
        }
    }

    /// The same fault with `--generate`, whose phrase nobody saw. The error names a rerun that makes another phrase.
    #[test]
    fn a_generate_run_that_ccsd_failed_part_way_is_repaired_by_a_new_phrase() {
        let fx = fx();
        let out = scratch("part-gen");
        let (socket, dies) = dies_after_one_store(&fx.c);
        let on_it = |more: &[&str]| {
            let mut args = kms_args(&fx, more);
            args[1] = socket.display().to_string();
            args
        };
        let kms = ["--kms-ccsd-path", KMS_PATH, "--epoch", "1", "--generate"];
        let again = [&kms[..], &["--recover-failed-generate"]].concat();
        let file = ["--out", out.to_str().unwrap(), "--generate"];
        for (first, rerun, want) in [
            (
                &kms[..],
                &again[..],
                "with --generate --recover-failed-generate, --epoch 1 and",
            ),
            (&file[..], &file[..], "with --generate, --epoch 1 and"),
        ] {
            dies.store(true, Ordering::SeqCst);
            let e = cli(&on_it(first), "").unwrap_err();
            assert_eq!(e.code, 2, "{}", e.message);
            assert!(e.message.contains(want), "{}", e.message);
            assert!(e.message.contains("was never shown"), "{}", e.message);
            assert!(!ccsd_password_works(
                &fx,
                "analytics_w",
                "superfield_analytics"
            ));

            dies.store(false, Ordering::SeqCst);
            let text = cli(&on_it(rerun), "").unwrap();
            assert_both_sides_equal(&fx);
            let pw = password_of(text.lines().last().unwrap(), "app_rw", 1);
            assert!(login(&fx.pg, "app_rw", &pw, "superfield_app").is_ok());
        }
        let _ = fs::remove_dir_all(out);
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
            let e = cli(&args, stdin).unwrap_err().message;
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
        let e = cli(&bad, "").unwrap_err().message;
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
        .unwrap_err()
        .message;
        assert!(e.contains("--previous-keys"), "{e}");
        assert!(!tmp.exists());
        assert_eq!(roles_named(&fx.pg, "app_rw"), "0");
    }

    /// Where the tests keep the master keys in CCSD.
    const KMS_PATH: &str = "/melt/kms/master-keys";

    /// init-host storing the master keys at [`KMS_PATH`]. `out` is the output directory it must leave alone.
    fn kms_host(fx: &Fx, out: &Path, epoch: u32) -> InitHost {
        InitHost {
            kms_target: Some(KMS_PATH.into()),
            ..host(fx, out, epoch)
        }
    }

    /// The administrator's rule for the app that owns a keyring, here this UID: it may have `path` released (action
    /// `release`, Tier 0, delivery mode `socket-release`).
    fn release_rule(path: &str) -> Rule {
        Rule {
            id: "kms-keyring".into(),
            kind: RuleKind::Allow,
            selectors: Selectors {
                actions: [Action::Release].into(),
                uids: [me()].into(),
                paths: [path.to_string()].into(),
                tiers: [0].into(),
            },
            constraints: Constraints {
                delivery_modes: Some([DeliveryMode::SocketRelease].into()),
                ..Default::default()
            },
        }
    }

    /// A Development policy of `rules` at policy epoch `epoch`.
    fn policy(epoch: u64, rules: Vec<Rule>) -> Policy {
        Policy {
            store_id: STORE_ID,
            policy_epoch: epoch,
            roster_epoch: 1,
            mode: Mode::Development,
            rules,
            sources: Default::default(),
        }
    }

    /// Replaces CCSD's policy with [`policy`].
    fn apply(c: &TestCcsd, epoch: u64, rules: Vec<Rule>) {
        c.rt.apply_policy(me(), &policy(epoch, rules).encode())
            .unwrap();
    }

    /// Lets this UID have [`KMS_PATH`] released. It replaces the policy, the admin brokers' rule included, so a test
    /// applies it after its last run.
    fn allow_keyring_release(c: &TestCcsd) {
        apply(c, 2, vec![release_rule(KMS_PATH)]);
    }

    /// [`fx`] whose policy also lets this UID have [`KMS_PATH`] released, applied before the admin brokers start, so
    /// a test reads the stored keyring between runs.
    fn fx_releasing() -> Fx {
        let pg = start();
        let c = TestCcsd::start(upstream(&pg), &["/melt/db/**"]);
        // The rule `TestCcsd::start` applies, for the admin brokers.
        let brokers = Rule {
            id: "melt-db".into(),
            kind: RuleKind::Allow,
            selectors: Selectors {
                actions: [Action::Authorize].into(),
                uids: [me()].into(),
                paths: ["/melt/db/**".to_string()].into(),
                tiers: [1].into(),
            },
            constraints: Constraints {
                max_local_lifetime_secs: Some(SESSION_SECS),
                scopes: Some([SCOPE.to_string()].into()),
                destinations: Some([upstream(&pg).to_string()].into()),
                delivery_modes: Some([DeliveryMode::CcsdProxy].into()),
                ..Default::default()
            },
        };
        apply(&c, 2, vec![brokers, release_rule(KMS_PATH)]);
        c.import(ADMIN_PATH, &pg.password);
        let served = c.admin_brokers(ADMIN_PATH, USER, &ADMIN_DBS);
        Fx { served, c, pg }
    }

    /// What CCSD releases at [`KMS_PATH`] to this UID over its socket, and the version, or the refusal's text.
    fn release_keyring(c: &TestCcsd) -> Result<(Zeroizing<Vec<u8>>, u64), String> {
        CcsdClient::connect(&c.socket, Duration::from_secs(30))
            .and_then(|mut client| client.secret_release(KMS_PATH))
            .map_err(|e| e.to_string())
    }

    /// The keys a released keyring holds, as an app reads them.
    fn parsed(text: &[u8]) -> Vec<(u32, [u8; 32])> {
        melt_cred::keyfile::parse(std::str::from_utf8(text).unwrap()).unwrap()
    }

    /// The master keys the phrase derives at each of `versions`.
    fn derived(p: &str, versions: std::ops::RangeInclusive<u32>) -> Vec<(u32, [u8; 32])> {
        let entropy = mnemonic::parse(p).unwrap();
        versions
            .map(|v| (v, *derive(&entropy, "kms-master", v)))
            .collect()
    }

    fn hex(key: &[u8; 32]) -> String {
        key.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// Every directory entry under `dir`, at any depth, named `name`.
    fn entries_named(dir: &Path, name: &str) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            let Ok(entries) = fs::read_dir(&d) else {
                continue;
            };
            for e in entries.flatten() {
                if e.file_name() == *name {
                    found.push(e.path());
                }
                if e.file_type().is_ok_and(|t| t.is_dir()) {
                    stack.push(e.path());
                }
            }
        }
        found
    }

    /// `melt init-host` on the CCSD and brokers of `fx`, for this UID, with `more` after those arguments.
    fn kms_args(fx: &Fx, more: &[&str]) -> Vec<String> {
        let mut v = a(&[
            "--ccsd-socket",
            &fx.c.socket.display().to_string(),
            "--owner-uid",
            &me().to_string(),
        ]);
        v.extend(fx.served.args());
        v.extend(a(more));
        v
    }

    /// No default role was made, and CCSD holds no password and nothing at [`KMS_PATH`].
    fn assert_nothing_changed(fx: &Fx) {
        for (role, _) in DBS {
            assert_eq!(roles_named(&fx.pg, role), "0", "{role} was created");
            for prefix in [BROKER_PATH_PREFIX, ENV_PATH_PREFIX] {
                let path = format!("{prefix}{role}");
                assert!(fx.c.entries(&path).is_empty(), "{path} was stored");
            }
        }
        assert!(fx.c.entries(KMS_PATH).is_empty(), "a keyring was stored");
        assert!(
            fx.c.entries(&epoch_marker(KMS_PATH, 1)).is_empty(),
            "an epoch was recorded"
        );
        assert_eq!(admin_versions(&fx.c), [1]);
    }

    /// Every byte of CCSD's vault. Each commit rewrites it, so equal bytes mean no entry was made or changed.
    fn vault(c: &TestCcsd) -> Vec<u8> {
        fs::read(c.store.0.join("vault.db")).unwrap()
    }

    /// What a refused run must leave as it was: each default role's verifier, CCSD's vault, and the keyring as its
    /// owner has it released, bytes and version or CCSD's refusal.
    struct Held {
        passwords: Vec<Option<String>>,
        vault: Vec<u8>,
        keyring: Result<(Zeroizing<Vec<u8>>, u64), String>,
    }

    fn held_by(fx: &Fx) -> Held {
        let mut a = Connection::connect(&admin(&fx.pg)).unwrap();
        let passwords = DBS
            .iter()
            .map(|(role, _)| {
                let rows = a
                    .query(
                        "select rolpassword from pg_authid where rolname = $1",
                        &[Some(*role)],
                    )
                    .unwrap();
                rows.rows.first().and_then(|r| r[0].clone())
            })
            .collect();
        Held {
            passwords,
            vault: vault(&fx.c),
            keyring: release_keyring(&fx.c),
        }
    }

    /// Runs the command line, which must refuse by name and change nothing. Every fault is found before any is
    /// reported, so a refusal that came too late shows each thing it changed.
    fn assert_refused_untouched(fx: &Fx, label: &str, args: &[String], input: &str, want: &str) {
        let before = held_by(fx);
        let result = cli(args, input);
        let after = held_by(fx);
        let mut faults = Vec::new();
        match &result {
            // The report is not shown: with --generate it holds a phrase.
            Ok(_) => faults.push("the command exited 0".to_string()),
            Err(f) if f.code == 0 || !f.message.contains(want) => faults.push(format!(
                "exit {} with {:?}, not {want:?}",
                f.code, f.message
            )),
            Err(_) => {}
        }
        if after.passwords != before.passwords {
            faults.push("a role password changed".into());
        }
        if after.vault != before.vault {
            faults.push("a CCSD entry changed or was made".into());
        }
        if after.keyring != before.keyring {
            faults.push("the released keyring changed".into());
        }
        assert!(faults.is_empty(), "{label}: {}", faults.join("; "));
    }

    /// Sets `role`'s password in Postgres by hand, as something other than init-host would. The server stores a
    /// verifier it is given as it is, and makes one of anything else.
    fn set_password(pg: &TestPg, role: &str, password: &str) {
        Connection::connect(&admin(pg))
            .unwrap()
            .batch_execute(&format!("alter role {role} password '{password}'"))
            .unwrap();
    }

    /// Sets every default role back to the password the phrase derives for it at `epoch`.
    fn set_passwords_of(pg: &TestPg, p: &str, epoch: u32) {
        for (role, _) in DBS {
            let verifier = melt_pg::scram_verifier(&password_of(p, role, epoch));
            set_password(pg, role, &verifier);
        }
    }

    /// Each refusal that protects a stored keyring: the run exits non-zero by name before it changes any role's
    /// password or any CCSD entry, and the owner has the same keyring released. The one override recovers a new host
    /// whose generated phrase was never shown.
    #[test]
    fn init_host_never_loses_a_stored_key() {
        let fx = fx_releasing();
        let dir = scratch("kms-never-lost");
        let (p, other) = (phrase(), phrase());
        let line = |p: &str| format!("{p}\n");
        let kms = |fx: &Fx, more: &[&str]| {
            let mut v = kms_args(fx, &["--kms-ccsd-path", KMS_PATH]);
            v.extend(a(more));
            v
        };
        for epoch in ["1", "2"] {
            cli(&kms(&fx, &["--epoch", epoch]), &line(&p)).unwrap();
        }
        assert!(parsed(&release_keyring(&fx.c).unwrap().0) == derived(&p, 1..=2));

        // The roles hold epoch 1's passwords again, as after a restored database, so the phrase matches them and
        // only CCSD's record of the epochs stands between this run and the key of epoch 2.
        set_passwords_of(&fx.pg, &p, 1);
        assert_refused_untouched(
            &fx,
            "a lower epoch with the roles set back to it",
            &kms(&fx, &["--epoch", "1"]),
            &line(&p),
            "--epoch 1 is refused: it is not higher",
        );
        set_passwords_of(&fx.pg, &p, 2);

        let out = dir.join("out").display().to_string();
        for (label, args, stdin, want) in [
            (
                "no --epoch",
                kms(&fx, &[]),
                line(&p),
                "--epoch is required with --kms-ccsd-path",
            ),
            (
                "--epoch twice",
                kms(&fx, &["--epoch", "3", "--epoch", "1"]),
                line(&p),
                "--epoch is given twice",
            ),
            (
                "the path twice",
                kms(&fx, &["--kms-ccsd-path", "/melt/kms/other", "--epoch", "3"]),
                line(&p),
                "--kms-ccsd-path is given twice",
            ),
            (
                "a lower epoch",
                kms(&fx, &["--epoch", "1"]),
                line(&p),
                "--epoch 1 is refused: it is not higher",
            ),
            (
                "an equal epoch",
                kms(&fx, &["--epoch", "2"]),
                line(&p),
                "--epoch 2 is refused: it is not higher",
            ),
            (
                "another phrase",
                kms(&fx, &["--epoch", "3"]),
                line(&other),
                "it matches no password a declared role holds",
            ),
            (
                "--generate on a stored keyring",
                kms(&fx, &["--generate", "--epoch", "1"]),
                String::new(),
                "--epoch 1 is refused: it is not higher",
            ),
            (
                "--generate at a higher epoch",
                kms(&fx, &["--generate", "--epoch", "3"]),
                String::new(),
                "--generate is refused with --kms-ccsd-path above epoch 1",
            ),
            (
                "the override without --generate",
                kms(&fx, &["--recover-failed-generate", "--epoch", "3"]),
                line(&p),
                "--recover-failed-generate is refused without --generate",
            ),
            (
                "the override without the CCSD form",
                kms_args(
                    &fx,
                    &["--out", &out, "--generate", "--recover-failed-generate"],
                ),
                String::new(),
                "--recover-failed-generate is refused without --kms-ccsd-path",
            ),
            (
                "the override on a stored keyring",
                kms(
                    &fx,
                    &["--generate", "--recover-failed-generate", "--epoch", "1"],
                ),
                String::new(),
                "a recovery never replaces a stored key",
            ),
        ] {
            assert_refused_untouched(&fx, label, &args, &stdin, want);
        }
        let cfg = InitHost {
            recover_failed_generate: true,
            ..host(&fx, &dir.join("out"), 1)
        };
        let e = run(&cfg, &p).unwrap_err();
        assert!(matches!(e, InitHostError::KmsTarget(_)), "{e}");

        // The file form with another phrase takes the roles over. That phrase now matches them, and is still not the
        // phrase of the stored keyring.
        run(&host(&fx, &dir.join("file"), 1), &other).unwrap();
        assert_refused_untouched(
            &fx,
            "another phrase the roles were changed to",
            &kms(&fx, &["--epoch", "3"]),
            &line(&other),
            "it is not the phrase init-host recorded",
        );
        // One role back on its own phrase is enough to rotate again, and every key is still there.
        let verifier = melt_pg::scram_verifier(&password_of(&p, "app_rw", 2));
        set_password(&fx.pg, "app_rw", &verifier);
        cli(&kms(&fx, &["--epoch", "3"]), &line(&p)).unwrap();
        let (text, version) = release_keyring(&fx.c).unwrap();
        assert_eq!(version, 3);
        assert!(parsed(&text) == derived(&p, 1..=3));
        assert!(!dir.join("out").exists(), "nothing was written there");

        // The override recovers no host that another form set up: CCSD records no --generate run there.
        let fx = fx_releasing();
        run(&host(&fx, &dir.join("lost"), 1), &phrase()).unwrap();
        assert_refused_untouched(
            &fx,
            "--generate on a host whose roles have passwords",
            &kms(&fx, &["--generate", "--epoch", "1"]),
            "",
            "it matches no password a declared role holds",
        );
        let recover = |fx: &Fx| {
            kms(
                fx,
                &["--generate", "--recover-failed-generate", "--epoch", "1"],
            )
        };
        assert_refused_untouched(
            &fx,
            "the override on a host set up with a key file",
            &recover(&fx),
            "",
            "CCSD records no --generate run",
        );

        // The one case for the override: a new host whose run with --generate failed after it changed the roles, so
        // nobody saw its phrase. Here the run loses its lock right before the keyring store.
        let fx = fx_releasing();
        before_the_keyring_store(end_the_lock_session(&fx.pg));
        let e = cli(&kms(&fx, &["--generate", "--epoch", "1"]), "").unwrap_err();
        assert_eq!(e.code, 1, "{}", e.message);
        assert!(fx.c.entries(KMS_PATH).is_empty(), "a keyring was stored");
        assert_refused_untouched(
            &fx,
            "--generate again after the failed run",
            &kms(&fx, &["--generate", "--epoch", "1"]),
            "",
            "--epoch 1 is refused: it is not higher",
        );
        let text = cli(&recover(&fx), "").unwrap();
        let shown = text.lines().last().unwrap();
        assert!(parsed(&release_keyring(&fx.c).unwrap().0) == derived(shown, 1..=1));
        let pw = password_of(shown, "app_rw", 1);
        assert!(login(&fx.pg, "app_rw", &pw, "superfield_app").is_ok());
        // The recovered host rotates with the phrase it was shown.
        cli(&kms(&fx, &["--epoch", "2"]), &line(shown)).unwrap();
        assert!(parsed(&release_keyring(&fx.c).unwrap().0) == derived(shown, 1..=2));

        // A keyring retired by hand leaves nothing at the path, and the override still never opens on it.
        fx.c.rt.retire_secret(me(), KMS_PATH, 2).unwrap();
        assert_refused_untouched(
            &fx,
            "the override on a path whose keyring was retired",
            &recover(&fx),
            "",
            "a keyring was stored",
        );
        // A new host whose phrase is lost starts again once the roles have no passwords, at another path.
        for (role, _) in DBS {
            Connection::connect(&admin(&fx.pg))
                .unwrap()
                .batch_execute(&format!("alter role {role} password null"))
                .unwrap();
        }
        let mut again = kms_args(&fx, &["--kms-ccsd-path", "/melt/kms/second"]);
        again.extend(a(&["--generate", "--epoch", "1"]));
        cli(&again, "").unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    /// What a test does at one point of a run on its own thread.
    type Hook = std::cell::RefCell<Option<Box<dyn FnOnce()>>>;

    std::thread_local! {
        static BEFORE_STORE: Hook = const { std::cell::RefCell::new(None) };
        static AFTER_STORE: Hook = const { std::cell::RefCell::new(None) };
    }

    fn fire(hook: &'static std::thread::LocalKey<Hook>) {
        if let Some(f) = hook.with(|h| h.borrow_mut().take()) {
            f();
        }
    }

    /// [`run`] calls this after the records are made and before it proves its lock and stores the keyring.
    pub(super) fn before_keyring_store() {
        fire(&BEFORE_STORE);
    }

    /// [`run`] calls this right after CCSD stored the keyring.
    pub(super) fn after_the_keyring_store() {
        fire(&AFTER_STORE);
    }

    fn before_the_keyring_store(f: impl FnOnce() + 'static) {
        BEFORE_STORE.with(|h| *h.borrow_mut() = Some(Box::new(f)));
    }

    fn after_keyring_stored(f: impl FnOnce() + 'static) {
        AFTER_STORE.with(|h| *h.borrow_mut() = Some(Box::new(f)));
    }

    /// The sessions that hold init-host's lock.
    const LOCK_HOLDERS: &str =
        "from pg_catalog.pg_locks where locktype = 'advisory' and granted and objsubid = 1 \
         and ((classid::bigint << 32) | objid::bigint) = $1::bigint";

    fn lock_holders(a: &mut Connection) -> String {
        let rows = a
            .query(
                &format!("select count(*)::text {LOCK_HOLDERS}"),
                &[Some(&CCSD_RUN_LOCK.to_string())],
            )
            .unwrap();
        rows.rows[0][0].clone().unwrap()
    }

    /// Ends the server session that holds init-host's lock, as a lost connection would, and waits until it is gone.
    fn end_the_lock_session(pg: &TestPg) -> impl FnOnce() + 'static {
        let options = admin(pg);
        move || {
            let mut a = Connection::connect(&options).unwrap();
            let rows = a
                .query(
                    &format!("select pg_terminate_backend(pid)::text {LOCK_HOLDERS}"),
                    &[Some(&CCSD_RUN_LOCK.to_string())],
                )
                .unwrap();
            assert_eq!(rows.rows.len(), 1, "one session holds the lock");
            for _ in 0..300 {
                if lock_holders(&mut a) == "0" {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            panic!("the session still holds the lock");
        }
    }

    /// A run with the CCSD form holds a Postgres lock from before its checks: while another session holds it, the run
    /// is refused with nothing changed, and a run whose own lock session ended stores no keyring.
    #[test]
    fn a_ccsd_run_holds_a_lock_and_stores_no_keyring_without_it() {
        let fx = fx_releasing();
        let p = phrase();
        let mut args = kms_args(&fx, &["--kms-ccsd-path", KMS_PATH]);
        args.extend(a(&["--epoch", "1"]));
        let input = format!("{}\n", p.as_str());
        let mut other = Connection::connect(&admin(&fx.pg)).unwrap();
        other
            .query(
                "select pg_advisory_lock($1::bigint)::text",
                &[Some(&CCSD_RUN_LOCK.to_string())],
            )
            .unwrap();
        let before = vault(&fx.c);
        let e = cli(&args, &input).unwrap_err();
        assert_eq!(e.code, 2, "{}", e.message);
        assert!(
            e.message.contains("another init-host run holds the lock"),
            "{}",
            e.message
        );
        assert!(vault(&fx.c) == before);
        assert_eq!(roles_named(&fx.pg, "app_rw"), "0");
        drop(other);

        let dir = scratch("kms-lock");
        run(&kms_host(&fx, &dir, 1), &p).unwrap();
        let mut a = Connection::connect(&admin(&fx.pg)).unwrap();
        assert_eq!(lock_holders(&mut a), "0", "the run released its lock");
        let first = release_keyring(&fx.c).unwrap();

        before_the_keyring_store(end_the_lock_session(&fx.pg));
        let e = run(&kms_host(&fx, &dir, 2), &p).unwrap_err();
        assert!(matches!(e, InitHostError::KmsStore(_)), "{e}");
        assert!(
            e.to_string().contains("lock is no longer proven held"),
            "{e}"
        );
        assert!(
            release_keyring(&fx.c).unwrap() == first,
            "a keyring was stored"
        );

        run(&kms_host(&fx, &dir, 3), &p).unwrap();
        assert!(parsed(&release_keyring(&fx.c).unwrap().0) == derived(&p, 1..=3));
    }

    /// The records of every epoch up to the run's, and of its phrase, are in CCSD before the keyring is stored, made
    /// in ascending order. A run that finds a higher epoch recorded after its store fails.
    #[test]
    fn the_records_are_made_in_order_before_the_store_and_an_overtaken_run_fails() {
        let fx = fx_releasing();
        let dir = scratch("kms-order");
        let p = phrase();
        run(&kms_host(&fx, &dir, 1), &p).unwrap();
        let first = release_keyring(&fx.c).unwrap();

        // Epoch 3's record cannot be made: CCSD keeps its path for another owner. Records are made in ascending
        // order, so epoch 2's is made, epoch 4's is not, and no keyring is stored.
        let blocked = epoch_marker(KMS_PATH, 3);
        fx.c.rt
            .import_secret(
                me(),
                me() + 1,
                &blocked,
                MARKER_TIER,
                MARKER_PROVIDER,
                Zeroizing::new(b"3".to_vec()),
            )
            .unwrap();
        fx.c.rt.retire_secret(me(), &blocked, 1).unwrap();
        let e = run(&kms_host(&fx, &dir, 4), &p).unwrap_err();
        assert!(matches!(e, InitHostError::KmsStore(_)), "{e}");
        assert!(e.to_string().contains(&blocked), "{e}");
        assert!(!fx.c.entries(&epoch_marker(KMS_PATH, 2)).is_empty());
        assert!(fx.c.entries(&epoch_marker(KMS_PATH, 4)).is_empty());
        assert!(
            release_keyring(&fx.c).unwrap() == first,
            "a keyring was stored"
        );

        // At another path: what CCSD holds right before the store, and a higher epoch recorded just then. The failed
        // run above left the roles on the passwords of epoch 4, so the path starts there.
        const PATH: &str = "/melt/kms/ordered";
        let at = |epoch| InitHost {
            kms_target: Some(PATH.into()),
            ..host(&fx, &dir, epoch)
        };
        let (socket, entropy) = (fx.c.socket.clone(), mnemonic::parse(&p).unwrap());
        let recorded = [
            epoch_marker(PATH, 1),
            epoch_marker(PATH, 4),
            phrase_marker(PATH, &entropy),
        ];
        let next = at(5);
        let seen = std::rc::Rc::new(std::cell::Cell::new(false));
        let ran = seen.clone();
        before_the_keyring_store(move || {
            let held = |path: &str| {
                CcsdClient::connect(&socket, Duration::from_secs(30))
                    .and_then(|mut c| c.vault_holds(path))
                    .unwrap()
            };
            for record in &recorded {
                assert!(held(record), "{record} is not recorded before the store");
            }
            assert!(!held(PATH), "the keyring was stored before its records");
            assert!(make_marker(&next, &epoch_marker(PATH, 5), b"5").unwrap());
            ran.set(true);
        });
        let e = run(&at(4), &p).unwrap_err();
        assert!(seen.get(), "the run never reached its keyring store");
        assert!(matches!(e, InitHostError::KmsStore(_)), "{e}");
        assert!(
            e.to_string()
                .contains("another run recorded an epoch above 4"),
            "{e}"
        );
    }

    /// A fault after the keyring is stored fails a run whose phrase the operator holds. With --generate it is a
    /// warning beside the phrase, which is never hidden: nothing else holds it.
    #[test]
    fn a_fault_after_the_keyring_store_never_hides_a_generated_phrase() {
        let fx = fx_releasing();
        let (socket, away) = (fx.c.socket.clone(), fx.c.socket.with_extension("away"));
        let take_ccsd_away = || {
            let (socket, away) = (socket.clone(), away.clone());
            after_keyring_stored(move || fs::rename(socket, away).unwrap());
        };
        let mut args = kms_args(&fx, &["--kms-ccsd-path", KMS_PATH]);
        args.extend(a(&["--epoch", "1", "--generate"]));
        take_ccsd_away();
        let result = cli(&args, "");
        fs::rename(&away, &socket).unwrap();
        let text = result.unwrap();
        assert!(
            text.contains("WARNING: could not store the master keys"),
            "no warning"
        );
        assert!(
            text.contains("cannot tell whether CCSD holds")
                || text.contains("the keyring is stored, but")
        );
        let shown = text.lines().last().unwrap();
        assert!(parsed(&release_keyring(&fx.c).unwrap().0) == derived(shown, 1..=1));

        let dir = scratch("kms-after-store");
        take_ccsd_away();
        let result = run(&kms_host(&fx, &dir, 2), shown);
        fs::rename(&away, &socket).unwrap();
        let e = result.unwrap_err();
        assert!(matches!(e, InitHostError::KmsStore(_)), "{e}");
        assert!(e.to_string().contains("the keyring is stored, but"), "{e}");
    }

    /// A host moves from the key file to CCSD with its own phrase. CCSD records nothing yet, so a declared role that
    /// holds the password of a higher epoch refuses a lower one, even while another role still matches it.
    #[test]
    fn a_host_moving_from_the_key_file_cannot_give_an_epoch_below_a_roles_password() {
        let fx = fx_releasing();
        let dir = scratch("kms-migration");
        let p = phrase();
        let (first, second) = (dir.join("first"), dir.join("second"));
        run(&host(&fx, &first, 1), &p).unwrap();
        let cfg = InitHost {
            previous_keys: Some(first.join("kms/master.keys")),
            ..host(&fx, &second, 2)
        };
        run(&cfg, &p).unwrap();
        set_password(
            &fx.pg,
            "app_rw",
            &melt_pg::scram_verifier(&password_of(&p, "app_rw", 1)),
        );
        let mut args = kms_args(&fx, &["--kms-ccsd-path", KMS_PATH]);
        args.extend(a(&["--epoch", "1"]));
        assert_refused_untouched(
            &fx,
            "an epoch below a role's password",
            &args,
            &format!("{}\n", p.as_str()),
            "holds the password of epoch 2",
        );
        run(&kms_host(&fx, &dir.join("unused"), 2), &p).unwrap();
        let file = melt_cred::keyfile::read(&second.join("kms/master.keys")).unwrap();
        let file: Vec<(u32, [u8; 32])> = file.iter().map(|(v, k)| (*v, **k)).collect();
        assert!(parsed(&release_keyring(&fx.c).unwrap().0) == file);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A keyring retired by hand is stored again, every version, at a higher epoch. A Postgres server built anew has
    /// no role passwords, so the rotation is refused until the file form with the same phrase at epoch 1 sets them.
    #[test]
    fn a_retired_keyring_and_a_rebuilt_postgres_lose_no_recorded_epoch() {
        let fx = fx_releasing();
        let dir = scratch("kms-retired");
        let p = phrase();
        for epoch in 1..=2 {
            run(&kms_host(&fx, &dir, epoch), &p).unwrap();
        }
        fx.c.rt.retire_secret(me(), KMS_PATH, 2).unwrap();
        let args = |epoch: &str| {
            let mut v = kms_args(&fx, &["--kms-ccsd-path", KMS_PATH]);
            v.extend(a(&["--epoch", epoch]));
            v
        };
        let input = format!("{}\n", p.as_str());
        assert_refused_untouched(&fx, "an old epoch", &args("2"), &input, "it is not higher");
        for (role, _) in DBS {
            Connection::connect(&admin(&fx.pg))
                .unwrap()
                .batch_execute(&format!("alter role {role} password null"))
                .unwrap();
        }
        assert_refused_untouched(
            &fx,
            "a server with no role passwords",
            &args("3"),
            &input,
            "it matches no password a declared role holds",
        );
        run(&host(&fx, &dir.join("file"), 1), &p).unwrap();
        cli(&args("3"), &input).unwrap();
        assert!(parsed(&release_keyring(&fx.c).unwrap().0) == derived(&p, 1..=3));
        let _ = fs::remove_dir_all(&dir);
    }

    /// Epoch 1 recorded with no phrase record, as after a run that stopped between the two: that path is refused, and
    /// another path takes the same phrase.
    #[test]
    fn a_missing_phrase_record_refuses_the_path_and_another_path_takes_the_same_phrase() {
        let fx = fx();
        let dir = scratch("kms-no-phrase-record");
        let p = phrase();
        run(&host(&fx, &dir.join("file"), 1), &p).unwrap();
        assert!(make_marker(&kms_host(&fx, &dir, 1), &epoch_marker(KMS_PATH, 1), b"1").unwrap());
        let before = vault(&fx.c);
        let e = run(&kms_host(&fx, &dir, 2), &p).unwrap_err();
        assert!(matches!(e, InitHostError::KmsTarget(_)), "{e}");
        assert!(
            e.to_string()
                .contains("it is not the phrase init-host recorded"),
            "{e}"
        );
        assert!(vault(&fx.c) == before);
        let cfg = InitHost {
            kms_target: Some("/melt/kms/second".into()),
            ..host(&fx, &dir, 1)
        };
        assert_eq!(
            run(&cfg, &p).unwrap().kms,
            Some(("/melt/kms/second".to_string(), 1))
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A `--generate` run that stopped before it changed anything leaves its record. A later run with a given phrase
    /// that fails after it changed the roles closes the override: its operator has the phrase.
    #[test]
    fn an_older_failed_generate_does_not_open_the_override_after_a_run_with_a_given_phrase() {
        let fx = fx_releasing();
        let p = phrase();
        let dir = scratch("kms-older-generate");
        assert!(make_marker(&kms_host(&fx, &dir, 1), &generate_marker(KMS_PATH), b"1").unwrap());
        let with = |more: &[&str]| {
            let mut v = kms_args(&fx, &["--kms-ccsd-path", KMS_PATH, "--epoch", "1"]);
            v.extend(a(more));
            v
        };
        before_the_keyring_store(end_the_lock_session(&fx.pg));
        let e = cli(&with(&[]), &format!("{}\n", p.as_str())).unwrap_err();
        assert_eq!(e.code, 1, "{}", e.message);
        assert_refused_untouched(
            &fx,
            "the override after a failed run with a given phrase",
            &with(&["--generate", "--recover-failed-generate"]),
            "",
            "records a run with a given phrase",
        );
        let again = kms_args(&fx, &["--kms-ccsd-path", KMS_PATH, "--epoch", "2"]);
        cli(&again, &format!("{}\n", p.as_str())).unwrap();
        assert!(parsed(&release_keyring(&fx.c).unwrap().0) == derived(&p, 1..=2));
    }

    /// A run with a given phrase that stops before it changes any role still leaves its record. A later `--generate`
    /// run on that path is refused before any change, because the override could never recover it there.
    #[test]
    fn a_generate_run_is_refused_after_a_run_with_a_given_phrase_that_changed_nothing() {
        let fx = fx_releasing();
        let p = phrase();
        let input = format!("{}\n", p.as_str());
        let with = |more: &[&str]| {
            let mut v = kms_args(&fx, &["--kms-ccsd-path", KMS_PATH, "--epoch", "1"]);
            v.extend(a(more));
            v
        };
        let sql = |text: &str| {
            let mut a = Connection::connect(&admin(&fx.pg)).unwrap();
            a.batch_execute("set default_transaction_read_only = off")
                .unwrap();
            a.batch_execute(text).unwrap();
        };
        // The server refuses the first change, so the run stops with its record made and no role created.
        sql(&format!(
            "alter role {USER} set default_transaction_read_only = on"
        ));
        let e = cli(&with(&[]), &input).unwrap_err();
        sql(&format!(
            "alter role {USER} reset default_transaction_read_only"
        ));
        assert_eq!(e.code, 2, "{}", e.message);
        assert!(e.message.contains("database setup"), "{}", e.message);
        assert_eq!(roles_named(&fx.pg, "app_rw"), "0");
        assert_refused_untouched(
            &fx,
            "--generate after a run with a given phrase",
            &with(&["--generate"]),
            "",
            "--generate is refused: CCSD records a run with a given phrase",
        );
        cli(&with(&[]), &input).unwrap();
        assert!(parsed(&release_keyring(&fx.c).unwrap().0) == derived(&p, 1..=1));
    }

    /// A rotation needs one declared role that still holds a password the phrase derives, not every one. The server's
    /// own verifier of that password counts. With none left the rotation is refused.
    #[test]
    fn a_ccsd_rotation_works_while_one_declared_role_holds_a_derived_password() {
        let fx = fx();
        let dir = scratch("kms-rotation");
        let p = phrase();
        for epoch in 1..=2 {
            run(&kms_host(&fx, &dir, epoch), &p).unwrap();
        }
        set_password(&fx.pg, "app_rw", "changed-elsewhere");
        let three = run(&kms_host(&fx, &dir, 3), &p).unwrap();
        assert_eq!(three.kms, Some((KMS_PATH.to_string(), 3)));
        // Only app_rw holds a derived password, set in plain text so the server computes the verifier itself.
        set_password(&fx.pg, "app_rw", &password_of(&p, "app_rw", 3));
        set_password(&fx.pg, "analytics_w", "changed-elsewhere");
        set_password(&fx.pg, "audit_w", "changed-elsewhere");
        let four = run(&kms_host(&fx, &dir, 4), &p).unwrap();
        assert_eq!(four.kms, Some((KMS_PATH.to_string(), 4)));
        for (role, _) in DBS {
            set_password(&fx.pg, role, "changed-elsewhere");
        }
        let before = vault(&fx.c);
        let e = run(&kms_host(&fx, &dir, 5), &p).unwrap_err();
        assert!(matches!(e, InitHostError::KmsTarget(_)), "{e}");
        assert!(
            e.to_string()
                .contains("it matches no password a declared role holds"),
            "{e}"
        );
        assert!(vault(&fx.c) == before);
    }

    /// Two runs at once. A run whose epoch, or whose first epoch with another phrase, another run recorded after its
    /// checks stores no keyring. A run that finds a higher epoch recorded after its store fails.
    #[test]
    fn a_run_that_another_run_overtook_fails() {
        let fx = fx();
        let dir = scratch("kms-overtaken");
        let (p, other) = (phrase(), phrase());
        let (mine, theirs) = (
            mnemonic::parse(&p).unwrap(),
            mnemonic::parse(&other).unwrap(),
        );
        record_epochs(&kms_host(&fx, &dir, 2), &mine, KMS_PATH).unwrap();
        for (epoch, entropy, want) in [
            (2, &mine, "another run recorded epoch 2"),
            (
                3,
                &theirs,
                "this phrase is not the one recorded with epoch 1",
            ),
        ] {
            let e = record_epochs(&kms_host(&fx, &dir, epoch), entropy, KMS_PATH).unwrap_err();
            assert!(matches!(e, InitHostError::KmsStore(_)), "{e}");
            assert!(e.to_string().contains(want), "{e}");
        }
        assert!(fx.c.entries(&epoch_marker(KMS_PATH, 3)).is_empty());
        assert!(fx.c.entries(&phrase_marker(KMS_PATH, &theirs)).is_empty());
        let e = refuse_if_overtaken(&kms_host(&fx, &dir, 1), KMS_PATH).unwrap_err();
        assert!(
            e.to_string()
                .contains("another run recorded an epoch above 1"),
            "{e}"
        );
        refuse_if_overtaken(&kms_host(&fx, &dir, 2), KMS_PATH).unwrap();
    }

    /// With the CCSD target the keyring of every version up to the epoch is a static secret of the owner UID, which
    /// that UID has released to it and reads with the key file's parser. No key file is written, and no file the run
    /// could reach holds a key.
    #[test]
    fn the_master_keys_go_to_ccsd_and_no_file_is_written() {
        let fx = fx();
        let dir = scratch("kms-ccsd");
        fs::create_dir_all(&dir).unwrap();
        let out = dir.join("out");
        let p = phrase();
        let report = run(&kms_host(&fx, &out, 3), &p).unwrap();
        allow_keyring_release(&fx.c);
        // Both are read before either is asserted, so a keyring that went to a file shows both faults.
        let released = release_keyring(&fx.c);
        let written = entries_named(&dir, "master.keys");
        assert!(
            released.is_ok() && written.is_empty(),
            "release of {KMS_PATH}: {}; files named master.keys under the scratch directory: {written:?}",
            released.as_ref().map_or_else(|e| e.as_str(), |_| "released")
        );
        let (text, version) = released.unwrap();
        assert_eq!(version, 1);
        let keys = parsed(&text);
        assert_eq!(keys.iter().map(|(v, _)| *v).collect::<Vec<_>>(), [1, 2, 3]);
        let entropy = mnemonic::parse(&p).unwrap();
        for (v, key) in &keys {
            assert!(
                *key == *derive(&entropy, "kms-master", *v),
                "version {v} is not the derived key"
            );
        }
        assert_eq!(report.kms, Some((KMS_PATH.to_string(), 1)));
        assert!(report.files.is_empty(), "{:?}", report.files);
        assert!(!out.exists(), "nothing is made under the output directory");
        assert_eq!(report.stored.len(), 3, "the role passwords are stored too");
        let entries = fx.c.entries(KMS_PATH);
        assert_eq!(entries.len(), 1);
        assert_eq!((entries[0].0, entries[0].1), (me(), 0), "a Tier 0 secret");
        let mut dirs = vec![dir.clone(), fx.c.store.0.clone(), fx.c.sock_dir.0.clone()];
        dirs.extend(fx.served.endpoints.iter().map(|(_, d)| d.0.clone()));
        for (v, key) in &keys {
            for d in &dirs {
                for needle in [hex(key).as_bytes(), &key[..]] {
                    assert_eq!(
                        files_holding(d, needle),
                        Vec::<PathBuf>::new(),
                        "key version {v} is in a file under {d:?}"
                    );
                }
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// `--out`, `--previous-keys` and a relative path are refused by name beside `--kms-ccsd-path`, before any change.
    #[test]
    fn kms_ccsd_path_refuses_out_and_previous_keys_by_name() {
        let fx = fx();
        let dir = scratch("kms-refused");
        let out = dir.join("out").display().to_string();
        let previous = previous_file("kms-refused-prev", &[(1, [9u8; 32])]);
        let prev = previous.display().to_string();
        let input = format!("{}\n", phrase().as_str());
        let out_refused =
            "--out is refused with --kms-ccsd-path: the master keys go to CCSD, never to a file";
        for (label, more, want) in [
            (
                "--out",
                vec!["--kms-ccsd-path", KMS_PATH, "--out", &out],
                out_refused,
            ),
            (
                "--out first",
                vec!["--out", &out, "--kms-ccsd-path", KMS_PATH],
                out_refused,
            ),
            (
                "--previous-keys",
                vec![
                    "--kms-ccsd-path",
                    KMS_PATH,
                    "--previous-keys",
                    &prev,
                    "--epoch",
                    "2",
                ],
                "--previous-keys is refused with --kms-ccsd-path",
            ),
            (
                "a relative path",
                vec!["--kms-ccsd-path", "melt/kms/master-keys", "--epoch", "1"],
                "--kms-ccsd-path must start with /, not melt/kms/master-keys",
            ),
            (
                "no path",
                vec!["--kms-ccsd-path"],
                "--kms-ccsd-path needs a value",
            ),
        ] {
            let e = cli(&kms_args(&fx, &more), &input).unwrap_err();
            assert!(e.message.contains(want), "{label}: {}", e.message);
            assert_eq!(e.code, 2, "{label}");
        }
        assert_nothing_changed(&fx);
        assert!(fx.c.entries("melt/kms/master-keys").is_empty());
        assert!(!dir.exists(), "nothing was written");
        // The same host goes through without the refused argument, so each refusal was that argument's alone.
        cli(
            &kms_args(&fx, &["--kms-ccsd-path", KMS_PATH, "--epoch", "1"]),
            &input,
        )
        .unwrap();
        assert_eq!(roles_named(&fx.pg, "app_rw"), "1");
        assert_eq!(fx.c.entries(KMS_PATH).len(), 1);
        let _ = fs::remove_dir_all(previous.parent().unwrap());
    }

    /// A rotation is the same command one epoch higher: the next version of the path, holding every key version.
    #[test]
    fn a_second_epoch_replaces_the_ccsd_keyring_with_every_version() {
        let fx = fx();
        let dir = scratch("kms-rotate");
        let p = phrase();
        let one = run(&kms_host(&fx, &dir, 1), &p).unwrap();
        assert_eq!(one.kms, Some((KMS_PATH.to_string(), 1)));
        // Above epoch 1 this form needs no previous key file.
        let two = run(&kms_host(&fx, &dir, 2), &p).unwrap();
        assert_eq!(two.kms, Some((KMS_PATH.to_string(), 2)));
        allow_keyring_release(&fx.c);
        let (text, version) = release_keyring(&fx.c).unwrap();
        assert_eq!(version, 2);
        let keys = parsed(&text);
        assert_eq!(keys.iter().map(|(v, _)| *v).collect::<Vec<_>>(), [1, 2]);
        assert!(
            keys == derived(&p, 1..=2),
            "each version is its derived key"
        );
        assert!(!dir.exists(), "nothing was written");
    }

    /// The report names where the keyring went. It has no file line and shows no key.
    #[test]
    fn the_report_names_the_ccsd_keyring_and_no_file_or_key() {
        let fx = fx();
        let p = phrase();
        let text = cli(
            &kms_args(&fx, &["--kms-ccsd-path", KMS_PATH, "--epoch", "2"]),
            &format!("{}\n", p.as_str()),
        )
        .unwrap();
        let uid = me();
        assert_eq!(
            text,
            format!(
                "initialised 3 roles at epoch 2\n\
                 stored in CCSD for UID {uid} as {}:\n\
                 /melt/db/app_rw version 1\n\
                 /melt/db/analytics_w version 1\n\
                 /melt/db/audit_w version 1\n\
                 stored kms master keys at {KMS_PATH} version 1 for UID {uid} (epochs 1 to 2)\n",
                broker().describe()
            )
        );
        for (v, key) in derived(&p, 1..=2) {
            assert!(!text.contains(&hex(&key)), "key version {v} is shown");
        }
        // A new phrase is allowed at epoch 1 on a new host. The report shows it once, and still no key.
        let new_host = self::fx();
        let text = cli(
            &kms_args(
                &new_host,
                &["--kms-ccsd-path", KMS_PATH, "--generate", "--epoch", "1"],
            ),
            "",
        )
        .unwrap();
        let generated = text.lines().last().unwrap();
        assert_eq!(generated.split(' ').count(), 24);
        assert!(
            text.contains(&format!(
                "\nstored kms master keys at {KMS_PATH} version 1 for UID {uid} (epochs 1 to 1)\n"
            )),
            "no keyring line"
        );
        assert!(!text.contains("master.keys\n"), "a file line is shown");
        for (v, key) in derived(generated, 1..=1) {
            assert!(!text.contains(&hex(&key)), "key version {v} is shown");
        }
    }

    /// A secret already at the path, of this UID or another, is refused before any change. A path whose one version
    /// another UID had and an administrator retired holds nothing, so only the store finds the owner: the command exits
    /// 1 naming the flag, the path and CCSD's reason, with no key in the text.
    #[test]
    fn a_refused_ccsd_keyring_store_names_the_path_and_never_a_key() {
        let fx = fx();
        let theirs = me() + 1;
        let p = phrase();
        for (path, owner) in [("/melt/kms/mine", me()), (KMS_PATH, theirs)] {
            CcsdClient::connect(&fx.c.socket, Duration::from_secs(30))
                .unwrap()
                .secret_store(owner, path, b"another secret")
                .unwrap();
            let before = vault(&fx.c);
            let e = cli(
                &kms_args(&fx, &["--kms-ccsd-path", path, "--epoch", "2"]),
                &format!("{}\n", p.as_str()),
            )
            .unwrap_err();
            assert_eq!(
                (e.code, e.message),
                (
                    2,
                    format!("--kms-ccsd-path {path} is refused: CCSD already holds an entry there that init-host did not store")
                )
            );
            assert!(vault(&fx.c) == before, "{path}: CCSD changed");
            assert_eq!(roles_named(&fx.pg, "app_rw"), "0", "{path}");
        }
        fx.c.rt.retire_secret(me(), KMS_PATH, 1).unwrap();
        let e = cli(
            &kms_args(&fx, &["--kms-ccsd-path", KMS_PATH, "--epoch", "2"]),
            &format!("{}\n", p.as_str()),
        )
        .unwrap_err();
        assert_eq!(e.code, 1);
        let text = e.message;
        assert!(
            text.starts_with(&format!(
                "could not store the master keys in CCSD: --kms-ccsd-path {KMS_PATH}: ccsd refused"
            )),
            "{text}"
        );
        assert!(text.contains("OwnerMismatch"), "{text}");
        for (v, key) in derived(&p, 1..=2) {
            assert!(!text.contains(&hex(&key)), "key version {v} is shown");
        }
        assert!(!text.contains(p.as_str()), "the phrase is shown");
        let held = fx.c.entries(KMS_PATH);
        assert_eq!(held.len(), 1, "the other workload's secret is untouched");
        assert_eq!(held[0].0, theirs);
    }

    /// `run` itself refuses what the command line could pass it wrongly: previous keys, which the CCSD form would
    /// drop, and a relative path.
    #[test]
    fn run_itself_refuses_previous_keys_and_a_relative_path_with_the_ccsd_target() {
        let fx = fx();
        let dir = scratch("kms-run-refused");
        let p = phrase();
        let previous = previous_file("kms-run-refused-prev", &[(1, [9u8; 32])]);
        for (cfg, want) in [
            (
                InitHost {
                    previous_keys: Some(previous.clone()),
                    ..kms_host(&fx, &dir, 2)
                },
                "--previous-keys is refused with --kms-ccsd-path",
            ),
            (
                InitHost {
                    kms_target: Some("melt/kms/master-keys".into()),
                    ..kms_host(&fx, &dir, 1)
                },
                "--kms-ccsd-path must start with /",
            ),
        ] {
            let e = run(&cfg, &p).unwrap_err();
            assert!(matches!(e, InitHostError::KmsTarget(_)), "{want}: {e}");
            assert!(e.to_string().contains(want), "{e}");
        }
        assert_nothing_changed(&fx);
        assert!(!dir.exists(), "nothing was written");
        let _ = fs::remove_dir_all(previous.parent().unwrap());
    }

    /// A new phrase holds none of the earlier versions, so it cannot make the keyring of a later epoch.
    #[test]
    fn a_generated_phrase_is_refused_for_a_ccsd_keyring_above_epoch_one() {
        let fx = fx();
        let e = cli(
            &kms_args(
                &fx,
                &["--kms-ccsd-path", KMS_PATH, "--generate", "--epoch", "2"],
            ),
            "",
        )
        .map(|_| "the command went through, with a new phrase")
        .unwrap_err();
        assert!(
            e.message
                .starts_with("--generate is refused with --kms-ccsd-path above epoch 1"),
            "{}",
            e.message
        );
        assert_eq!(e.code, 2);
        assert_nothing_changed(&fx);
    }

    /// The master keys never go to a path that holds database passwords, in either delivery mode.
    #[test]
    fn a_kms_ccsd_path_among_the_database_password_paths_is_refused() {
        let fx = fx();
        let dir = scratch("kms-db-path");
        let p = phrase();
        for path in [
            "/melt/db/app_rw",
            "/melt/db/postgres",
            "/melt/db/kms/master-keys",
            "/melt/db-env/app_rw",
            "/melt/db-env/kms",
        ] {
            for delivery in [broker(), Delivery::EnvLowerSecurity] {
                let mut cfg = InitHost {
                    kms_target: Some(path.into()),
                    ..kms_host(&fx, &dir, 1)
                };
                cfg.ccsd.delivery = delivery;
                let e = run(&cfg, &p).unwrap_err();
                assert!(matches!(e, InitHostError::KmsTarget(_)), "{path}: {e}");
                let text = e.to_string();
                assert!(
                    text.starts_with(&format!("--kms-ccsd-path {path} is refused"))
                        && text.ends_with("hold database passwords"),
                    "{text}"
                );
            }
        }
        let e = cli(
            &kms_args(
                &fx,
                &["--kms-ccsd-path", "/melt/db-env/app_rw", "--epoch", "1"],
            ),
            &format!("{}\n", p.as_str()),
        )
        .unwrap_err();
        assert!(
            e.message.contains("hold database passwords"),
            "{}",
            e.message
        );
        assert_nothing_changed(&fx);
        assert!(!dir.exists(), "nothing was written");
    }

    /// A path CCSD cannot accept is refused by its rule before any change, by `run` and by the command line: a part
    /// with another character, an empty part, too many parts, more than 128 bytes, CCSD's own paths and init-host's
    /// records. The keyring is stored last, so without this a run would change every role's password and only then
    /// fail. A path of 128 bytes and one of 16 parts go through, with their records.
    #[test]
    fn kms_ccsd_path_refuses_what_ccsd_refuses() {
        let fx = fx();
        let dir = scratch("kms-bad-path");
        let p = phrase();
        let of_bytes = |n: usize| format!("/melt/{}", "k".repeat(n - "/melt/".len()));
        let (longest, over) = (of_bytes(128), of_bytes(129));
        let deep = "/k".repeat(17);
        let cannot = |path: &str, why: &str| {
            format!("--kms-ccsd-path {path} is refused: CCSD cannot accept it, because {why}")
        };
        let bad_character = "a part holds a character other than a letter, a digit, _ or -";
        let empty = "it has an empty part";
        let mut cases: Vec<(&str, String)> = [
            ("/melt/kms/master.keys", bad_character),
            ("/melt/kms keys", bad_character),
            ("/melt/kms/*", bad_character),
            ("/", empty),
            ("/melt//kms", empty),
            ("/melt/kms/", empty),
            (
                over.as_str(),
                "it is longer than 128 bytes, so no release rule can name it",
            ),
            (deep.as_str(), "it has more than 16 parts"),
            (
                "/ccsd/signing-keys/kms",
                "the paths under /ccsd/signing-keys/ are CCSD's own signing keys",
            ),
        ]
        .into_iter()
        .map(|(path, why)| (path, cannot(path, why)))
        .collect();
        cases.push((
            "/melt/kms-epoch/mine",
            "--kms-ccsd-path /melt/kms-epoch/mine is refused: the paths under /melt/kms-epoch/ hold init-host's epoch records".into(),
        ));
        for (path, want) in cases {
            let cfg = InitHost {
                kms_target: Some(path.into()),
                ..kms_host(&fx, &dir, 1)
            };
            let e = run(&cfg, &p).unwrap_err();
            assert!(matches!(e, InitHostError::KmsTarget(_)), "{path}: {e}");
            assert_eq!(e.to_string(), want);
            let e = cli(
                &kms_args(&fx, &["--kms-ccsd-path", path, "--epoch", "1"]),
                &format!("{}\n", p.as_str()),
            )
            .unwrap_err();
            assert_eq!((e.code, e.message), (2, want));
            assert!(fx.c.entries(path).is_empty(), "{path} was stored");
        }
        assert_nothing_changed(&fx);
        assert!(!dir.exists(), "nothing was written");
        assert_eq!((longest.len(), over.len()), (128, 129));
        let entropy = mnemonic::parse(&p).unwrap();
        for path in [longest, "/k".repeat(16)] {
            let cfg = InitHost {
                kms_target: Some(path.clone()),
                ..kms_host(&fx, &dir, 2)
            };
            assert_eq!(run(&cfg, &p).unwrap().kms, Some((path.clone(), 1)));
            for record in [
                epoch_marker(&path, 1),
                epoch_marker(&path, 2),
                phrase_marker(&path, &entropy),
            ] {
                assert_eq!(fx.c.entries(&record).len(), 1, "{record}");
            }
        }
    }

    /// The path rules init-host repeats are CCSD's. At each edge a real core stores the path exactly when `stored`
    /// says, and init-host takes it exactly when the core stores it and a release rule can name it.
    #[test]
    fn the_path_rules_match_what_a_real_ccsd_stores_and_refuses_at_each_edge() {
        assert_eq!(CCSD_PATH_PARTS, ccsd_core::policy::MAX_PATH_SEGMENTS);
        assert_eq!(CCSD_RULE_PATH_BYTES, ccsd_core::policy::MAX_STR);
        // No Postgres: only CCSD is asked.
        let c = TestCcsd::start("127.0.0.1:1".parse().unwrap(), &["/melt/db/**"]);
        let connect = || CcsdClient::connect(&c.socket, Duration::from_secs(30)).unwrap();
        connect().vault_init().unwrap();
        let part = |n: usize| "p".repeat(n);
        let parts = |n: usize| "/p".repeat(n);
        for (path, stored) in [
            ("/a".to_string(), true),
            ("/melt/kms/master-keys".into(), true),
            ("/Az09_-/-/_".into(), true),
            (format!("/{}", part(127)), true),
            (format!("/{}", part(128)), true),
            (format!("/melt/{}", part(129)), false),
            (parts(16), true),
            (parts(17), false),
            // The longest path CCSD stores: every part full.
            (format!("/{}", part(128)).repeat(16), true),
            (String::new(), false),
            ("melt/kms".into(), false),
            ("/".into(), false),
            ("//melt".into(), false),
            ("/melt//kms".into(), false),
            ("/melt/kms/".into(), false),
            ("/melt/kms/master.keys".into(), false),
            ("/melt/.".into(), false),
            ("/melt/..".into(), false),
            ("/melt/kms keys".into(), false),
            ("/melt/kms\n".into(), false),
            ("/melt/kms\0".into(), false),
            ("/melt/kms:1".into(), false),
            ("/melt/*".into(), false),
            ("/melt/**".into(), false),
            ("/melt/chave-\u{e9}".into(), false),
            ("/ccsd/signing-keys/kms".into(), false),
            ("/ccsd/signing-keys/".into(), false),
            ("/ccsd/signing-keys".into(), true),
            ("/ccsd/signing-keys-app".into(), true),
        ] {
            match connect().secret_store(me(), &path, b"probe") {
                Ok(_) => assert!(stored, "CCSD stored {path:?}"),
                Err(CcsdError::RuntimeRefused { reason, .. }) => {
                    assert!(!stored, "CCSD refused {path:?}: {reason}");
                    assert!(reason.contains("BadName"), "{path:?}: {reason}");
                }
                Err(e) => panic!("{path:?}: {e}"),
            }
            assert_eq!(
                ccsd_path_fault(&path).is_none(),
                stored && path.len() <= 128,
                "init-host's rule on {path:?}"
            );
        }
        // Why init-host stops at 128 bytes: a release rule that names a path takes no longer one.
        let longest = format!("/{}", part(127));
        let over = format!("/{}", part(128));
        apply(&c, 2, vec![release_rule(&longest)]);
        let refused =
            c.rt.apply_policy(me(), &policy(3, vec![release_rule(&over)]).encode());
        assert!(
            refused.is_err(),
            "a rule named a path of {} bytes",
            over.len()
        );
    }

    /// The existence question init-host asks before any change creates and changes nothing: not for a broker's entry,
    /// a secret of this UID or of another, a path whose one version was retired, or an absent path. A question CCSD
    /// cannot answer is an error, never an absent path.
    #[test]
    fn the_existence_probe_creates_and_changes_nothing() {
        let c = TestCcsd::start("127.0.0.1:1".parse().unwrap(), &["/melt/db/**"]);
        let connect = || CcsdClient::connect(&c.socket, Duration::from_secs(30)).unwrap();
        c.import("/melt/probe/broker", "a-broker-password");
        for (path, owner) in [
            ("/melt/probe/mine", me()),
            ("/melt/probe/theirs", me() + 1),
            ("/melt/probe/retired", me()),
        ] {
            connect().secret_store(owner, path, b"a secret").unwrap();
        }
        c.rt.retire_secret(me(), "/melt/probe/retired", 1).unwrap();
        let before = vault(&c);
        for (path, held) in [
            ("/melt/probe/broker", true),
            ("/melt/probe/mine", true),
            ("/melt/probe/theirs", true),
            ("/melt/probe/retired", false),
            ("/melt/probe/absent", false),
        ] {
            // Asked twice: the first question made nothing the second could find.
            for _ in 0..2 {
                assert_eq!(connect().vault_holds(path).unwrap(), held, "{path}");
            }
        }
        assert!(connect().vault_holds("/melt/probe/bad.path").is_err());
        assert!(vault(&c) == before, "a question changed the vault");
        assert!(c.entries("/melt/probe/absent").is_empty());
        // The same call with material makes the first version, once.
        let path = "/melt/probe/absent";
        let first = connect().vault_import_new(me(), path, 1, "melt-kms-epoch", b"1");
        assert_eq!(first.unwrap(), 1);
        let second = connect().vault_import_new(me(), path, 1, "melt-kms-epoch", b"2");
        assert!(second.unwrap_err().is_already_imported());
        assert_eq!(c.entries(path).len(), 1);
    }

    /// One CCSD secret holds 64 KiB. The highest epoch whose keyring fits goes through CCSD whole, and a higher one
    /// is refused before any change, however high.
    #[test]
    fn an_epoch_whose_keyring_does_not_fit_one_ccsd_secret_is_refused() {
        let fx = fx();
        let dir = scratch("kms-epoch");
        let p = phrase();
        let highest = highest_ccsd_epoch();
        assert_eq!(highest, 950, "the number docs/design/deploy.md states");
        // The first epoch over comes first: nothing builds the list of a huge epoch unless this one is refused.
        for epoch in [highest + 1, 4_000_000_000, u32::MAX] {
            let e = run(&kms_host(&fx, &dir, epoch), &p).unwrap_err();
            assert!(matches!(e, InitHostError::KmsTarget(_)), "{epoch}: {e}");
            let text = e.to_string();
            assert!(
                text.starts_with(&format!("--epoch {epoch} is refused with --kms-ccsd-path"))
                    && text.ends_with(&format!("The highest epoch that fits is {highest}")),
                "{text}"
            );
        }
        assert_nothing_changed(&fx);
        assert!(!dir.exists(), "nothing was written");
        // The limit is the keyring's real length against CCSD's, and CCSD takes the highest epoch whole.
        let report = run(&kms_host(&fx, &dir, highest), &p).unwrap();
        assert_eq!(report.kms, Some((KMS_PATH.to_string(), 1)));
        let entropy = mnemonic::parse(&p).unwrap();
        let over = melt_cred::keyfile::render(&keyring(&entropy, highest + 1));
        assert!(over.len() > MAX_MESSAGE_LEN);
        assert!(
            CcsdClient::connect(&fx.c.socket, Duration::from_secs(30))
                .unwrap()
                .secret_store(me(), KMS_PATH, over.as_bytes())
                .is_err(),
            "CCSD took a keyring one version over"
        );
        allow_keyring_release(&fx.c);
        let (text, version) = release_keyring(&fx.c).unwrap();
        assert_eq!(version, 1);
        assert!(text.len() <= MAX_MESSAGE_LEN);
        assert!(
            parsed(&text) == derived(&p, 1..=highest),
            "every version up to {highest}, each its derived key"
        );
    }
}
