//! First-boot setup of a host (blueprint ENV-C-026, C-027, C-028, DEPLOY-D on init). One recovery phrase becomes every
//! secret the app needs. Nothing else is stored, so the phrase is the root of trust and losing it means re-initialising.
//!
//! The phrase is read by this process and used in this process. It is never put in argv or the environment, and no child
//! process is started, so there is nothing to leak it to. Each database role password is 32 bytes from HKDF-SHA256 over
//! the phrase's entropy, bound to a purpose and an epoch. A new epoch rotates everything at once. The phrase, the
//! entropy, and every derived value are wiped when dropped.
//!
//! A database password always comes from a credential manager, and CCSD is Superfield's own (owner decisions of
//! 6 November 2026, `docs/decisions.md`). So every role password, the admin's included, goes to CCSD over its socket and
//! never to a file (`docs/design/deploy.md`, "Database passwords"). By default each is a vault entry the CCSD Postgres
//! broker reads (`VaultImport`, ccsd ADR 0013). With the lower-security opt-in each is a static secret CCSD may set as an
//! environment variable at activation (`SecretStore`, ccsd ADR 0012). What lands on disk is the KMS master key only,
//! which is a key and not a password.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hkdf::Hkdf;
use melt_auth::mnemonic::{self, MnemonicError};
use melt_core::Redacted;
use melt_cred::ccsd::{CcsdClient, CcsdError};
use melt_data::init::{default_roles, run as init_run, InitError, InitPlan};
use melt_pg::{ConnectOptions, Connection};
use sha2::Sha256;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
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

pub struct InitHost {
    pub admin: ConnectOptions,
    /// Where the KMS master key file is written. It must not exist yet, or be an empty directory.
    pub out_dir: PathBuf,
    /// Rotation counter, at least 1. A new epoch gives new passwords and a new master key.
    pub epoch: u32,
    pub ccsd: CcsdTarget,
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
    /// A derived password did not open its own database.
    Verify(String),
    Io(String),
    OutDir(&'static str),
    Epoch,
    /// CCSD did not store a password. Names the path, never the value.
    Ccsd(String),
}

impl std::fmt::Display for InitHostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InitHostError::Phrase(e) => write!(f, "recovery phrase: {e}"),
            InitHostError::Init(e) => write!(f, "database setup: {e}"),
            InitHostError::Verify(m) => {
                write!(f, "a role could not log in with its derived password: {m}")
            }
            InitHostError::Io(m) => write!(f, "could not write secrets: {m}"),
            InitHostError::OutDir(m) => f.write_str(m),
            InitHostError::Epoch => f.write_str("the epoch must be at least 1"),
            InitHostError::Ccsd(m) => write!(f, "could not store a password in CCSD: {m}"),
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

fn write_secret(path: &Path, body: &str) -> Result<(), InitHostError> {
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| InitHostError::Io(e.to_string()))?;
    f.write_all(body.as_bytes())
        .and_then(|_| f.sync_all())
        .map_err(|e| InitHostError::Io(e.to_string()))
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

/// Write the key file. No password is ever a file.
fn write_files(
    cfg: &InitHost,
    entropy: &[u8; mnemonic::ENTROPY_LEN],
) -> Result<Vec<PathBuf>, InitHostError> {
    let key = derive(entropy, "kms-master", cfg.epoch);
    let hex: Zeroizing<String> = Zeroizing::new(key.iter().map(|b| format!("{b:02x}")).collect());
    let body = Zeroizing::new(format!(
        "# melt master keys. One per line: <version>:<hex>. Keep this file mode 0600.\n{}:{}\n",
        cfg.epoch,
        hex.as_str()
    ));
    let path = cfg.out_dir.join("kms").join("master.keys");
    write_secret(&path, &body)?;
    Ok(vec![path])
}

fn copy_options(o: &ConnectOptions, user: &str, password: &str, database: &str) -> ConnectOptions {
    ConnectOptions {
        host: o.host.clone(),
        port: o.port,
        user: user.into(),
        password: Redacted::new(password.into()),
        database: database.into(),
        timeout: o.timeout,
        statement_timeout: o.statement_timeout,
    }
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

/// Create the roles and databases, prove each derived password works, store every password in CCSD, and write the
/// KMS key file.
pub fn run(cfg: &InitHost, phrase: &str) -> Result<Report, InitHostError> {
    if cfg.epoch == 0 {
        return Err(InitHostError::Epoch);
    }
    let entropy = mnemonic::parse(phrase).map_err(InitHostError::Phrase)?;
    check_out_dir(&cfg.out_dir)?;
    let specs = default_roles();
    let passwords: Vec<Zeroizing<String>> = specs
        .iter()
        .map(|s| role_password(&entropy, &s.role, cfg.epoch))
        .collect();
    let plan = InitPlan {
        admin: copy_options(
            &cfg.admin,
            &cfg.admin.user,
            cfg.admin.password.expose(),
            &cfg.admin.database,
        ),
        roles: specs
            .iter()
            .zip(&passwords)
            .map(|(s, p)| (s.clone(), Redacted::new(p.to_string())))
            .collect(),
    };
    init_run(&plan).map_err(InitHostError::Init)?;

    // Prove every password before anything is stored, so a half-set-up host never holds passwords that do not work.
    for (spec, password) in specs.iter().zip(&passwords) {
        Connection::connect(&copy_options(
            &cfg.admin,
            &spec.role,
            password,
            &spec.database,
        ))
        .map_err(|e| InitHostError::Verify(format!("{}: {e}", spec.role)))?;
    }

    // The admin's password goes to CCSD too, so a seed job reaches the database through its own broker.
    let mut to_store: Vec<(String, Zeroizing<String>)> = vec![(
        cfg.admin.user.clone(),
        Zeroizing::new(cfg.admin.password.expose().to_string()),
    )];
    to_store.extend(
        specs
            .iter()
            .zip(&passwords)
            .map(|(s, p)| (s.role.clone(), p.clone())),
    );
    let stored = store_in_ccsd(&cfg.ccsd, &to_store)?;

    prepare_out_dir(&cfg.out_dir)?;
    let files = write_files(cfg, &entropy)?;
    Ok(Report {
        roles: specs.iter().map(|s| s.role.clone()).collect(),
        stored,
        files,
        epoch: cfg.epoch,
    })
}

/// The command line: `melt init-host --port N --out DIR --ccsd-socket PATH --owner-uid UID [--provider NAME]
/// [--ccsd-env-lower-security] [--host H] [--user U] [--database D] [--epoch N] [--generate]`.
/// The phrase and the admin password come from standard input, one per line (only the password with `--generate`),
/// and never from an argument or the environment. Returns what to print. With `--generate` that is the new phrase,
/// shown once, after everything succeeded.
pub fn cli(args: &[String], input: &str) -> Result<String, String> {
    let mut host = "127.0.0.1".to_string();
    let (mut port, mut out, mut generate) = (None::<u16>, None::<String>, false);
    let (mut user, mut database, mut epoch) =
        ("postgres".to_string(), "postgres".to_string(), 1u32);
    let (mut socket, mut owner_uid, mut provider, mut env_opt_in) =
        (None::<String>, None::<u32>, None::<String>, false);
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut value = |name: &str| {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{name} needs a value"))
        };
        match flag.as_str() {
            "--generate" => generate = true,
            "--host" => host = value("--host")?,
            "--user" => user = value("--user")?,
            "--database" => database = value("--database")?,
            "--out" => out = Some(value("--out")?),
            "--ccsd-socket" => socket = Some(value("--ccsd-socket")?),
            "--provider" => provider = Some(value("--provider")?),
            "--ccsd-env-lower-security" => env_opt_in = true,
            "--owner-uid" => {
                owner_uid = Some(
                    value("--owner-uid")?
                        .parse()
                        .map_err(|_| "--owner-uid must be a numeric UID")?,
                )
            }
            "--port" => {
                port = Some(
                    value("--port")?
                        .parse()
                        .map_err(|_| "--port must be a number from 1 to 65535")?,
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
    let port = port.filter(|p| *p > 0).ok_or("--port is required")?;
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
    let mut lines = input.lines();
    let (phrase, generated) = if generate {
        let (p, _) = mnemonic::generate().map_err(|e| e.to_string())?;
        (p, true)
    } else {
        let line = lines
            .next()
            .ok_or("the recovery phrase must be the first line of standard input")?;
        (Zeroizing::new(line.to_string()), false)
    };
    let password = lines
        .next()
        .filter(|l| !l.is_empty())
        .ok_or("the admin password must be on standard input")?;
    let cfg = InitHost {
        admin: ConnectOptions {
            host,
            port,
            user,
            password: Redacted::new(password.to_string()),
            database,
            timeout: Some(Duration::from_secs(30)),
            statement_timeout: None,
        },
        out_dir: PathBuf::from(out),
        epoch,
        ccsd: CcsdTarget {
            socket: PathBuf::from(socket),
            owner_uid,
            delivery,
            timeout: Duration::from_secs(30),
        },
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

    use super::ccsd_support::{files_holding, me, TestCcsd, PROVIDER};

    const DBS: [(&str, &str); 3] = [
        ("app_rw", "superfield_app"),
        ("analytics_w", "superfield_analytics"),
        ("audit_w", "superfield_audit"),
    ];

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

    /// A CCSD whose policy lets this UID reach every role's broker path.
    fn ccsd(pg: &TestPg) -> TestCcsd {
        TestCcsd::start(upstream(pg), &["/melt/db/**"])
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

    fn host(pg: &TestPg, c: &TestCcsd, out: &Path, epoch: u32) -> InitHost {
        InitHost {
            admin: admin(pg),
            out_dir: out.to_path_buf(),
            epoch,
            ccsd: target(c, broker()),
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

    /// Criterion 1: every role password, the admin's included, is a CCSD vault entry for the workload's UID and the
    /// broker's provider, and no file anywhere holds one.
    #[test]
    fn a_phrase_creates_working_roles_and_stores_every_password_in_ccsd_never_in_a_file() {
        let pg = start();
        let c = ccsd(&pg);
        let out = scratch("ok");
        let p = phrase();
        let report = run(&host(&pg, &c, &out, 1), &p).unwrap();
        assert_eq!(report.roles, ["app_rw", "analytics_w", "audit_w"]);
        let paths: Vec<&str> = report.stored.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(
            paths,
            [
                "/melt/db/postgres",
                "/melt/db/app_rw",
                "/melt/db/analytics_w",
                "/melt/db/audit_w"
            ]
        );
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
            assert!(login(&pg, role, &pw, db).is_ok(), "{role}");
            for (_, other) in DBS.iter().filter(|(_, d)| *d != db) {
                assert!(
                    login(&pg, role, &pw, other).is_err(),
                    "{role} reached {other}"
                );
            }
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
        // No password is in any file: not the output, not CCSD's store (it holds ciphertext), not its socket dir.
        let mut every = vec![pg.password.clone()];
        every.extend(DBS.iter().map(|(r, _)| password_of(&p, r, 1).to_string()));
        for pw in &every {
            for dir in [&out, &c.store.0, &c.sock_dir.0] {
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

    /// Defeat run of the file scan above: the same scan finds a password the moment one is written to a file, so
    /// the empty result above is not a blind scan.
    #[test]
    fn defeat_run_a_password_written_to_a_file_is_found_by_the_scan() {
        let out = scratch("defeat-scan");
        fs::create_dir_all(out.join("db")).unwrap();
        let pw = role_password(&[3u8; 32], "app_rw", 1);
        write_secret(&out.join("db").join("app_rw.password"), &pw).unwrap();
        assert_eq!(
            files_holding(&out, pw.as_bytes()),
            [out.join("db").join("app_rw.password")]
        );
        let _ = fs::remove_dir_all(&out);
    }

    /// The lower-security opt-in stores each password as a static secret CCSD may release, at its own paths.
    #[test]
    fn the_lower_security_opt_in_stores_static_secrets_at_their_own_paths() {
        let pg = start();
        let c = ccsd(&pg);
        let out = scratch("env");
        let p = phrase();
        let mut cfg = host(&pg, &c, &out, 1);
        cfg.ccsd.delivery = Delivery::EnvLowerSecurity;
        let report = run(&cfg, &p).unwrap();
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
        let pg = start();
        let c = ccsd(&pg);
        let p = phrase();
        let first = scratch("again1");
        let one = run(&host(&pg, &c, &first, 1), &p).unwrap();
        // The vault exists now. A second run uses it and adds a version.
        let second = scratch("again2");
        let two = run(&host(&pg, &c, &second, 1), &p).unwrap();
        assert_eq!(one.stored[1].0, two.stored[1].0);
        assert_eq!(two.stored[1].1, one.stored[1].1 + 1, "a new version");
        assert_eq!(
            fs::read_to_string(first.join("kms/master.keys")).unwrap(),
            fs::read_to_string(second.join("kms/master.keys")).unwrap(),
            "the key file is stable"
        );
        // Epoch two rotates the passwords in the database and in CCSD together.
        let third = scratch("again3");
        run(&host(&pg, &c, &third, 2), &p).unwrap();
        let (old, new) = (password_of(&p, "app_rw", 1), password_of(&p, "app_rw", 2));
        assert_ne!(old, new);
        assert!(
            login(&pg, "app_rw", &old, "superfield_app").is_err(),
            "the old password no longer works"
        );
        assert!(login(&pg, "app_rw", &new, "superfield_app").is_ok());
        assert_ne!(
            fs::read_to_string(first.join("kms/master.keys")).unwrap(),
            fs::read_to_string(third.join("kms/master.keys")).unwrap()
        );
        for d in [first, second, third] {
            let _ = fs::remove_dir_all(d);
        }
    }

    #[test]
    fn bad_input_is_refused_before_the_database_is_touched() {
        let pg = start();
        let c = ccsd(&pg);
        let good = phrase();
        let out = scratch("bad");
        // A bad phrase and a zero epoch.
        assert!(matches!(
            run(&host(&pg, &c, &out, 1), "not a phrase"),
            Err(InitHostError::Phrase(_))
        ));
        assert!(matches!(
            run(&host(&pg, &c, &out, 0), &good),
            Err(InitHostError::Epoch)
        ));
        assert!(!out.exists(), "nothing was created");
        // A non-empty directory is never overwritten.
        fs::create_dir_all(&out).unwrap();
        fs::write(out.join("keep.txt"), "mine").unwrap();
        assert!(
            matches!(run(&host(&pg, &c, &out, 1), &good), Err(InitHostError::OutDir(m)) if m.contains("not empty"))
        );
        assert_eq!(fs::read_to_string(out.join("keep.txt")).unwrap(), "mine");
        // A symbolic link and a file are refused.
        let link = scratch("link");
        std::os::unix::fs::symlink(&out, &link).unwrap();
        assert!(
            matches!(run(&host(&pg, &c, &link, 1), &good), Err(InitHostError::OutDir(m)) if m.contains("symbolic"))
        );
        let file = scratch("file");
        fs::write(&file, "x").unwrap();
        assert!(
            matches!(run(&host(&pg, &c, &file, 1), &good), Err(InitHostError::OutDir(m)) if m.contains("file"))
        );
        // Nothing above created a role or stored a password.
        let mut a = Connection::connect(&admin(&pg)).unwrap();
        let roles = a
            .query(
                "select count(*)::text from pg_roles where rolname = 'app_rw'",
                &[],
            )
            .unwrap();
        assert_eq!(roles.rows[0][0].as_deref(), Some("0"));
        assert!(c.entries("/melt/db/app_rw").is_empty());
        for p in [out, link, file] {
            let _ = fs::remove_dir_all(&p);
            let _ = fs::remove_file(&p);
        }
    }

    #[test]
    fn an_unreachable_database_stores_nothing_and_writes_no_files() {
        let pg = start();
        let c = ccsd(&pg);
        let out = scratch("down");
        let mut cfg = host(&pg, &c, &out, 1);
        cfg.admin.port = 1;
        cfg.admin.timeout = Some(Duration::from_secs(2));
        let e = run(&cfg, &phrase()).unwrap_err();
        assert!(matches!(e, InitHostError::Init(_)), "{e}");
        assert!(
            !out.exists(),
            "a database failure leaves no output directory"
        );
        assert!(c.entries("/melt/db/postgres").is_empty());
    }

    /// A CCSD that is not there, or that refuses this UID as administrator, stores nothing and writes no file.
    #[test]
    fn an_unreachable_or_refusing_ccsd_writes_no_files_and_names_the_path_never_the_password() {
        let pg = start();
        let c = ccsd(&pg);
        let p = phrase();
        let out = scratch("noccsd");
        let mut cfg = host(&pg, &c, &out, 1);
        cfg.ccsd.socket = c.sock_dir.0.join("absent.sock");
        let e = run(&cfg, &p).unwrap_err();
        assert!(matches!(e, InitHostError::Ccsd(_)), "{e}");
        assert!(e.to_string().contains("absent.sock"), "{e}");
        assert!(!out.exists(), "no output directory");
        // A provider CCSD refuses (the reserved static-release identity) fails on the first store, by path.
        let mut cfg = host(&pg, &c, &out, 1);
        cfg.ccsd.delivery = Delivery::Broker {
            provider: "ccsd-static-release".into(),
        };
        let e = run(&cfg, &p).unwrap_err().to_string();
        assert!(e.contains("/melt/db/postgres"), "{e}");
        assert!(!e.contains(&pg.password), "{e}");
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
        let input = format!("{}\nadminpw\n", good.as_str());
        let base = [
            "--ccsd-socket",
            "/run/ccsd/core.sock",
            "--owner-uid",
            "4242",
        ];
        let with = |more: &[&str]| -> Vec<String> {
            let mut v = a(&base);
            v.extend(a(more));
            v
        };
        for (label, args, stdin, want) in [
            (
                "no port",
                with(&["--out", &out]),
                input.as_str(),
                "--port is required",
            ),
            (
                "no out",
                with(&["--port", "5"]),
                input.as_str(),
                "--out is required",
            ),
            (
                "no ccsd",
                a(&["--port", "5", "--out", &out, "--owner-uid", "4242"]),
                input.as_str(),
                "--ccsd-socket is required",
            ),
            (
                "relative ccsd",
                a(&[
                    "--port",
                    "5",
                    "--out",
                    &out,
                    "--owner-uid",
                    "4242",
                    "--ccsd-socket",
                    "c.sock",
                ]),
                input.as_str(),
                "--ccsd-socket must be an absolute path",
            ),
            (
                "no owner",
                a(&["--port", "5", "--out", &out, "--ccsd-socket", "/run/c.sock"]),
                input.as_str(),
                "--owner-uid is required",
            ),
            (
                "root owner",
                a(&[
                    "--port",
                    "5",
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
                with(&["--port", "5", "--out", &out, "--owner-uid", "app"]),
                input.as_str(),
                "--owner-uid must be a numeric UID",
            ),
            (
                "provider with env",
                with(&[
                    "--port",
                    "5",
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
                "port zero",
                with(&["--port", "0", "--out", &out]),
                input.as_str(),
                "--port is required",
            ),
            (
                "port text",
                with(&["--port", "x", "--out", &out]),
                input.as_str(),
                "--port must be",
            ),
            (
                "port big",
                with(&["--port", "70000", "--out", &out]),
                input.as_str(),
                "--port must be",
            ),
            (
                "epoch text",
                with(&["--port", "5", "--out", &out, "--epoch", "x"]),
                input.as_str(),
                "--epoch must be",
            ),
            (
                "unknown flag",
                with(&["--port", "5", "--out", &out, "--password", "x"]),
                input.as_str(),
                "unknown option --password",
            ),
            (
                "flag without value",
                a(&["--port"]),
                input.as_str(),
                "--port needs a value",
            ),
            (
                "no stdin",
                with(&["--port", "5", "--out", &out]),
                "",
                "recovery phrase must be the first line",
            ),
            (
                "no password",
                with(&["--port", "5", "--out", &out]),
                &format!("{}\n", good.as_str()),
                "admin password must be",
            ),
            (
                "empty password",
                with(&["--port", "5", "--out", &out]),
                &format!("{}\n\n", good.as_str()),
                "admin password must be",
            ),
            (
                "generate no password",
                with(&["--port", "5", "--out", &out, "--generate"]),
                "",
                "admin password must be",
            ),
        ] {
            let e = cli(&args, stdin).unwrap_err();
            assert!(e.contains(want), "{label}: {e}");
        }
        assert!(!tmp.exists(), "nothing was created");
    }

    #[test]
    fn the_command_line_initialises_and_shows_a_generated_phrase_once_only_on_success() {
        let pg = start();
        let c = ccsd(&pg);
        let out = scratch("cli-ok");
        let socket = c.socket.display().to_string();
        let uid = me().to_string();
        let args = a(&[
            "--host",
            pg.host,
            "--port",
            &pg.port.to_string(),
            "--out",
            &out.display().to_string(),
            "--ccsd-socket",
            &socket,
            "--owner-uid",
            &uid,
            "--generate",
        ]);
        let text = cli(&args, &format!("{}\n", pg.password)).unwrap();
        assert!(text.contains("initialised 3 roles at epoch 1"), "{text}");
        assert!(text.contains("/melt/db/app_rw version 1"), "{text}");
        assert!(text.contains("ccsd-broker"), "{text}");
        let phrase_line = text.lines().last().unwrap();
        assert_eq!(phrase_line.split(' ').count(), 24, "{text}");
        assert!(!text.contains(&pg.password));
        assert!(!text.contains(password_of(phrase_line, "app_rw", 1).as_str()));
        // The printed phrase reproduces the same passwords, so it is the real root: the role still logs in with it.
        assert!(login(
            &pg,
            "app_rw",
            &password_of(phrase_line, "app_rw", 1),
            "superfield_app"
        )
        .is_ok());
        let again = scratch("cli-again");
        let args2 = a(&[
            "--host",
            pg.host,
            "--port",
            &pg.port.to_string(),
            "--out",
            &again.display().to_string(),
            "--ccsd-socket",
            &socket,
            "--owner-uid",
            &uid,
            "--ccsd-env-lower-security",
        ]);
        let text2 = cli(&args2, &format!("{phrase_line}\n{}\n", pg.password)).unwrap();
        assert!(
            !text2.contains("RECOVERY PHRASE"),
            "an existing phrase is never echoed"
        );
        assert!(text2.contains("ccsd-env-lower-security"), "{text2}");
        assert!(text2.contains("Lower security"), "{text2}");
        assert!(text2.contains("/melt/db-env/app_rw version 1"), "{text2}");
        // A failed run shows no phrase.
        let bad_out = scratch("cli-fail");
        let bad = a(&[
            "--host",
            pg.host,
            "--port",
            "1",
            "--out",
            &bad_out.display().to_string(),
            "--ccsd-socket",
            &socket,
            "--owner-uid",
            &uid,
            "--generate",
        ]);
        let e = cli(&bad, "pw\n").unwrap_err();
        assert!(!e.contains("RECOVERY PHRASE"), "{e}");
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
        assert!(write_secret(&f, "new").is_err());
        assert_eq!(fs::read_to_string(&f).unwrap(), "original");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_password_that_does_not_open_its_database_stops_the_run_and_stores_nothing() {
        let pg = start();
        let c = ccsd(&pg);
        // A role that exists already and may not connect, so the derived password cannot log in.
        let mut a = Connection::connect(&admin(&pg)).unwrap();
        a.batch_execute("create role app_rw login connection limit 0")
            .unwrap();
        let out = scratch("verify");
        let e = run(&host(&pg, &c, &out, 1), &phrase()).unwrap_err();
        assert!(matches!(e, InitHostError::Verify(_)), "{e}");
        assert!(
            !out.exists(),
            "verification failure leaves no output directory"
        );
        assert!(
            c.entries("/melt/db/app_rw").is_empty() && c.entries("/melt/db/postgres").is_empty(),
            "nothing was stored in CCSD"
        );
        let _ = fs::remove_dir_all(&out);
    }

    #[test]
    fn the_key_file_holds_the_derived_master_key_at_the_epoch_as_its_version() {
        let pg = start();
        let c = ccsd(&pg);
        let out = scratch("keyfile");
        let p = phrase();
        run(&host(&pg, &c, &out, 3), &p).unwrap();
        let text = fs::read_to_string(out.join("kms/master.keys")).unwrap();
        let keys = melt_cred::keyfile::parse(&text).unwrap();
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].0, 3, "the version is the epoch");
        let entropy = mnemonic::parse(&p).unwrap();
        assert_eq!(
            keys[0].1,
            *derive(&entropy, "kms-master", 3),
            "and the key is the derived one"
        );
        assert_ne!(keys[0].1, *derive(&entropy, "db-role:app_rw", 3));
        let _ = fs::remove_dir_all(&out);
    }
}
