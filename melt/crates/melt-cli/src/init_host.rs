//! First-boot setup of a host (blueprint ENV-C-026, C-027, C-028, DEPLOY-D on init). One recovery phrase becomes every
//! secret the app needs. Nothing else is stored, so the phrase is the root of trust and losing it means re-initialising.
//!
//! The phrase is read by this process and used in this process. It is never put in argv or the environment, and no child
//! process is started, so there is nothing to leak it to. The admin credential is used once to create the roles and is
//! never written anywhere. What lands on disk is derived: one password per database role and the KMS master key.
//! Each is 32 bytes from HKDF-SHA256 over the phrase's entropy, bound to a purpose and an epoch. A new epoch rotates
//! everything at once. The phrase, the entropy, and every derived value are wiped when dropped.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hkdf::Hkdf;
use melt_auth::mnemonic::{self, MnemonicError};
use melt_core::Redacted;
use melt_data::init::{default_roles, run as init_run, InitError, InitPlan};
use melt_pg::{ConnectOptions, Connection};
use sha2::Sha256;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

const SALT: &[u8] = b"melt-init-host-v1";

pub struct InitHost {
    pub admin: ConnectOptions,
    /// Where the derived secrets are written. It must not exist yet, or be an empty directory.
    pub out_dir: PathBuf,
    /// Rotation counter, at least 1. A new epoch gives new passwords and a new master key.
    pub epoch: u32,
}

#[derive(Debug)]
pub struct Report {
    pub roles: Vec<String>,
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
    for sub in ["", "db", "kms"] {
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

/// Write every secret file, or none. `fail_at` makes the write of that numbered file fail, for tests of the cleanup.
fn write_files(
    cfg: &InitHost,
    specs: &[melt_data::init::RoleSpec],
    passwords: &[Zeroizing<String>],
    entropy: &[u8; mnemonic::ENTROPY_LEN],
    fail_at: usize,
) -> Result<Vec<PathBuf>, InitHostError> {
    let mut files: Vec<PathBuf> = Vec::new();
    let written = (|| -> Result<(), InitHostError> {
        for (spec, password) in specs.iter().zip(passwords) {
            if files.len() == fail_at {
                return Err(InitHostError::Io("write refused for a test".into()));
            }
            let path = cfg
                .out_dir
                .join("db")
                .join(format!("{}.password", spec.role));
            write_secret(&path, password)?;
            files.push(path);
        }
        if files.len() == fail_at {
            return Err(InitHostError::Io("write refused for a test".into()));
        }
        let key = derive(entropy, "kms-master", cfg.epoch);
        let hex: Zeroizing<String> =
            Zeroizing::new(key.iter().map(|b| format!("{b:02x}")).collect());
        let body = Zeroizing::new(format!(
            "# melt master keys. One per line: <version>:<hex>. Keep this file mode 0600.\n{}:{}\n",
            cfg.epoch,
            hex.as_str()
        ));
        let path = cfg.out_dir.join("kms").join("master.keys");
        write_secret(&path, &body)?;
        files.push(path);
        Ok(())
    })();
    if let Err(e) = written {
        // Leave nothing half-written behind.
        for f in &files {
            let _ = fs::remove_file(f);
        }
        return Err(e);
    }
    Ok(files)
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

/// Create the roles and databases, prove each derived password works, and write the derived secrets.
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

    // Prove every password before anything is written, so a half-set-up host never has files that do not work.
    for (spec, password) in specs.iter().zip(&passwords) {
        Connection::connect(&copy_options(
            &cfg.admin,
            &spec.role,
            password,
            &spec.database,
        ))
        .map_err(|e| InitHostError::Verify(format!("{}: {e}", spec.role)))?;
    }

    prepare_out_dir(&cfg.out_dir)?;
    let files = write_files(cfg, &specs, &passwords, &entropy, usize::MAX)?;
    Ok(Report {
        roles: specs.iter().map(|s| s.role.clone()).collect(),
        files,
        epoch: cfg.epoch,
    })
}

/// The command line: `melt init-host --port N --out DIR [--host H] [--user U] [--database D] [--epoch N] [--generate]`.
/// The phrase and the admin password come from standard input, one per line (only the password with `--generate`),
/// and never from an argument or the environment. Returns what to print. With `--generate` that is the new phrase,
/// shown once, after everything succeeded.
pub fn cli(args: &[String], input: &str) -> Result<String, String> {
    let mut host = "127.0.0.1".to_string();
    let (mut port, mut out, mut generate) = (None::<u16>, None::<String>, false);
    let (mut user, mut database, mut epoch) =
        ("postgres".to_string(), "postgres".to_string(), 1u32);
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
            timeout: Some(std::time::Duration::from_secs(30)),
            statement_timeout: None,
        },
        out_dir: PathBuf::from(out),
        epoch,
    };
    let report = run(&cfg, &phrase).map_err(|e| e.to_string())?;
    let mut text = format!(
        "initialised {} roles at epoch {}\n{}\n",
        report.roles.len(),
        report.epoch,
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
mod tests {
    use super::*;
    use melt_runtime::testpg::{start, TestPg, DATABASE, USER};
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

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

    #[test]
    fn a_phrase_creates_working_roles_and_secret_files_and_nothing_about_the_admin() {
        let pg = start();
        let out = scratch("ok");
        let p = phrase();
        let cfg = InitHost {
            admin: admin(&pg),
            out_dir: out.clone(),
            epoch: 1,
        };
        let report = run(&cfg, &p).unwrap();
        assert_eq!(report.roles, ["app_rw", "analytics_w", "audit_w"]);
        assert_eq!(report.files.len(), 4);
        // Each password works for its own database and no other.
        let dbs = [
            ("app_rw", "superfield_app"),
            ("analytics_w", "superfield_analytics"),
            ("audit_w", "superfield_audit"),
        ];
        for (role, db) in dbs {
            let pw = fs::read_to_string(out.join("db").join(format!("{role}.password"))).unwrap();
            assert!(login(&pg, role, &pw, db).is_ok(), "{role}");
            for (_, other) in dbs.iter().filter(|(_, d)| *d != db) {
                assert!(
                    login(&pg, role, &pw, other).is_err(),
                    "{role} reached {other}"
                );
            }
        }
        // Modes: directories 0700, files 0600.
        for d in [out.clone(), out.join("db"), out.join("kms")] {
            assert_eq!(
                fs::metadata(&d).unwrap().permissions().mode() & 0o777,
                0o700,
                "{d:?}"
            );
        }
        for f in &report.files {
            assert_eq!(
                fs::metadata(f).unwrap().permissions().mode() & 0o777,
                0o600,
                "{f:?}"
            );
        }
        // The key file loads with the KMS loader.
        melt_cred::keyfile::load(&out.join("kms").join("master.keys")).unwrap();
        // The admin credential and the phrase are in no file and not in the report.
        let mut all = String::new();
        for f in &report.files {
            // The key file opens with a comment in plain English, which can hold a word a random phrase also holds.
            for line in fs::read_to_string(f)
                .unwrap()
                .lines()
                .filter(|l| !l.starts_with('#'))
            {
                all.push_str(line);
                all.push('\n');
            }
        }
        if let Some(word) = written_word(&p, &all) {
            panic!("phrase word {word} was written");
        }
        all.push_str(&format!("{report:?}"));
        assert!(
            !all.contains(&pg.password),
            "the admin password was written"
        );
        assert!(!all.contains(p.as_str()), "the phrase was written");
        let _ = fs::remove_dir_all(&out);
    }

    #[test]
    fn running_again_with_the_same_phrase_gives_the_same_secrets_and_a_new_epoch_rotates_them() {
        let pg = start();
        let p = phrase();
        let first = scratch("again1");
        run(
            &InitHost {
                admin: admin(&pg),
                out_dir: first.clone(),
                epoch: 1,
            },
            &p,
        )
        .unwrap();
        let second = scratch("again2");
        run(
            &InitHost {
                admin: admin(&pg),
                out_dir: second.clone(),
                epoch: 1,
            },
            &p,
        )
        .unwrap();
        let read = |d: &Path, f: &str| fs::read_to_string(d.join(f)).unwrap();
        for f in [
            "db/app_rw.password",
            "db/audit_w.password",
            "kms/master.keys",
        ] {
            assert_eq!(read(&first, f), read(&second, f), "{f} is stable");
        }
        // Epoch two rotates the passwords in the database and the files together.
        let third = scratch("again3");
        run(
            &InitHost {
                admin: admin(&pg),
                out_dir: third.clone(),
                epoch: 2,
            },
            &p,
        )
        .unwrap();
        let old = read(&first, "db/app_rw.password");
        let new = read(&third, "db/app_rw.password");
        assert_ne!(old, new);
        assert!(
            login(&pg, "app_rw", &old, "superfield_app").is_err(),
            "the old password no longer works"
        );
        assert!(login(&pg, "app_rw", &new, "superfield_app").is_ok());
        assert_ne!(
            read(&first, "kms/master.keys"),
            read(&third, "kms/master.keys")
        );
        for d in [first, second, third] {
            let _ = fs::remove_dir_all(d);
        }
    }

    #[test]
    fn a_different_phrase_gives_different_secrets() {
        let pg = start();
        let (a, b) = (scratch("phrase-a"), scratch("phrase-b"));
        run(
            &InitHost {
                admin: admin(&pg),
                out_dir: a.clone(),
                epoch: 1,
            },
            &phrase(),
        )
        .unwrap();
        run(
            &InitHost {
                admin: admin(&pg),
                out_dir: b.clone(),
                epoch: 1,
            },
            &phrase(),
        )
        .unwrap();
        assert_ne!(
            fs::read_to_string(a.join("db/app_rw.password")).unwrap(),
            fs::read_to_string(b.join("db/app_rw.password")).unwrap()
        );
        for d in [a, b] {
            let _ = fs::remove_dir_all(d);
        }
    }

    #[test]
    fn bad_input_is_refused_before_the_database_is_touched() {
        let pg = start();
        let good = phrase();
        let out = scratch("bad");
        let cfg = |dir: &Path, epoch| InitHost {
            admin: admin(&pg),
            out_dir: dir.to_path_buf(),
            epoch,
        };
        // A bad phrase and a zero epoch.
        assert!(matches!(
            run(&cfg(&out, 1), "not a phrase"),
            Err(InitHostError::Phrase(_))
        ));
        assert!(matches!(
            run(&cfg(&out, 0), &good),
            Err(InitHostError::Epoch)
        ));
        assert!(!out.exists(), "nothing was created");
        // A non-empty directory is never overwritten.
        fs::create_dir_all(&out).unwrap();
        fs::write(out.join("keep.txt"), "mine").unwrap();
        assert!(
            matches!(run(&cfg(&out, 1), &good), Err(InitHostError::OutDir(m)) if m.contains("not empty"))
        );
        assert_eq!(fs::read_to_string(out.join("keep.txt")).unwrap(), "mine");
        // A symbolic link and a file are refused.
        let link = scratch("link");
        std::os::unix::fs::symlink(&out, &link).unwrap();
        assert!(
            matches!(run(&cfg(&link, 1), &good), Err(InitHostError::OutDir(m)) if m.contains("symbolic"))
        );
        let file = scratch("file");
        fs::write(&file, "x").unwrap();
        assert!(
            matches!(run(&cfg(&file, 1), &good), Err(InitHostError::OutDir(m)) if m.contains("file"))
        );
        // Nothing above created a role.
        let mut a = Connection::connect(&admin(&pg)).unwrap();
        let roles = a
            .query(
                "select count(*)::text from pg_roles where rolname = 'app_rw'",
                &[],
            )
            .unwrap();
        assert_eq!(roles.rows[0][0].as_deref(), Some("0"));
        for p in [out, link, file] {
            let _ = fs::remove_dir_all(&p);
            let _ = fs::remove_file(&p);
        }
    }

    #[test]
    fn an_unreachable_database_writes_no_files() {
        let out = scratch("down");
        let mut opts = ConnectOptions {
            host: "127.0.0.1".into(),
            port: 1,
            user: "postgres".into(),
            password: Redacted::new("x".into()),
            database: "postgres".into(),
            timeout: Some(Duration::from_secs(2)),
            statement_timeout: None,
        };
        opts.port = 1;
        let e = run(
            &InitHost {
                admin: opts,
                out_dir: out.clone(),
                epoch: 1,
            },
            &phrase(),
        )
        .unwrap_err();
        assert!(matches!(e, InitHostError::Init(_)), "{e}");
        assert!(
            !out.exists(),
            "a database failure leaves no output directory"
        );
        let files: Vec<_> = walk(&out);
        assert!(files.is_empty(), "no secret files: {files:?}");
        let _ = fs::remove_dir_all(&out);
    }

    fn walk(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        if let Ok(rd) = fs::read_dir(dir) {
            for e in rd.flatten() {
                if e.path().is_dir() {
                    out.extend(walk(&e.path()));
                } else {
                    out.push(e.path());
                }
            }
        }
        out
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
        for (label, args, stdin, want) in [
            (
                "no port",
                a(&["--out", &out]),
                input.as_str(),
                "--port is required",
            ),
            (
                "no out",
                a(&["--port", "5"]),
                input.as_str(),
                "--out is required",
            ),
            (
                "port zero",
                a(&["--port", "0", "--out", &out]),
                input.as_str(),
                "--port is required",
            ),
            (
                "port text",
                a(&["--port", "x", "--out", &out]),
                input.as_str(),
                "--port must be",
            ),
            (
                "port big",
                a(&["--port", "70000", "--out", &out]),
                input.as_str(),
                "--port must be",
            ),
            (
                "epoch text",
                a(&["--port", "5", "--out", &out, "--epoch", "x"]),
                input.as_str(),
                "--epoch must be",
            ),
            (
                "unknown flag",
                a(&["--port", "5", "--out", &out, "--password", "x"]),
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
                a(&["--port", "5", "--out", &out]),
                "",
                "recovery phrase must be the first line",
            ),
            (
                "no password",
                a(&["--port", "5", "--out", &out]),
                &format!("{}\n", good.as_str()),
                "admin password must be",
            ),
            (
                "empty password",
                a(&["--port", "5", "--out", &out]),
                &format!("{}\n\n", good.as_str()),
                "admin password must be",
            ),
            (
                "generate no password",
                a(&["--port", "5", "--out", &out, "--generate"]),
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
        let out = scratch("cli-ok");
        let args = a(&[
            "--host",
            pg.host,
            "--port",
            &pg.port.to_string(),
            "--out",
            &out.display().to_string(),
            "--generate",
        ]);
        let text = cli(&args, &format!("{}\n", pg.password)).unwrap();
        assert!(text.contains("initialised 3 roles at epoch 1"), "{text}");
        let phrase_line = text.lines().last().unwrap();
        assert_eq!(phrase_line.split(' ').count(), 24, "{text}");
        assert!(!text.contains(&pg.password));
        // The printed phrase reproduces the same secrets, so it is the real root.
        let again = scratch("cli-again");
        let args2 = a(&[
            "--host",
            pg.host,
            "--port",
            &pg.port.to_string(),
            "--out",
            &again.display().to_string(),
        ]);
        let text2 = cli(&args2, &format!("{phrase_line}\n{}\n", pg.password)).unwrap();
        assert!(
            !text2.contains("RECOVERY PHRASE"),
            "an existing phrase is never echoed"
        );
        assert_eq!(
            fs::read_to_string(out.join("db/app_rw.password")).unwrap(),
            fs::read_to_string(again.join("db/app_rw.password")).unwrap()
        );
        // A failed run shows no phrase.
        let bad_out = scratch("cli-fail");
        let bad = a(&[
            "--host",
            pg.host,
            "--port",
            "1",
            "--out",
            &bad_out.display().to_string(),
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
        let f = dir.join("x.password");
        fs::write(&f, "original").unwrap();
        assert!(write_secret(&f, "new").is_err());
        assert_eq!(fs::read_to_string(&f).unwrap(), "original");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failure_while_writing_removes_the_files_already_written() {
        let pg = start();
        let out = scratch("cleanup");
        let cfg = InitHost {
            admin: admin(&pg),
            out_dir: out.clone(),
            epoch: 1,
        };
        prepare_out_dir(&out).unwrap();
        let specs = default_roles();
        let entropy = mnemonic::parse(&phrase()).unwrap();
        let passwords: Vec<_> = specs
            .iter()
            .map(|s| role_password(&entropy, &s.role, 1))
            .collect();
        for fail_at in [0, 1, 2, 3] {
            let e = write_files(&cfg, &specs, &passwords, &entropy, fail_at).unwrap_err();
            assert!(matches!(e, InitHostError::Io(_)), "{e}");
            assert_eq!(
                walk(&out),
                Vec::<PathBuf>::new(),
                "files left after failing at {fail_at}"
            );
        }
        // Positive control: with no failure all four files are written.
        assert_eq!(
            write_files(&cfg, &specs, &passwords, &entropy, usize::MAX)
                .unwrap()
                .len(),
            4
        );
        let _ = fs::remove_dir_all(&out);
    }

    #[test]
    fn a_password_that_does_not_open_its_database_stops_the_run_and_writes_nothing() {
        let pg = start();
        // A role that exists already and may not connect, so the derived password cannot log in.
        let mut a = Connection::connect(&admin(&pg)).unwrap();
        a.batch_execute("create role app_rw login connection limit 0")
            .unwrap();
        let out = scratch("verify");
        let e = run(
            &InitHost {
                admin: admin(&pg),
                out_dir: out.clone(),
                epoch: 1,
            },
            &phrase(),
        )
        .unwrap_err();
        assert!(matches!(e, InitHostError::Verify(_)), "{e}");
        assert!(
            !out.exists(),
            "verification failure leaves no output directory"
        );
        assert_eq!(
            walk(&out),
            Vec::<PathBuf>::new(),
            "no secret files after a failed verification"
        );
        let _ = fs::remove_dir_all(&out);
    }

    #[test]
    fn the_key_file_holds_the_derived_master_key_at_the_epoch_as_its_version() {
        let pg = start();
        let out = scratch("keyfile");
        let p = phrase();
        run(
            &InitHost {
                admin: admin(&pg),
                out_dir: out.clone(),
                epoch: 3,
            },
            &p,
        )
        .unwrap();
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
