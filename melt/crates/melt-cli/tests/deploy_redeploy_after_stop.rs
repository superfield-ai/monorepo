//! A second full `melt deploy` after `melt deploy stop`, of a spec that holds the database and declares
//! `pg_rotation:` (feature `melt-deploy-after-stop-starts-database-before-rotation`, `docs/design/deploy.md`,
//! "Redeploy after stop").
//!
//! REAL: the pinned Postgres image as a workload of the spec on melt-runtime's unprivileged tier, the shipped `ccsd`,
//! `ccsd-pg-broker` and `ccsd-ctl` binaries as processes, and `melt deploy` and `melt deploy stop` as processes. The
//! stop ends the database, so the next deploy finds the administrator's broker with nothing behind it.
//!
//! NOT PROVEN (evidence tier: advisory): one host UID is CCSD administrator, broker, workload, deployer and test.
//! `initdb` takes the password from a file here. The native provider shares the refusing code and is not run.
//!
//! Defeat run: with the refusal removed from `admin_connection`, the second full deploy fails with
//! `ccsd broker: upstream unreachable` and the test fails on it.

#[path = "../../melt-runtime/tests/support/mod.rs"]
mod support;
mod support_ccsd;
mod support_ccsd_proc;

use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};

use melt_runtime::{testreap, Digest, TIER_CAP};
use support::*;
use support_ccsd::{me, Dir};
use support_ccsd_proc::{
    ccsd_args, ccsd_bin, ctl_cmd, hex, start_ccsd, text, unhex16, Proc, SealService,
};

const ADMIN_PATH: &str = "/melt/db/postgres";
const PASSWORD: &str = "redeploy-test-password";
const PROV: &str = "melt-pg";
const SCOPE: &str = "connect";
/// The number in each broker's socket name. No TCP port is opened for it.
const SOCKET: u16 = 6581;
const BIN: &str = "/usr/lib/postgresql/16/bin";
const DATA: &str = "/var/lib/postgresql/data";

fn runs_dir() -> PathBuf {
    PathBuf::from(
        &*std::env::current_exe()
            .unwrap()
            .ancestors()
            .nth(3)
            .unwrap()
            .join("tmp")
            .to_str()
            .unwrap()
            .to_owned()
            .leak(),
    )
    .join("melt-deploy-redeploy")
}

fn melt(dir: &Path, args: &[&str], spec: &str) -> (i32, String) {
    let out = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
        .arg("deploy")
        .args(args)
        .arg(dir.join("src").join(spec))
        .env("XDG_CACHE_HOME", dir.join("cache"))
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

fn stop_run(dir: &Path) {
    if dir.join("src/full.yaml").exists() {
        let _ = melt(dir, &["stop"], "full.yaml");
    }
}

/// One host: CCSD holding the Postgres administrator's password, and a deploy directory. No Postgres runs until
/// `melt deploy` starts the spec's own.
struct Host {
    /// `Drop` stops the deploy before any field goes, so CCSD still answers then.
    dir: PathBuf,
    port: u16,
    sock_dir: Dir,
    _store: Dir,
    app_ep: Dir,
    adm_ep: Dir,
    _ccsd: Proc,
    /// The seal service that holds the store's KEK.
    _seal: SealService,
    adm_broker: Option<Proc>,
}

impl Host {
    fn new() -> Host {
        let runs = runs_dir();
        fs::create_dir_all(&runs).unwrap();
        testreap::sweep(&runs, stop_run);
        testreap::guard(&runs);
        // `<pid>-<tag>`, the name `testreap` sweeps and its watchdog matches.
        let dir = runs.join(format!("{}-redeploy", std::process::id()));
        testreap::remove_tree(&dir);
        for d in ["cache", "layout", "src"] {
            fs::create_dir_all(dir.join(d)).unwrap();
        }
        fs::write(dir.join("pgpass"), PASSWORD).unwrap();
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let (sock_dir, store, app_ep, adm_ep) = (
            Dir::new("sock"),
            Dir::new("store"),
            Dir::new("app"),
            Dir::new("adm"),
        );
        let sock = sock_dir.0.join("core.sock");
        let s = sock.to_str().unwrap();
        // No software seal is left: the store's KEK lives in a seal service (feature `ccsd-software-seal-retired`).
        let seal = SealService::start(&store.0);
        let mut first = start_ccsd(
            &sock,
            &ccsd_args(
                &store.0,
                &seal,
                &["--create-store".into(), "--admin".into(), me().to_string()],
            ),
        );
        let log = first.log();
        let created = log
            .lines()
            .find(|l| l.contains("created store"))
            .unwrap_or_else(|| panic!("no created store line: {log}"));
        let store_id = unhex16(created.rsplit(' ').next().unwrap());
        let policy = format!(
            r#"{{"store_id":"{}","policy_epoch":1,"roster_epoch":1,"rules":[{{"id":"rot","kind":"allow","actions":["rotate"],"uids":[{u}],"paths":["/melt/db/app_rw"],"tiers":[1]}},{{"id":"db","kind":"allow","actions":["authorize"],"uids":[{u}],"paths":["/melt/**"],"tiers":[1],"max_local_lifetime_secs":60,"scopes":["{SCOPE}"],"destinations":["127.0.0.1:{port}"],"delivery_modes":["ccsd-proxy"]}}]}}"#,
            hex(&store_id),
            u = me()
        );
        let pf = store.0.join("policy.json");
        fs::write(&pf, policy).unwrap();
        let applied = ctl_cmd(
            &["--socket", s, "policy", "apply", pf.to_str().unwrap()],
            b"",
        );
        assert!(applied.status.success(), "{:?}", text(&applied));
        let imported = ctl_cmd(
            &[
                "--socket",
                s,
                "vault",
                "import",
                "--path",
                ADMIN_PATH,
                "--owner-uid",
                &me().to_string(),
                "--tier",
                "1",
                "--provider",
                PROV,
            ],
            format!("{PASSWORD}\n").as_bytes(),
        );
        assert!(imported.status.success(), "{:?}", text(&imported));
        first.stop();
        let extra = [
            "--store-id".to_string(),
            hex(&store_id),
            "--admin".to_string(),
            me().to_string(),
            "--pg-broker".to_string(),
            format!("{}={PROV}", me()),
            "--rotation-provider".to_string(),
            PROV.to_string(),
        ];
        let ccsd = start_ccsd(&sock, &ccsd_args(&store.0, &seal, &extra));
        Host {
            dir,
            port,
            sock_dir,
            _store: store,
            app_ep,
            adm_ep,
            _ccsd: ccsd,
            _seal: seal,
            adm_broker: None,
        }
    }

    fn socket(&self) -> PathBuf {
        self.sock_dir.0.join("core.sock")
    }

    /// What the operator does before a deploy that provisions: a new session, at most 60 seconds long, and the
    /// Postgres administrator's broker under it. It starts whether or not Postgres runs.
    fn rebind_admin_broker(&mut self) {
        self.adm_broker = None;
        let _ = fs::remove_file(self.adm_ep.0.join(format!(".s.PGSQL.{SOCKET}")));
        let sock = self.socket();
        let destination = format!("127.0.0.1:{}", self.port);
        let digest = format!("sha256:{}", hex(&[7u8; 32]));
        let o = ctl_cmd(
            &[
                "--socket",
                sock.to_str().unwrap(),
                "session",
                "bind",
                "--workload",
                "pg-admin",
                "--uid",
                &me().to_string(),
                "--path",
                ADMIN_PATH,
                "--destination",
                &destination,
                "--digest",
                &digest,
                "--scope",
                SCOPE,
                "--lifetime-secs",
                "60",
            ],
            b"",
        );
        let (out, err) = text(&o);
        assert!(o.status.success(), "session bind: {out}{err}");
        let words: Vec<&str> = out.split_whitespace().collect();
        let [_, session, _, incarnation] = words.as_slice() else {
            panic!("unexpected bind output {out:?}")
        };
        let mut cmd = Command::new(ccsd_bin("ccsd-pg-broker"));
        cmd.arg("--core-socket")
            .arg(&sock)
            .args(["--broker-uid", &me().to_string()])
            .args(["--session-id", session])
            .args(["--incarnation-id", incarnation])
            .arg("--socket-dir")
            .arg(&self.adm_ep.0)
            .args(["--socket-number", &SOCKET.to_string()])
            .args(["--upstream", &destination])
            .args(["--path", ADMIN_PATH, "--database", "postgres"])
            .args(["--role", "postgres", "--scope", SCOPE]);
        self.adm_broker = Some(Proc::spawn(cmd, "listening on"));
    }

    /// A new admin broker session, once Postgres takes a login through it. The database service's TCP health check
    /// passes as soon as the port listens, and Postgres still refuses logins while it starts, which the broker
    /// answers as `upstream authentication failed`. The session lasts 60 seconds, so a long wait binds a new one.
    fn admin_broker_with_a_ready_database(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(240);
        loop {
            self.rebind_admin_broker();
            let bound = Instant::now();
            while bound.elapsed() < Duration::from_secs(15) {
                let login = Connection::connect(&ConnectOptions {
                    host: self.adm_ep.0.display().to_string(),
                    port: SOCKET,
                    user: "postgres".into(),
                    password: Redacted::new(String::new()),
                    database: "postgres".into(),
                    timeout: Some(Duration::from_secs(10)),
                    statement_timeout: None,
                });
                match login {
                    Ok(_) => {
                        // The deploy gets a session with its whole life ahead of it.
                        self.rebind_admin_broker();
                        return;
                    }
                    Err(e) => {
                        eprintln!("waiting for Postgres to take a login: {e}");
                        assert!(
                            Instant::now() < deadline,
                            "Postgres never took a login through the administrator's broker: {e}"
                        );
                    }
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        }
    }

    /// Writes `database.yaml`, the database-alone spec (the `initdb` job and the `postgres` service), and
    /// `full.yaml`: the same two, a job that logs in as the rotated role and a service behind it, and `pg_rotation:`.
    fn write_specs(&self) {
        let image = melt_runtime::testpg::IMAGE;
        let store = melt_runtime::testpg::ensure_image().unwrap_or_else(|e| {
            panic!("this test needs the pinned Postgres image in the melt image store: {e}")
        });
        let pg_layout = format!("    layout: {}\n", store.display());
        let layout = self.dir.join("layout");
        let hello: Digest = write_image(&layout, &hello_image("v1")).digest;
        let web = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let port = self.port;
        let head = format!(
            "runtime:\n  root: {root}\n  cgroup: /sys/fs/cgroup/melt-deploy-test\n",
            root = self.dir.join("runtime").display(),
        );
        let initdb = format!(
            "  - name: initdb\n    image: {image}\n{pg_layout}\
             \x20   entrypoint: [{BIN}/initdb]\n\
             \x20   args: [-D, {DATA}, -U, postgres, --auth=scram-sha-256, -E, UTF8, --locale=C, --pwfile=/run/secrets/pgpass, --no-sync]\n\
             \x20   network: host\n\
             \x20   volumes_of: postgres\n\
             \x20   volumes: {{data: {DATA}}}\n\
             \x20   skip_if_exists: {DATA}/PG_VERSION\n\
             \x20   secrets: {{pgpass: {pass}}}\n\
             \x20   timeout_secs: 300\n",
            pass = self.dir.join("pgpass").display(),
        );
        let postgres = format!(
            "  - name: postgres\n    image: {image}\n{pg_layout}\
             \x20   entrypoint: [{BIN}/postgres]\n\
             \x20   args: [-D, {DATA}, -c, listen_addresses=127.0.0.1, -p, '{port}', -c, unix_socket_directories=, -c, dynamic_shared_memory_type=mmap, -c, shared_buffers=32MB]\n\
             \x20   network: host\n\
             \x20   volumes: {{data: {DATA}}}\n\
             \x20   limits: {{memory_mb: 1024, pids: 256}}\n\
             \x20   stop_grace_secs: 30\n\
             \x20   health: {{kind: tcp, port: {port}, deadline_secs: 120}}\n"
        );
        fs::write(
            self.dir.join("src/database.yaml"),
            format!("release: db\n{head}jobs:\n{initdb}services:\n{postgres}"),
        )
        .unwrap();
        let login = format!(
            "  - name: login\n    image: {image}\n{pg_layout}\
             \x20   entrypoint: [/bin/sh, -c]\n\
             \x20   args: ['until {BIN}/psql -X \"host=$MELT_DB_HOST port=$MELT_DB_PORT user=$MELT_DB_USER dbname=$MELT_DB_NAME\" -c \"select 1\"; do sleep 0.2; done']\n\
             \x20   after: postgres\n\
             \x20   database: {{role: app_rw, name: postgres, endpoint: {app}, socket: {SOCKET}}}\n\
             \x20   timeout_secs: 120\n",
            app = self.app_ep.0.display(),
        );
        let hello_service = format!(
            "  - name: web\n    image: hello@{hello}\n    layout: {layout}\n    after: login\n    env: {{PORT: '{web}'}}\n    health: {{kind: http, port: {web}, path: /healthz, deadline_secs: 30}}\n",
            layout = layout.display(),
        );
        let rotation = format!(
            "pg_rotation:\n  - role: app_rw\n    database: postgres\n    broker: {{endpoint: {app}, socket: {SOCKET}}}\n    admin: {{role: postgres, endpoint: {adm}, socket: {SOCKET}}}\n    ccsd_socket: {sock}\n    upstream: '127.0.0.1:{port}'\n    broker_bin: {bin}\n",
            app = self.app_ep.0.display(),
            adm = self.adm_ep.0.display(),
            sock = self.socket().display(),
            bin = ccsd_bin("ccsd-pg-broker").display(),
        );
        fs::write(
            self.dir.join("src/full.yaml"),
            format!(
                "release: full\n{head}jobs:\n{login}{initdb}services:\n{postgres}{hello_service}{rotation}"
            ),
        )
        .unwrap();
    }

    fn deploy(&self, spec: &str) -> (i32, String) {
        melt(&self.dir, &[], spec)
    }

    fn deploy_ok(&self, spec: &str) -> String {
        let (code, out) = self.deploy(spec);
        assert_eq!(code, 0, "melt deploy {spec}:\n{out}");
        out
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        stop_run(&self.dir);
        if let Err(e) = testreap::reap(&format!("{}/", self.dir.display())) {
            eprintln!("{e}");
        }
        testreap::remove_tree(&self.dir);
    }
}

#[test]
fn a_full_redeploy_after_stop_names_the_database_alone_step_and_that_order_succeeds() {
    let mut h = Host::new();
    h.write_specs();

    // The order for a new host: the database alone, then the full spec.
    h.deploy_ok("database.yaml");
    h.admin_broker_with_a_ready_database();
    let first = h.deploy_ok("full.yaml");
    assert!(first.contains("pg_rotation app_rw: provisioned"), "{first}");

    let (code, stopped) = melt(&h.dir, &["stop"], "full.yaml");
    assert_eq!(code, 0, "{stopped}");

    // The second full deploy, the admin broker bound anew so that only the stopped database is in its way.
    h.rebind_admin_broker();
    let (code, out) = h.deploy("full.yaml");
    assert!(
        !out.contains("upstream unreachable"),
        "the redeploy ends in the broker's own answer:\n{out}"
    );
    // The legacy launcher cannot start the database first, so it refuses, and it starts nothing.
    assert_ne!(code, 0, "the database was still running after stop:\n{out}");
    for want in [
        "pg_rotation app_rw:",
        "cannot reach its Postgres",
        "database-alone",
        "Redeploy after stop",
    ] {
        assert!(out.contains(want), "no {want:?} in:\n{out}");
    }
    assert!(!out.contains("postgres: running"), "{out}");

    // The order the section documents.
    h.deploy_ok("database.yaml");
    h.admin_broker_with_a_ready_database();
    let again = h.deploy_ok("full.yaml");
    assert!(again.contains("so nothing was provisioned"), "{again}");
    assert!(again.contains("job login: done"), "{again}");
}
