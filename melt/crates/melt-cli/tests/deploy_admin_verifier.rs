//! The Postgres server's own admin password stays in CCSD (feature `melt-postgres-admin-password-via-ccsd`, ccsd ADR
//! 0013, step 10, "The server's own bootstrap"; `docs/design/deploy.md`, "Database passwords").
//!
//! Real parts: the pinned Postgres image (`testpg::IMAGE`) run by `melt deploy` as a process on the unprivileged tier,
//! as an ordinary user; CCSD core behind its real daemon socket and the real CCSD Postgres broker in this test process
//! (`tests/support_ccsd`). CCSD holds the admin password as the broker entry `/melt/db/postgres`. `melt deploy` asks
//! CCSD for a SCRAM-SHA-256 verifier of it and hands only that to the `initdb` job, through the job's environment and
//! a pipe. The server's `pg` health check logs in through the admin role's broker with no password. The password is
//! never in a file the deploy, CCSD or the broker wrote. The test process stands in for an administrator: it imports
//! the admin password into CCSD with the code of the shipped `ccsd-ctl vault import` (`ccsd_core::operator_import`:
//! the same flags, the same one-line read of standard input, the same wire messages; feature
//! `ccsd-ctl-imports-admin-password`), and starts the broker. So an administrator's import is followed by a working
//! verifier release and an admin broker login. One UID plays administrator, broker and deployer, the development
//! host's limit, as in `deploy_db_broker.rs`.
//!
//! The defeat run hands initdb the password in a file again, as the spec did before this feature, and the same scan
//! finds it.

mod support_ccsd;

use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::{testreap, TIER_CAP};
use support_ccsd::{files_holding, me, Dir, KeepAlive, TestCcsd, PROVIDER};

const BIN: &str = "/usr/lib/postgresql/16/bin";
const DATA: &str = "/var/lib/postgresql/data";
const ADMIN_PATH: &str = "/melt/db/postgres";
/// The number in the admin broker's socket name. No TCP port is opened for it.
const SOCKET: u16 = 6561;

/// One host: CCSD holding the admin password, the admin role's broker, and a deploy directory.
struct Host {
    dir: PathBuf,
    ccsd: TestCcsd,
    endpoint: Dir,
    /// Renews the broker's session for as long as the host lives.
    _renew: KeepAlive,
    port: u16,
    password: String,
}

fn runs_dir() -> PathBuf {
    let home = std::env::var_os("HOME").expect("HOME");
    PathBuf::from(home).join("tmp").join("melt-deploy-admin")
}

fn stop_run(dir: &Path) {
    let file = dir.join("deploy.yaml");
    if file.exists() {
        let _ = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
            .args(["deploy", "stop"])
            .arg(&file)
            .env("XDG_CACHE_HOME", dir.join("cache"))
            .env(TIER_CAP, "unprivileged")
            .output();
    }
}

/// `ccsd-ctl --socket SOCKET vault import --path /melt/db/postgres --owner-uid <this UID> --tier 1 --provider
/// melt-pg`, with the password as the one line on standard input, through the code the shipped command runs.
fn admin_import(socket: &Path, password: &str) -> ccsd_core::operator_import::Imported {
    use ccsd_core::operator_import::{import, parse_import_args, read_once};
    let uid = me().to_string();
    let args = parse_import_args(
        [
            "--path",
            ADMIN_PATH,
            "--owner-uid",
            &uid,
            "--tier",
            "1",
            "--provider",
            PROVIDER,
        ]
        .iter()
        .map(|s| s.to_string()),
    )
    .unwrap();
    let stdin = format!("{password}\n");
    let value = read_once(&mut stdin.as_bytes()).unwrap();
    import(socket, &args, value, Duration::from_secs(10))
        .unwrap_or_else(|e| panic!("vault import: {e:?}"))
}

fn free_port() -> u16 {
    TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

impl Host {
    fn new(tag: &str) -> Host {
        let runs = runs_dir();
        fs::create_dir_all(&runs).unwrap();
        testreap::sweep(&runs, stop_run);
        testreap::guard(&runs);
        let dir = runs.join(format!("{}-{tag}", std::process::id()));
        testreap::remove_tree(&dir);
        fs::create_dir_all(dir.join("cache")).unwrap();
        let port = free_port();
        let upstream = format!("127.0.0.1:{port}").parse().unwrap();
        let ccsd = TestCcsd::start_with(upstream, &[ADMIN_PATH], &[ADMIN_PATH]);
        // The administrator puts the admin password in CCSD before the first deploy, as `melt init-host` imports a
        // role's password: a Tier 1 vault entry of the Postgres provider, owned by the UID that deploys.
        let mut raw = [0u8; 32];
        getrandom::fill(&mut raw).unwrap();
        let password = URL_SAFE_NO_PAD.encode(raw);
        let imported = admin_import(&ccsd.socket, &password);
        assert_eq!(imported.version, 1);
        assert!(imported.created_vault);
        // The admin role's broker, under a session bound for it.
        let endpoint = Dir::new("adm");
        let mut incarnation = [0u8; 16];
        getrandom::fill(&mut incarnation).unwrap();
        let session = ccsd.session(ADMIN_PATH, incarnation);
        ccsd.broker(
            &endpoint.0,
            SOCKET,
            (session, incarnation),
            (ADMIN_PATH, "postgres", "postgres"),
        );
        let renew = ccsd.keep_alive(session, incarnation);
        Host {
            dir,
            ccsd,
            endpoint,
            _renew: renew,
            port,
            password,
        }
    }

    /// The `layout:` line: the store that holds the image, so `melt deploy` imports it and never pulls.
    fn layout(&self) -> String {
        let store = melt_runtime::testpg::ensure_image().unwrap_or_else(|e| {
            panic!("the deploy test needs the pinned Postgres image in the melt image store, and could not get it: {e}")
        });
        format!("    layout: {}\n", store.display())
    }

    /// The spec: an `initdb` job given by `initdb` (its lines after the image), and the `postgres` service whose
    /// `pg` health check logs in through the admin role's broker.
    /// The broker in this test process is a debug build, and its SCRAM login upstream can take seconds on a loaded
    /// host, so one probe may take up to 20.
    fn spec(&self, initdb: &str) -> String {
        let image = melt_runtime::testpg::IMAGE;
        let layout = self.layout();
        let port = self.port;
        format!(
            "release: pg\n\
             runtime:\n  root: {root}\n  cgroup: /sys/fs/cgroup/melt\n\
             jobs:\n  - name: initdb\n    image: {image}\n{layout}{initdb}\
             \x20   network: host\n\
             \x20   volumes_of: postgres\n\
             \x20   volumes: {{data: {DATA}}}\n\
             \x20   skip_if_exists: {DATA}/PG_VERSION\n\
             \x20   timeout_secs: 300\n\
             services:\n  - name: postgres\n    image: {image}\n{layout}\
             \x20   entrypoint: [{BIN}/postgres]\n\
             \x20   args: [-D, {DATA}, -c, listen_addresses=127.0.0.1, -p, '{port}', -c, unix_socket_directories=, -c, dynamic_shared_memory_type=mmap, -c, shared_buffers=32MB]\n\
             \x20   network: host\n\
             \x20   volumes: {{data: {DATA}}}\n\
             \x20   limits: {{memory_mb: 1024, pids: 256}}\n\
             \x20   stop_grace_secs: 30\n\
             \x20   health: {{kind: pg, port: {port}, user: postgres, database: postgres, broker: {{endpoint: {ep}, socket: {SOCKET}}}, timeout_ms: 20000, deadline_secs: 120}}\n",
            root = self.dir.join("runtime").display(),
            ep = self.endpoint.0.display(),
        )
    }

    /// The `initdb` job of this feature: CCSD's verifier, from the job's environment, through a pipe. The shell
    /// drops the variable before initdb starts, so initdb and its bootstrap backend see only the pipe.
    fn verifier_initdb(&self) -> String {
        format!(
            "    entrypoint: [/bin/sh, -c]\n\
             \x20   args: ['v=\"$MELT_PG_ADMIN_VERIFIER\"; unset MELT_PG_ADMIN_VERIFIER; printf %s \"$v\" | {BIN}/initdb -D {DATA} -U postgres --auth=scram-sha-256 -E UTF8 --locale=C --pwfile=/dev/stdin --no-sync']\n\
             \x20   scram_verifier: {{ccsd_socket: {sock}, path: {ADMIN_PATH}}}\n",
            sock = self.ccsd.socket.display(),
        )
    }

    fn deploy(&self, spec: &str) -> (i32, String) {
        let file = self.dir.join("deploy.yaml");
        fs::write(&file, spec).unwrap();
        let out = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
            .arg("deploy")
            .arg(&file)
            .env("XDG_CACHE_HOME", self.dir.join("cache"))
            .env(TIER_CAP, "unprivileged")
            .output()
            .unwrap();
        (
            out.status.code().unwrap(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        )
    }

    /// A direct SCRAM-SHA-256 login to the deployed server as `postgres` with `password`, and one query.
    fn direct(&self, password: &str, q: &str) -> Result<String, String> {
        let mut c = Connection::connect(&ConnectOptions {
            host: "127.0.0.1".into(),
            port: self.port,
            user: "postgres".into(),
            password: Redacted::new(password.to_string()),
            database: "postgres".into(),
            timeout: Some(Duration::from_secs(30)),
            statement_timeout: None,
        })
        .map_err(|e| e.to_string())?;
        let rows = c.batch_execute(q).map_err(|e| e.to_string())?;
        Ok(rows
            .rows
            .iter()
            .map(|r| r[0].clone().unwrap_or_default())
            .collect::<Vec<_>>()
            .join("\n"))
    }

    /// A login through the admin role's broker, with no password.
    fn through_broker(&self, q: &str) -> Result<String, String> {
        let mut c = Connection::connect(&ConnectOptions {
            host: self.endpoint.0.display().to_string(),
            port: SOCKET,
            user: "postgres".into(),
            password: Redacted::new(String::new()),
            database: "postgres".into(),
            timeout: Some(Duration::from_secs(30)),
            statement_timeout: None,
        })
        .map_err(|e| e.to_string())?;
        let rows = c.batch_execute(q).map_err(|e| e.to_string())?;
        Ok(rows
            .rows
            .iter()
            .map(|r| r[0].clone().unwrap_or_default())
            .collect::<Vec<_>>()
            .join("\n"))
    }

    /// Every file holding the admin password under the deploy directory (the spec, the runtime root with its
    /// volumes, secrets and records), CCSD's store and the broker's endpoint.
    fn files_with_the_password(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for d in [&self.dir, &self.ccsd.store.0, &self.endpoint.0] {
            out.extend(files_holding(d, self.password.as_bytes()));
        }
        out
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        stop_run(&self.dir);
        // A secrets directory is read-only for its owner, so open each before removing the tree.
        if let Ok(entries) = fs::read_dir(self.dir.join("runtime/secrets")) {
            for e in entries.flatten() {
                let _ = fs::set_permissions(e.path(), fs::Permissions::from_mode(0o700));
            }
        }
        if let Err(e) = testreap::reap(&format!("{}/", self.dir.display())) {
            eprintln!("{e}");
        }
        testreap::remove_tree(&self.dir);
    }
}

/// Criteria 1 and 2: initdb gets only CCSD's verifier and the health check logs in through the admin role's broker,
/// both succeed, and no file holds the admin password: not the spec, not the runtime root, not a secrets directory,
/// not CCSD's store, not the broker's endpoint.
#[test]
fn initdb_and_the_health_check_succeed_through_ccsd_with_no_password_file() {
    let h = Host::new("ok");
    let (code, out) = h.deploy(&h.spec(&h.verifier_initdb()));
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("job initdb: done"), "{out}");
    assert!(out.contains("release pg is running"), "{out}");
    let at = |s: &str| {
        out.find(s)
            .unwrap_or_else(|| panic!("no {s:?} in the run:\n{out}"))
    };
    assert!(at("job initdb: done") < at("postgres: running"), "{out}");
    // The server stored the verifier unchanged as the admin's password: the password CCSD kept logs in directly, so
    // the verifier was computed from it. Nothing but the verifier reached initdb.
    let stored = h
        .direct(
            &h.password,
            "select rolpassword from pg_authid where rolname = 'postgres'",
        )
        .unwrap();
    assert!(stored.starts_with("SCRAM-SHA-256$4096:"), "{stored}");
    assert!(!stored.contains(&h.password));
    assert!(h.direct("wrong", "select 1").is_err());
    // The broker logs in as the admin with no password from this process.
    assert_eq!(h.through_broker("select current_user").unwrap(), "postgres");
    // No password file: none was copied for the job or the service, and no file anywhere holds the password.
    assert!(!h.dir.join("runtime/secrets").exists());
    assert_eq!(h.files_with_the_password(), Vec::<PathBuf>::new());
    assert!(
        !out.contains(&h.password) && !out.contains(&stored),
        "the run's output holds a secret"
    );
    // A redeploy skips initdb, so CCSD is not asked again, and the health check passes again through the broker.
    let (code, out) = h.deploy(
        &h.spec(&h.verifier_initdb())
            .replace("shared_buffers=32MB", "shared_buffers=33MB"),
    );
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("job initdb: skipped"), "{out}");
    assert_eq!(h.files_with_the_password(), Vec::<PathBuf>::new());
}

/// Defeat run: hand initdb the admin password in a file again, as the spec did before this feature. The deploy
/// still works, and the same no-secret scan finds the password, so the scan is not blind.
#[test]
fn defeat_run_writing_the_admin_password_file_again_fails_the_no_secret_scan() {
    let h = Host::new("defeat");
    let file = h.dir.join("pgpass");
    fs::write(&file, &h.password).unwrap();
    let initdb = format!(
        "    entrypoint: [{BIN}/initdb]\n\
         \x20   args: [-D, {DATA}, -U, postgres, --auth=scram-sha-256, -E, UTF8, --locale=C, --pwfile=/run/secrets/pgpass, --no-sync]\n\
         \x20   secrets: {{pgpass: {}}}\n",
        file.display()
    );
    let (code, out) = h.deploy(&h.spec(&initdb));
    assert_eq!(code, 0, "{out}");
    assert_eq!(h.through_broker("select current_user").unwrap(), "postgres");
    let found = h.files_with_the_password();
    assert!(
        found.contains(&file),
        "the scan missed the password file: {found:?}"
    );
    assert!(
        found
            .iter()
            .any(|f| f.starts_with(h.dir.join("runtime/secrets"))),
        "the scan missed the deploy's copy of the password: {found:?}"
    );
}
