//! A database backup taken the way Platform schedules it restores end to end (feature
//! `platform-db-backup-sweep-restores-end-to-end`, `platform/docs/operator-runbook.md` "Backup", step 4).
//!
//! The real Platform binary fires `melt.db_backup` tasks from its own sweep and serves the worker API over
//! mutual-TLS QUIC. The real `melt deploy backup-worker` process, enrolled there, claims a fired task and takes the
//! backup, which it checks by restoring it into a scratch database. The real `melt deploy restore` process then
//! returns the database to that backup, and the data matches.
//!
//! Real: Platform's binary and sweep, real Postgres (queue and application database), the `melt` binary as a process,
//! the worker API over mutual TLS, and the pinned image's own `pg_dump`, `pg_restore` and `psql`. Not real: the
//! native provider is the fixture (`melt_runtime::native_job_fixture`), and an operator thread runs each tool job
//! as a plain process against the test cluster. No container, fastenv server, host, timer or service manager ran.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::native_job_fixture::{serve, FixtureProvider};
use melt_runtime::testpg::{TestPg, USER};
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose,
};
use serde_json::{json, Value};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const DB: &str = "dbbackuprestore";
const APP_DB: &str = "appdata";
const OPERATOR: &str = "operator-a";
const DIGEST: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000001";
/// The socket numbers of the admin role's brokers in the broker volume: main, maintenance, staging, scratch.
const BROKERS: [u16; 4] = [6581, 6582, 6583, 6584];
const BROKERS_TARGET: &str = "/run/pg-brokers";
const TARGET: &str = "/run/snapshot";
const ROWS: usize = 3000;

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        let d = std::env::temp_dir().join(format!(
            "platform-db-restore-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A child process killed and reaped when dropped.
struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The certificates of the worker API: the authority, the API's leaf, the backup worker's leaf (enrolled), and
/// another leaf of the same authority that the API does not enroll.
struct Certs {
    ca: PathBuf,
    cert: PathBuf,
    key: PathBuf,
    worker_cert: PathBuf,
    worker_key: PathBuf,
    worker_fingerprint: String,
    other_cert: PathBuf,
    other_key: PathBuf,
}

fn certs(dir: &Path) -> Certs {
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "test-ca");
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let ca_key = KeyPair::generate().unwrap();
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();
    let issuer = Issuer::new(ca_params, ca_key);
    let leaf = |name: &str, stem: &str| {
        let mut p = CertificateParams::new(vec![name.to_string()]).unwrap();
        p.distinguished_name.push(DnType::CommonName, name);
        p.extended_key_usages = vec![
            ExtendedKeyUsagePurpose::ServerAuth,
            ExtendedKeyUsagePurpose::ClientAuth,
        ];
        let k = KeyPair::generate().unwrap();
        let c = p.signed_by(&k, &issuer).unwrap();
        let (cert, key) = (
            dir.join(format!("{stem}.pem")),
            dir.join(format!("{stem}.key")),
        );
        std::fs::write(&cert, c.pem()).unwrap();
        std::fs::write(&key, k.serialize_pem()).unwrap();
        (cert, key, c.pem(), k.serialize_pem())
    };
    let (cert, key, _, _) = leaf("localhost", "api");
    let (worker_cert, worker_key, wc, wk) = leaf("backup-worker", "worker");
    let (other_cert, other_key, _, _) = leaf("not-enrolled", "other");
    let worker_fingerprint = melt_quic::Identity::from_pem(wc.as_bytes(), wk.as_bytes())
        .unwrap()
        .fingerprint();
    let ca = dir.join("ca.pem");
    std::fs::write(&ca, ca_cert.pem()).unwrap();
    Certs {
        ca,
        cert,
        key,
        worker_cert,
        worker_key,
        worker_fingerprint,
        other_cert,
        other_key,
    }
}

fn options(pg: &TestPg, database: &str) -> ConnectOptions {
    ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: USER.into(),
        password: Redacted::new(pg.password.clone()),
        database: database.into(),
        timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
        statement_timeout: None,
    }
}

fn connect(pg: &TestPg, database: &str) -> Connection {
    Connection::connect(&options(pg, database)).unwrap()
}

fn count(pg: &TestPg, database: &str, sql: &str) -> usize {
    connect(pg, database).query(sql, &[]).unwrap().rows[0][0]
        .as_deref()
        .unwrap()
        .parse()
        .unwrap()
}

fn wait_for<T>(what: &str, secs: u64, mut f: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if let Some(v) = f() {
            return v;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    panic!("timed out waiting for {what}");
}

/// Platform's API server with its database backup schedule on, and the address of its worker API.
fn start_platform(data: &Path, pg: &TestPg, c: &Certs, schedule: &str) -> (Proc, String) {
    start_platform_env(data, pg, c, schedule, &[])
}

/// As [`start_platform`], with more environment (the off-host copy of the snapshots).
fn start_platform_env(
    data: &Path,
    pg: &TestPg,
    c: &Certs,
    schedule: &str,
    extra: &[(&str, String)],
) -> (Proc, String) {
    let addr = std::net::UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .to_string();
    let mut cmd = Command::new(
        &*std::env::var("CARGO_BIN_EXE_superfield-platform")
            .unwrap()
            .leak(),
    );
    cmd.env("PLATFORM_TOKEN", TOKEN)
        .env("PLATFORM_DATA_DIR", data)
        .env("PLATFORM_GIT_PUSH_BURST", "100000")
        .env("MELT_DB_HOST", pg.host)
        .env("MELT_DB_PORT", pg.port.to_string())
        .env("MELT_DB_USER", USER)
        .env("MELT_DB_CREDENTIALS", "ccsd-env-lower-security")
        .env("MELT_DB_NAME", DB)
        .env("MELT_DB_PASSWORD", &pg.password)
        .env(
            "PLATFORM_DB_TIMEOUT_SECS",
            melt_runtime::testpg::CLIENT_TIMEOUT.as_secs().to_string(),
        )
        .env_remove("PLATFORM_BACKUP_INTERVAL_SECS")
        .env_remove("PLATFORM_DB_SNAPSHOTS_DIR")
        .env_remove("PLATFORM_BACKUP_OFFHOST")
        .env_remove("PLATFORM_BACKUP_OFFHOST_KEEP")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (k, v) in extra {
        cmd.env(k, v);
    }
    if schedule != "seed" {
        cmd.env("PLATFORM_DB_BACKUP_SCHEDULE", schedule)
            .env("PLATFORM_DB_BACKUP_API_ADDR", &addr)
            .env("PLATFORM_DB_BACKUP_API_CERT", &c.cert)
            .env("PLATFORM_DB_BACKUP_API_KEY", &c.key)
            .env("PLATFORM_DB_BACKUP_API_CA", &c.ca)
            .env(
                "PLATFORM_DB_BACKUP_WORKER_FINGERPRINT",
                &c.worker_fingerprint,
            )
            .env("PLATFORM_DB_BACKUP_OPERATOR", OPERATOR)
            .env("PLATFORM_DB_BACKUP_SWEEP_SECS", "1");
    }
    let (child, _port) = common::spawn_ready(&mut cmd);
    (Proc(child), addr)
}

fn melt_binary() -> PathBuf {
    if let Some(p) = std::env::var_os("MELT_BIN") {
        return PathBuf::from(p);
    }
    let platform = PathBuf::from(
        &*std::env::var("CARGO_BIN_EXE_superfield-platform")
            .unwrap()
            .leak(),
    );
    let profile_dir = platform.parent().unwrap().to_path_buf();
    let mut cargo = Command::new(env!("CARGO"));
    cargo
        .args(["build", "--quiet", "-p", "melt-cli", "--bin", "melt"])
        .current_dir(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak());
    if profile_dir.file_name().is_some_and(|n| n == "release") {
        cargo.arg("--release");
    }
    assert!(cargo.status().unwrap().success(), "building melt failed");
    profile_dir.join("melt")
}

fn spec_text(dir: &Path, bin: &Path) -> String {
    let d = dir.display();
    let bin = bin.display();
    let [m, t, s, v] = BROKERS;
    format!(
        "release: r1\nprovider: fastenv\ntier: grant\nfastenv: {{socket: {d}/fastenv.sock, token_file: {d}/fastenv.token, deployment: nr}}\nsnapshot: {{service: db, before: migrate, pg_bin: {bin}, timeout_secs: 120, volume: snaps, volume_dir: {d}/snaps, user: postgres, database: {APP_DB}, broker_volume: {{volume: pgb, volume_dir: {d}/pgb, main: {m}, maintenance: {t}, staging: {s}, scratch: {v}}}, keep_backups: 7}}\nruntime:\n  root: {d}/melt\n  cgroup: /sys/fs/cgroup/melt\njobs:\n  - name: migrate\n    image: registry.example/app:1@{DIGEST}\n    entrypoint: [/migrate]\n    profile: native-service\n    limits: {{cpu_millis: 500, disk_mb: 256}}\n    after: [db]\nservices:\n  - name: db\n    image: registry.example/db:1@{DIGEST}\n    entrypoint: [/db]\n    profile: native-service\n    limits: {{cpu_millis: 500, disk_mb: 256}}\n    health: {{kind: http, port: 9100, path: /healthz}}\n"
    )
}

/// Run one snapshot tool as a plain process of the pinned Postgres image, with the snapshot volume's target mapped
/// to `snaps`. A tool dials the broker volume on the socket of the broker for the database it names. This runner
/// plays that broker and points the tool at the test cluster. `corrupt` cuts a dump short right after `pg_dump`
/// wrote it: its header and table of contents still read back, and its data does not restore.
fn run_real_tool(
    snaps: &Path,
    cluster: (&str, u16, &[(u16, String)]),
    password: &str,
    programs: &melt_runtime::testpg::ServerPrograms,
    command: &[String],
    what: &str,
    corrupt: bool,
) -> Result<(), String> {
    let (host, port, brokers) = cluster;
    let flag = |f: &str| {
        command
            .iter()
            .position(|a| a == f)
            .map(|i| command[i + 1].clone())
    };
    let mut args: Vec<String> = Vec::new();
    let mut it = command[1..].iter();
    while let Some(a) = it.next() {
        if a == "-h" {
            assert_eq!(
                it.next().map(String::as_str),
                Some(BROKERS_TARGET),
                "{command:?}"
            );
            args.extend(["-h".into(), host.to_string()]);
        } else if a == "-p" {
            let socket: u16 = it.next().unwrap().parse().unwrap();
            let database = flag("-d").unwrap_or_else(|| panic!("no -d in {command:?}"));
            assert!(
                brokers.contains(&(socket, database.clone())),
                "{command:?} dials socket {socket}, which is not the broker of {database}"
            );
            args.extend(["-p".into(), port.to_string()]);
        } else if let Some(rest) = a.strip_prefix(&format!("{TARGET}/")) {
            args.push(snaps.join(rest).display().to_string());
        } else {
            args.push(a.clone());
        }
    }
    let mut cmd = Command::new(&command[0]);
    cmd.args(&args).env("PGPASSWORD", password);
    for (k, v) in &programs.env {
        cmd.env(k, v);
    }
    let out = cmd
        .output()
        .map_err(|e| format!("{what}: cannot run {}: {e}", command[0]))?;
    if !out.status.success() {
        return Err(format!(
            "{what} ended with {:?}: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    if what == "pg_dump" && corrupt {
        let dump = PathBuf::from(&args[args.iter().position(|a| a == "-f").unwrap() + 1]);
        let len = std::fs::metadata(&dump).unwrap().len();
        let f = std::fs::OpenOptions::new().write(true).open(&dump).unwrap();
        f.set_len(len * 3 / 4).unwrap();
    }
    Ok(())
}

/// One run: Platform's cluster with an application database that holds data, the spec, the certificates, the
/// fixture provider on the spec's socket, and the operator thread that ends the migration job and runs each
/// snapshot tool job for real.
struct Host {
    _tmp: Dir,
    data: PathBuf,
    pg: TestPg,
    certs: Certs,
    dir: PathBuf,
    melt: PathBuf,
    stop: Arc<AtomicBool>,
    _brokers: Vec<std::os::unix::net::UnixListener>,
    _provider: FixtureProvider,
}

impl Drop for Host {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn host(tag: &str, corrupt_dumps: bool) -> Host {
    let tmp = Dir::new(tag);
    let data = tmp.0.join("data");
    let pg = melt_runtime::testpg::start();
    pg.psql(&format!("create database {DB}")).unwrap();
    pg.psql(&format!("create database {APP_DB}")).unwrap();
    let c = certs(&tmp.0);
    let seeded = {
        let mut cmd = Command::new(
            &*std::env::var("CARGO_BIN_EXE_superfield-platform")
                .unwrap()
                .leak(),
        );
        cmd.arg("seed")
            .env("PLATFORM_TOKEN", TOKEN)
            .env("PLATFORM_DATA_DIR", &data)
            .env("MELT_DB_HOST", pg.host)
            .env("MELT_DB_PORT", pg.port.to_string())
            .env("MELT_DB_USER", USER)
            .env("MELT_DB_CREDENTIALS", "ccsd-env-lower-security")
            .env("MELT_DB_NAME", DB)
            .env("MELT_DB_PASSWORD", &pg.password)
            .env(
                "PLATFORM_DB_TIMEOUT_SECS",
                melt_runtime::testpg::CLIENT_TIMEOUT.as_secs().to_string(),
            );
        cmd.output().unwrap()
    };
    assert!(seeded.status.success(), "seed failed");
    connect(&pg, APP_DB)
        .batch_execute(&format!(
            "create table t (id int primary key, v text not null);
             insert into t select i, md5(i::text) from generate_series(1, {ROWS}) i;"
        ))
        .unwrap();

    // Unix socket paths are short: the host directory has a short name of its own, removed with the run.
    let dir = std::env::temp_dir().join(format!("pdr-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for sub in ["melt", "snaps", "pgb"] {
        std::fs::create_dir_all(dir.join(sub)).unwrap();
    }
    std::fs::write(dir.join("fastenv.token"), "job-token\n").unwrap();
    let listeners = BROKERS
        .iter()
        .map(|s| {
            std::os::unix::net::UnixListener::bind(dir.join("pgb").join(format!(".s.PGSQL.{s}")))
                .unwrap()
        })
        .collect();
    let programs = melt_runtime::testpg::server_programs(melt_runtime::testpg::IMAGE)
        .unwrap_or_else(|e| panic!("the Postgres programs of the pinned image: {e}"));
    std::fs::write(dir.join("spec.yaml"), spec_text(&dir, &programs.bin_dir)).unwrap();

    let provider = FixtureProvider::new();
    provider.set_relay(&[], &[("hc", 9100, &["/healthz"])]);
    provider.set_egress(&["db"]);
    // Each tool job after the first is a replace of the one before, as on the real server.
    provider.offer_replace(true);
    provider.set_volume_root(&dir);
    serve(&dir.join("fastenv.sock"), Arc::new(provider.clone())).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let [m, t, s, v] = BROKERS;
    let brokers: Vec<(u16, String)> = vec![
        (m, APP_DB.into()),
        (t, "template1".into()),
        (s, "melt_restore".into()),
        (v, "melt_verify".into()),
    ];
    let (p, snaps, flag) = (provider.clone(), dir.join("snaps"), Arc::clone(&stop));
    let (addr, port, password) = (pg.host.to_string(), pg.port, pg.password.clone());
    std::thread::spawn(move || {
        let mut ended: std::collections::HashMap<String, usize> = Default::default();
        while !flag.load(Ordering::SeqCst) {
            for svc in p.live() {
                let activated = p
                    .effects()
                    .iter()
                    .filter(|e| **e == format!("activate:{svc}"))
                    .count();
                let done = ended.entry(svc.clone()).or_default();
                if activated <= *done {
                    continue;
                }
                *done = activated;
                if svc == "migrate" {
                    p.finish("migrate", 0);
                    continue;
                }
                if svc != "db-snapshot" {
                    continue;
                }
                let spec = p.spec_json("db-snapshot").unwrap();
                let cmd: Vec<String> = serde_json::from_value(spec["command"].clone()).unwrap();
                // No network: the broker volume, mounted read-only, is the tool's only way to the database.
                assert_eq!(spec["network"]["egress"], json!([]));
                let program = cmd[0].rsplit('/').next().unwrap().to_string();
                let r = run_real_tool(
                    &snaps,
                    (&addr, port, &brokers),
                    &password,
                    &programs,
                    &cmd,
                    &program,
                    corrupt_dumps,
                );
                p.finish("db-snapshot", if r.is_ok() { 0 } else { 1 });
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    let melt = melt_binary();
    Host {
        _tmp: tmp,
        data,
        pg,
        certs: c,
        dir,
        melt,
        stop,
        _brokers: listeners,
        _provider: provider,
    }
}

impl Host {
    fn snaps(&self) -> PathBuf {
        self.dir.join("snaps")
    }

    fn labels(&self) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(self.snaps())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_dir())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    fn backup_labels(&self) -> Vec<String> {
        self.labels()
            .into_iter()
            .filter(|l| l.starts_with("r1-backup-"))
            .collect()
    }

    fn backup_log(&self) -> Vec<Value> {
        std::fs::read_to_string(self.snaps().join("backups.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    /// The application table, every row, as one comparable string.
    fn app_state(&self) -> String {
        connect(&self.pg, APP_DB)
            .query("select id::text || ':' || v from t order by id", &[])
            .unwrap()
            .rows
            .iter()
            .map(|r| r[0].clone().unwrap())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn database_exists(&self, name: &str) -> bool {
        count(
            &self.pg,
            DB,
            &format!("select count(*) from pg_database where datname = '{name}'"),
        ) == 1
    }

    fn melt_cmd(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(&self.melt);
        cmd.arg("deploy");
        // `melt deploy <spec>` and `melt deploy <sub> <spec> [label]`.
        match args.split_first() {
            Some((sub, rest)) => cmd.arg(sub).arg(self.dir.join("spec.yaml")).args(rest),
            None => cmd.arg(self.dir.join("spec.yaml")),
        };
        cmd.env("XDG_CACHE_HOME", self.dir.join("cache"));
        for k in [
            "MELT_DB_HOST",
            "MELT_DB_PORT",
            "MELT_DB_USER",
            "MELT_DB_PASSWORD",
            "MELT_DB_NAME",
        ] {
            cmd.env_remove(k);
        }
        cmd
    }

    fn melt(&self, args: &[&str]) -> (i32, String) {
        let out = self.melt_cmd(args).output().unwrap();
        (
            out.status.code().unwrap_or(-1),
            format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        )
    }

    /// `melt deploy backup-worker <spec>` as a process, with the worker settings of the runbook pointing at
    /// Platform's worker API server and the given certificate files.
    fn spawn_worker(&self, api_addr: &str, cert: &Path, key: &Path) -> Proc {
        let mut cmd = self.melt_cmd(&["backup-worker"]);
        cmd.env("MELT_AGENT_TYPE", "melt_ops")
            .env("MELT_WORKER_ID", "backup-1")
            .env("MELT_INCARNATION_ID", "inc-1")
            .env("MELT_POLL_MS", "100")
            .env("MELT_WORKER_API_ADDR", api_addr)
            .env("MELT_WORKER_TENANT", "platform")
            .env("MELT_WORKER_CERT_PATH", cert)
            .env("MELT_WORKER_KEY_PATH", key)
            .env("MELT_WORKER_CA_PATH", &self.certs.ca)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        Proc(cmd.spawn().unwrap())
    }

    /// Ask the worker to stop the way `melt deploy stop` does and wait for it to exit.
    fn stop_worker(&self, worker: &mut Proc) -> std::process::ExitStatus {
        let stop = self.dir.join("melt/native/nr.scheduler/stop");
        std::fs::create_dir_all(stop.parent().unwrap()).unwrap();
        std::fs::write(&stop, "stop").unwrap();
        wait_for("the worker to stop", 120, || worker.0.try_wait().unwrap())
    }

    /// The `melt.db_backup` tasks Platform's sweep fired: status, last error, creator.
    fn tasks(&self) -> Vec<(String, Option<String>, Option<String>)> {
        connect(&self.pg, DB)
            .query(
                "select status, last_error, created_by from task_queue where job_type = 'melt.db_backup' order by created_at",
                &[],
            )
            .unwrap()
            .rows
            .into_iter()
            .map(|r| (r[0].clone().unwrap(), r[1].clone(), r[2].clone()))
            .collect()
    }

    fn deploy(&self) {
        let (code, out) = self.melt(&[]);
        assert_eq!(code, 0, "{out}");
    }
}

/// Criteria 1 and 2: a task fired by Platform's own sweep is claimed by the `melt deploy backup-worker` process on
/// Platform's worker API, the backup is verified, and `melt deploy restore` brings the database back from it.
#[test]
fn a_task_fired_by_platforms_sweep_is_backed_up_by_the_worker_process_and_restores() {
    let h = host("e2e", false);
    let original = h.app_state();
    assert_eq!(original.lines().count(), ROWS);
    h.deploy();

    let (_api, addr) = start_platform(&h.data, &h.pg, &h.certs, "every 3s");
    let mut worker = h.spawn_worker(&addr, &h.certs.worker_cert, &h.certs.worker_key);

    // The worker claims a task Platform's sweep fired, and it completes. Every task carries the operator.
    let tasks = wait_for("a completed backup task", 240, || {
        let t = h.tasks();
        t.iter().any(|t| t.0 == "completed").then_some(t)
    });
    assert!(
        tasks.iter().all(|t| t.2.as_deref() == Some(OPERATOR)),
        "{tasks:?}"
    );
    assert!(tasks.iter().any(|t| t.0 == "completed"), "{tasks:?}");
    assert!(tasks.iter().all(|t| t.0 != "dead"), "{tasks:?}");
    let audited = count(
        &h.pg,
        DB,
        "select count(*) from audit_log where resource_type = 'db_backup_schedule' and action = 'db_backup.scheduled'",
    );
    assert!(audited >= 1, "the sweep audited no fired window");

    // Stop the worker between tasks, so no backup is cut short.
    let status = h.stop_worker(&mut worker);
    assert!(status.success(), "{status:?}");

    // The backup is verified: labeled, of kind backup, restored into a scratch database that is gone again, with
    // a `taken` line in the backup log.
    let labels = h.backup_labels();
    assert!(!labels.is_empty(), "{:?}", h.labels());
    let log = h.backup_log();
    assert!(
        !log.is_empty() && log.iter().all(|l| l["outcome"] == "taken"),
        "{log:?}"
    );
    let label = &labels[0];
    let record: Value = serde_json::from_str(
        &std::fs::read_to_string(h.snaps().join(label).join("snapshot.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(record["kind"], "backup", "{record}");
    assert_eq!(record["restored_into"], "melt_verify", "{record}");
    assert!(!h.database_exists("melt_verify"));
    assert_eq!(h.app_state(), original, "a backup changes no data");

    // The data changes after the backup.
    connect(&h.pg, APP_DB)
        .batch_execute("delete from t where id <= 1500; update t set v = 'changed' where id > 2900; create table late (x int);")
        .unwrap();
    assert_ne!(h.app_state(), original);

    // The restore evidence passes: exit 0, the restore is reported, and every row is back as it was.
    let (code, out) = h.melt(&["restore", label]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(
        h.app_state(),
        original,
        "the restore did not return the data"
    );
    assert_eq!(
        count(
            &h.pg,
            APP_DB,
            "select count(*) from information_schema.tables where table_name = 'late'"
        ),
        0,
        "a table made after the backup survived the restore"
    );
    assert!(!h.database_exists("melt_restore"));
    assert_restored_line(&h, label);
}

/// Defeat run: a worker whose certificate the API server does not enroll takes no backup. The fired tasks stay
/// unclaimed, and no label, no backup log line and no scratch database appear.
#[test]
fn defeat_a_worker_that_is_not_enrolled_takes_no_backup() {
    let h = host("unenrolled", false);
    h.deploy();
    let (_api, addr) = start_platform(&h.data, &h.pg, &h.certs, "every 1s");
    let mut worker = h.spawn_worker(&addr, &h.certs.other_cert, &h.certs.other_key);

    // Platform fires tasks, as it does for an enrolled worker.
    wait_for("fired backup tasks", 60, || {
        (h.tasks().len() >= 2).then_some(())
    });
    std::thread::sleep(Duration::from_secs(8));
    let tasks = h.tasks();
    assert!(
        tasks.iter().all(|t| t.0 == "queued" || t.0 == "pending"),
        "an unenrolled worker moved a task: {tasks:?}"
    );
    assert!(h.backup_labels().is_empty(), "{:?}", h.labels());
    assert!(h.backup_log().is_empty());
    assert!(!h.database_exists("melt_verify"));
    // The worker was refused: it is not running a backup, and it ended or is still being refused, never a taker.
    let _ = worker.0.try_wait();
}

/// Defeat run: a backup whose dump does not restore is refused by the worker's own check. The task goes dead with
/// the error, no label is kept, and the failure is recorded, so a bad backup never reaches `melt deploy restore`.
#[test]
fn defeat_a_corrupt_backup_taken_from_a_fired_task_is_refused_and_reported() {
    let h = host("corrupt", true);
    h.deploy();
    let (_api, addr) = start_platform(&h.data, &h.pg, &h.certs, "every 3s");
    let mut worker = h.spawn_worker(&addr, &h.certs.worker_cert, &h.certs.worker_key);
    let tasks = wait_for("a dead backup task", 240, || {
        let t = h.tasks();
        t.iter().any(|t| t.0 == "dead").then_some(t)
    });
    let status = h.stop_worker(&mut worker);
    assert!(status.success(), "{status:?}");
    assert!(tasks.iter().all(|t| t.0 != "completed"), "{tasks:?}");
    assert!(h.backup_labels().is_empty(), "{:?}", h.labels());
    let log = h.backup_log();
    assert!(
        !log.is_empty() && log.iter().all(|l| l["outcome"] == "failed"),
        "{log:?}"
    );
    assert!(!h.database_exists("melt_verify"));
    // Nothing is left to restore: the restore of an unknown backup is refused before the database is touched.
    let before = h.app_state();
    let (code, out) = h.melt(&["restore", "r1-backup-19700101T000000Z"]);
    assert_eq!(code, 2, "{out}");
    assert_eq!(h.app_state(), before);
}

/// Defeat run: a backup taken as above whose dump is damaged on disk afterwards is refused by `melt deploy restore`,
/// which leaves the database as it found it.
#[test]
fn defeat_a_backup_damaged_on_disk_is_refused_by_restore_and_the_database_is_untouched() {
    let h = host("damaged", false);
    h.deploy();
    let (_api, addr) = start_platform(&h.data, &h.pg, &h.certs, "every 3s");
    let mut worker = h.spawn_worker(&addr, &h.certs.worker_cert, &h.certs.worker_key);
    wait_for("a completed backup task", 240, || {
        h.tasks().iter().any(|t| t.0 == "completed").then_some(())
    });
    let status = h.stop_worker(&mut worker);
    assert!(status.success(), "{status:?}");
    let label = h.backup_labels().remove(0);
    let dump = h.snaps().join(&label).join("dump");
    let mut bytes = std::fs::read(&dump).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xff;
    std::fs::write(&dump, bytes).unwrap();
    connect(&h.pg, APP_DB)
        .batch_execute("delete from t where id <= 10")
        .unwrap();
    let after_change = h.app_state();
    let (code, out) = h.melt(&["restore", &label]);
    assert_eq!(code, 2, "{out}");
    assert!(
        !deployments_log(&h).exists(),
        "a refused restore appended a deployments.jsonl line"
    );
    assert_eq!(
        h.app_state(),
        after_change,
        "a refused restore touched the database"
    );
}

// ---- Off-host copy of a database snapshot (feature `platform-offhost-copy-database-snapshot`) ----------------
//
// The snapshot is taken by `melt deploy backup`, copied by `superfield-platform backup-copy` to a `dir:`
// destination, and fetched back by `superfield-platform backup-fetch`. The destination is a second directory, not a
// second host.

fn platform_cmd(cmd: &str, args: &[&str]) -> (i32, String) {
    let out = Command::new(
        &*std::env::var("CARGO_BIN_EXE_superfield-platform")
            .unwrap()
            .leak(),
    )
    .arg(cmd)
    .args(args)
    .output()
    .unwrap();
    (
        out.status.code().unwrap_or(-1),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

fn p(path: &Path) -> &str {
    path.to_str().unwrap()
}

/// Deploy, take one `melt deploy backup`, and return its label.
fn take_backup(h: &Host) -> String {
    h.deploy();
    let (code, out) = h.melt(&["backup"]);
    assert_eq!(code, 0, "{out}");
    let labels = h.backup_labels();
    assert_eq!(labels.len(), 1, "{:?}", h.labels());
    labels.into_iter().next().unwrap()
}

/// The deployments log of the spec's runtime root (`runtime.root` is `<dir>/melt`).
fn deployments_log(h: &Host) -> PathBuf {
    h.dir.join("melt/deploy/deployments.jsonl")
}

/// The last `deployments.jsonl` line is the native restore of `label`: outcome `restored`, the label, the database
/// service, and a tier that is the native provider's and no legacy one.
fn assert_restored_line(h: &Host, label: &str) {
    let text = std::fs::read_to_string(deployments_log(h))
        .expect("the restore wrote no deployments.jsonl");
    let last: Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
    assert_eq!(last["outcome"], "restored", "{last}");
    assert_eq!(last["snapshot"], label, "{last}");
    assert_eq!(last["tier"], "native", "{last}");
    assert!(
        last["services"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s == "db"),
        "{last}"
    );
}

/// Criteria 1 and 2: the snapshot directory is copied and verified, then, with the local snapshot gone as after a
/// host loss, fetched back to where `melt deploy restore` reads it. The restore returns every row.
#[test]
fn a_database_snapshot_copied_off_host_and_fetched_back_restores_every_row() {
    let h = host("offhost", false);
    let original = h.app_state();
    assert_eq!(original.lines().count(), ROWS);
    let label = take_backup(&h);
    let local = h.snaps().join(&label);
    assert!(local.join("dump").is_file() && local.join("snapshot.json").is_file());
    let record: Value =
        serde_json::from_str(&std::fs::read_to_string(local.join("snapshot.json")).unwrap())
            .unwrap();
    assert_eq!(record["kind"], "backup", "{record}");

    let offsite = h.dir.join("offsite");
    let dest = format!("dir:{}", offsite.display());
    let (code, out) = platform_cmd("backup-copy", &[p(&local), &dest]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("off-host copy complete"), "{out}");
    let copied = offsite.join(&label);
    // The copy holds the dump, the record and the table of contents, and its own record lists all with their digests.
    let off: Value =
        serde_json::from_str(&std::fs::read_to_string(copied.join("offhost.json")).unwrap())
            .unwrap();
    let listed: Vec<&str> = off["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["path"].as_str().unwrap())
        .collect();
    assert_eq!(listed, ["dump", "snapshot.json", "toc.txt"], "{off}");
    assert_eq!(
        std::fs::read(copied.join("dump")).unwrap(),
        std::fs::read(local.join("dump")).unwrap()
    );
    // A second copy of the same label is refused, as for a data volume backup.
    let (code, out) = platform_cmd("backup-copy", &[p(&local), &dest]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("already has a copy"), "{out}");

    // The data changes after the backup. The local snapshot is lost, and the fetch places the copy in its stead.
    connect(&h.pg, APP_DB)
        .batch_execute("delete from t where id <= 1500; update t set v = 'changed' where id > 2900; create table late (x int);")
        .unwrap();
    assert_ne!(h.app_state(), original);
    std::fs::remove_dir_all(&local).unwrap();
    let (code, out) = h.melt(&["restore", &label]);
    assert_eq!(code, 2, "a restore with no snapshot must be refused: {out}");

    let (code, out) = platform_cmd("backup-fetch", &[&dest, &label, p(&local)]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("off-host fetch complete"), "{out}");
    let (code, out) = h.melt(&["restore", &label]);
    assert_eq!(code, 0, "{out}");
    assert!(
        out.contains(&format!("is back at snapshot {label}")),
        "{out}"
    );
    assert_restored_line(&h, &label);
    assert_eq!(h.app_state(), original, "the fetched copy did not restore");
    assert_eq!(
        count(
            &h.pg,
            APP_DB,
            "select count(*) from information_schema.tables where table_name = 'late'"
        ),
        0
    );
    assert!(!h.database_exists("melt_restore"));
}

/// Criterion 3, defeat run: one byte of the copied dump is flipped. The fetch is refused and places nothing, the
/// restore is never reached (no snapshot exists to restore), and the database is untouched. The same flip made to
/// a dump placed in the snapshot directory directly is refused by `melt deploy restore` itself.
#[test]
fn defeat_a_damaged_database_snapshot_copy_is_refused_and_the_database_is_untouched() {
    let h = host("offhost-defeat", false);
    let label = take_backup(&h);
    let local = h.snaps().join(&label);
    let offsite = h.dir.join("offsite");
    let dest = format!("dir:{}", offsite.display());
    let (code, out) = platform_cmd("backup-copy", &[p(&local), &dest]);
    assert_eq!(code, 0, "{out}");

    let dump = offsite.join(&label).join("dump");
    let mut bytes = std::fs::read(&dump).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0x01;
    std::fs::write(&dump, &bytes).unwrap();

    connect(&h.pg, APP_DB)
        .batch_execute("delete from t where id <= 10")
        .unwrap();
    let after_change = h.app_state();
    std::fs::remove_dir_all(&local).unwrap();

    let (code, out) = platform_cmd("backup-fetch", &[&dest, &label, p(&local)]);
    assert_eq!(code, 1, "{out}");
    assert!(
        out.contains("is damaged") && out.contains("Nothing was placed"),
        "{out}"
    );
    assert!(!local.exists(), "a refused fetch placed files");
    let (code, out) = h.melt(&["restore", &label]);
    assert_eq!(code, 2, "no restore may follow a refused fetch: {out}");
    assert_eq!(h.app_state(), after_change, "the database was touched");

    // Second line of defence: the damaged dump put in place by hand is refused by restore (snapshot.json digest).
    std::fs::create_dir_all(&local).unwrap();
    std::fs::write(local.join("dump"), &bytes).unwrap();
    std::fs::copy(
        offsite.join(&label).join("snapshot.json"),
        local.join("snapshot.json"),
    )
    .unwrap();
    let (code, out) = h.melt(&["restore", &label]);
    assert_eq!(code, 2, "{out}");
    assert_eq!(
        h.app_state(),
        after_change,
        "a refused restore touched the database"
    );
}

/// Defeat run: a snapshot directory with an extra non-regular entry (a symlink) is refused by the copy, and nothing
/// is left at the destination.
#[test]
fn defeat_a_snapshot_directory_with_a_non_regular_entry_is_refused_by_the_copy() {
    let h = host("offhost-link", false);
    let label = take_backup(&h);
    let local = h.snaps().join(&label);
    std::os::unix::fs::symlink("dump", local.join("extra")).unwrap();
    let offsite = h.dir.join("offsite");
    let dest = format!("dir:{}", offsite.display());
    let (code, out) = platform_cmd("backup-copy", &[p(&local), &dest]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("is not a regular file"), "{out}");
    assert!(!offsite.join(&label).exists(), "a refused copy left files");
}

// ---- The schedule's snapshots copied off-host by the sweep (feature `platform-offhost-copy-database-snapshot-scheduled`) ----
//
// Platform's API server runs with `PLATFORM_DB_SNAPSHOTS_DIR` (the snapshot volume's directory) and
// `PLATFORM_BACKUP_OFFHOST=dir:<second directory>`. The real `melt deploy backup-worker` process takes the backups,
// and the server's copy pass puts each one at the destination. The destination is a directory on the same host.

fn copy_env(h: &Host, offsite: &Path) -> Vec<(&'static str, String)> {
    vec![
        ("PLATFORM_DB_SNAPSHOTS_DIR", p(&h.snaps()).to_string()),
        (
            "PLATFORM_BACKUP_OFFHOST",
            format!("dir:{}", offsite.display()),
        ),
    ]
}

fn audit_count(h: &Host, action: &str, label: &str) -> usize {
    count(
        &h.pg,
        DB,
        &format!(
            "select count(*) from audit_log where resource_type = 'db_backup_snapshot' and action = '{action}' and resource_id = '{label}'"
        ),
    )
}

/// Lose the local snapshot, fetch the copy back where `melt deploy restore` reads it, restore, and check every row.
fn lose_fetch_and_restore(h: &Host, offsite: &Path, label: &str, original: &str) {
    let dest = format!("dir:{}", offsite.display());
    let local = h.snaps().join(label);
    connect(&h.pg, APP_DB)
        .batch_execute("delete from t where id <= 1500; update t set v = 'changed' where id > 2900; create table late (x int);")
        .unwrap();
    assert_ne!(h.app_state(), original);
    std::fs::remove_dir_all(&local).unwrap();
    let (code, out) = platform_cmd("backup-fetch", &[&dest, label, p(&local)]);
    assert_eq!(code, 0, "{out}");
    let (code, out) = h.melt(&["restore", label]);
    assert_eq!(code, 0, "{out}");
    assert!(
        out.contains(&format!("is back at snapshot {label}")),
        "{out}"
    );
    assert_restored_line(h, label);
    assert_eq!(h.app_state(), original, "the fetched copy did not restore");
    assert_eq!(
        count(
            &h.pg,
            APP_DB,
            "select count(*) from information_schema.tables where table_name = 'late'"
        ),
        0
    );
    assert!(!h.database_exists("melt_restore"));
}

/// Criteria 1, 2 and 4: a snapshot the worker took on Platform's schedule is copied by the server, with the
/// record in `backups.jsonl` and an audit row. The copy is fetched with the local snapshot gone, and restores.
#[test]
fn a_snapshot_the_schedule_took_is_copied_off_host_by_the_sweep_and_restores() {
    let h = host("sched-copy", false);
    let original = h.app_state();
    h.deploy();
    let offsite = h.dir.join("offsite");
    let (_api, addr) = start_platform_env(
        &h.data,
        &h.pg,
        &h.certs,
        "every 3s",
        &copy_env(&h, &offsite),
    );
    let mut worker = h.spawn_worker(&addr, &h.certs.worker_cert, &h.certs.worker_key);
    wait_for("a completed backup task", 240, || {
        h.tasks().iter().any(|t| t.0 == "completed").then_some(())
    });
    let status = h.stop_worker(&mut worker);
    assert!(status.success(), "{status:?}");

    // Every snapshot the worker took gets a complete copy, with no further backup being taken.
    let labels = h.backup_labels();
    assert!(!labels.is_empty());
    wait_for("every backup snapshot copied", 120, || {
        labels
            .iter()
            .all(|l| offsite.join(l).join("offhost.json").is_file())
            .then_some(())
    });
    let label = labels[0].clone();
    // Only the snapshots are at the destination, with the snapshot's own files, each by its label.
    let mut at_dest: Vec<String> = std::fs::read_dir(&offsite)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    at_dest.sort();
    assert_eq!(at_dest, labels, "something else was copied");
    let log = h.backup_log();
    assert!(
        log.iter()
            .any(|l| l["outcome"] == "offhost_verified" && l["label"] == json!(label)),
        "{log:?}"
    );
    assert!(
        log.iter().all(|l| l["outcome"] != "offhost_failed"),
        "{log:?}"
    );
    wait_for("the audit row of the copy", 30, || {
        (audit_count(&h, "backup.offhost.copied", &label) == 1).then_some(())
    });
    // A later pass copies nothing again: one row, one line per label.
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(audit_count(&h, "backup.offhost.copied", &label), 1);
    assert_eq!(
        h.backup_log()
            .iter()
            .filter(|l| l["outcome"] == "offhost_verified" && l["label"] == json!(label))
            .count(),
        1
    );

    lose_fetch_and_restore(&h, &offsite, &label, &original);
}

/// Criterion 3, the defeat run: the destination refuses writes while the snapshot is taken. The snapshot stays
/// local, the failure is in `backups.jsonl` and the audit row with the label, and nothing is at the destination.
/// When the destination is writable again a later pass copies it, and the copy restores.
#[test]
fn defeat_an_unreachable_destination_keeps_the_snapshot_audits_the_failure_and_a_later_run_copies_it(
) {
    use std::os::unix::fs::PermissionsExt;
    let h = host("sched-copy-down", false);
    let original = h.app_state();
    h.deploy();
    let offsite = h.dir.join("offsite");
    std::fs::create_dir_all(&offsite).unwrap();
    std::fs::set_permissions(&offsite, std::fs::Permissions::from_mode(0o555)).unwrap();
    let (_api, addr) = start_platform_env(
        &h.data,
        &h.pg,
        &h.certs,
        "every 3s",
        &copy_env(&h, &offsite),
    );
    let mut worker = h.spawn_worker(&addr, &h.certs.worker_cert, &h.certs.worker_key);
    wait_for("a completed backup task", 240, || {
        h.tasks().iter().any(|t| t.0 == "completed").then_some(())
    });
    let status = h.stop_worker(&mut worker);
    assert!(status.success(), "{status:?}");
    let labels = h.backup_labels();
    let label = labels[0].clone();
    wait_for("the failure recorded", 60, || {
        h.backup_log()
            .iter()
            .any(|l| l["outcome"] == "offhost_failed" && l["label"] == json!(label))
            .then_some(())
    });
    wait_for("the failure audited", 30, || {
        (audit_count(&h, "backup.offhost.failed", &label) >= 1).then_some(())
    });
    for l in &labels {
        assert!(
            h.snaps().join(l).join("snapshot.json").is_file(),
            "the local snapshot was lost"
        );
        assert!(!offsite.join(l).exists(), "a failed copy left files");
    }
    assert_eq!(audit_count(&h, "backup.offhost.copied", &label), 0);

    // The destination comes back. A later run copies every snapshot.
    std::fs::set_permissions(&offsite, std::fs::Permissions::from_mode(0o755)).unwrap();
    wait_for("every snapshot copied once reachable", 120, || {
        labels
            .iter()
            .all(|l| offsite.join(l).join("offhost.json").is_file())
            .then_some(())
    });
    wait_for("the audit row of the copy", 30, || {
        (audit_count(&h, "backup.offhost.copied", &label) == 1).then_some(())
    });
    lose_fetch_and_restore(&h, &offsite, &label, &original);
}

/// Retention of the snapshot copies, on the real path: the real worker takes several snapshots on Platform's
/// schedule over real Postgres, the server copies each and, with `PLATFORM_BACKUP_OFFHOST_KEEP=1`, removes every
/// copy but the newest. The removals are in `backups.jsonl` and the audit log with the kind, and the copy that
/// stays restores every row.
#[test]
fn the_sweep_keeps_only_the_newest_snapshot_copy_and_the_kept_copy_restores() {
    let h = host("sched-copy-keep", false);
    let original = h.app_state();
    h.deploy();
    let offsite = h.dir.join("offsite");
    let mut env = copy_env(&h, &offsite);
    env.push(("PLATFORM_BACKUP_OFFHOST_KEEP", "1".to_string()));
    let (_api, addr) = start_platform_env(&h.data, &h.pg, &h.certs, "every 3s", &env);
    let mut worker = h.spawn_worker(&addr, &h.certs.worker_cert, &h.certs.worker_key);
    wait_for("three completed backup tasks", 300, || {
        (h.tasks().iter().filter(|t| t.0 == "completed").count() >= 3).then_some(())
    });
    let status = h.stop_worker(&mut worker);
    assert!(status.success(), "{status:?}");

    let labels = h.backup_labels();
    assert!(labels.len() >= 3, "{labels:?}");
    let newest = labels.last().unwrap().clone();
    // Only the newest snapshot copy remains at the destination.
    wait_for(
        "only the newest snapshot copy at the destination",
        120,
        || {
            let mut at: Vec<String> = std::fs::read_dir(&offsite)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            at.sort();
            (at == [newest.clone()] && offsite.join(&newest).join("offhost.json").is_file())
                .then_some(())
        },
    );
    // Every other copy that was verified is a removal in the log line and the audit row, with its kind. The sweep
    // removes a copy first and records the removal after, so the directory being down to the newest copy does not
    // mean the lines are written yet: wait for each line, then check the rest of the log.
    let removal_logged = |l: &str| {
        h.backup_log().iter().any(|x| {
            x["outcome"] == "offhost_pruned"
                && x["kind"] == "snapshot"
                && x["result"] == "removed"
                && x["label"] == json!(l)
        })
    };
    let log = h.backup_log();
    let verified: Vec<String> = log
        .iter()
        .filter(|l| l["outcome"] == "offhost_verified")
        .map(|l| l["label"].as_str().unwrap().to_string())
        .collect();
    assert!(verified.len() >= 3, "{log:?}");
    for l in verified.iter().filter(|l| **l != newest) {
        wait_for("the removal line of the copy", 60, || {
            removal_logged(l).then_some(())
        });
        wait_for("the audit row of the removal", 30, || {
            (audit_count(&h, "backup.offhost.pruned", l) == 1).then_some(())
        });
    }
    let log = h.backup_log();
    assert!(
        log.iter()
            .all(|x| x["outcome"] != "offhost_pruned" || x["label"] != json!(newest)),
        "the newest copy was removed: {log:?}"
    );
    // The local snapshots are never touched by the destination retention.
    for l in &labels {
        assert!(h.snaps().join(l).join("snapshot.json").is_file());
    }
    lose_fetch_and_restore(&h, &offsite, &newest, &original);
}
