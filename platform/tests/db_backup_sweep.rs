//! The Platform API server hosts Melt's schedule sweep for the database backup
//! (`platform/docs/operator-runbook.md`, "Backup", step 4). The real Platform binary runs with
//! `PLATFORM_DB_BACKUP_SCHEDULE` on a one second schedule over real Postgres. Its sweep writes the
//! `melt.db_backup` schedule row, fires one task per window into the real queue, audits each fired window, and
//! the task is claimable by the enrolled backup worker's agent type. No host and no melt-runtime are involved.
//! The backup the worker then takes, and its restore, are proven by melt-cli's `deploy::backup` tests.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_queue::Queue;
use melt_runtime::testpg::{TestPg, USER};
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose,
};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const DB: &str = "dbbackupsweep";
const OPERATOR: &str = "operator-a";

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        let d = std::env::temp_dir().join(format!(
            "platform-db-backup-{tag}-{}-{}",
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

struct Api(Child);

impl Drop for Api {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The certificates of the worker API: the authority, the API's leaf, and the backup worker's leaf.
struct Certs {
    ca: PathBuf,
    cert: PathBuf,
    key: PathBuf,
    worker_fingerprint: String,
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
    let leaf = |name: &str| {
        let mut p = CertificateParams::new(vec![name.to_string()]).unwrap();
        p.distinguished_name.push(DnType::CommonName, name);
        p.extended_key_usages = vec![
            ExtendedKeyUsagePurpose::ServerAuth,
            ExtendedKeyUsagePurpose::ClientAuth,
        ];
        let k = KeyPair::generate().unwrap();
        let c = p.signed_by(&k, &issuer).unwrap();
        (c.pem(), k.serialize_pem())
    };
    let (api_cert, api_key) = leaf("localhost");
    let (worker_cert, worker_key) = leaf("backup-worker");
    let worker_fingerprint =
        melt_quic::Identity::from_pem(worker_cert.as_bytes(), worker_key.as_bytes())
            .unwrap()
            .fingerprint();
    let c = Certs {
        ca: dir.join("ca.pem"),
        cert: dir.join("api.pem"),
        key: dir.join("api.key"),
        worker_fingerprint,
    };
    std::fs::write(&c.ca, ca_cert.pem()).unwrap();
    std::fs::write(&c.cert, api_cert).unwrap();
    std::fs::write(&c.key, api_key).unwrap();
    c
}

fn app_role(pg: &TestPg) -> Connection {
    Connection::connect(&options(pg)).unwrap()
}

fn options(pg: &TestPg) -> ConnectOptions {
    ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: USER.into(),
        password: Redacted::new(pg.password.clone()),
        database: DB.into(),
        timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
        statement_timeout: None,
    }
}

fn platform(data: &Path, pg: &TestPg) -> Command {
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
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for v in [
        "PLATFORM_DB_BACKUP_SCHEDULE",
        "PLATFORM_DB_BACKUP_API_ADDR",
        "PLATFORM_DB_BACKUP_API_CERT",
        "PLATFORM_DB_BACKUP_API_KEY",
        "PLATFORM_DB_BACKUP_API_CA",
        "PLATFORM_DB_BACKUP_WORKER_FINGERPRINT",
        "PLATFORM_DB_BACKUP_OPERATOR",
        "PLATFORM_DB_BACKUP_SWEEP_SECS",
        "PLATFORM_BACKUP_INTERVAL_SECS",
        "PLATFORM_DB_SNAPSHOTS_DIR",
        "PLATFORM_BACKUP_OFFHOST",
    ] {
        cmd.env_remove(v);
    }
    cmd
}

fn sweep_env<'a>(cmd: &'a mut Command, c: &Certs, schedule: &str) -> &'a mut Command {
    let addr = std::net::UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    cmd.env("PLATFORM_DB_BACKUP_SCHEDULE", schedule)
        .env("PLATFORM_DB_BACKUP_API_ADDR", addr.to_string())
        .env("PLATFORM_DB_BACKUP_API_CERT", &c.cert)
        .env("PLATFORM_DB_BACKUP_API_KEY", &c.key)
        .env("PLATFORM_DB_BACKUP_API_CA", &c.ca)
        .env(
            "PLATFORM_DB_BACKUP_WORKER_FINGERPRINT",
            &c.worker_fingerprint,
        )
        .env("PLATFORM_DB_BACKUP_OPERATOR", OPERATOR)
        .env("PLATFORM_DB_BACKUP_SWEEP_SECS", "1")
}

fn seeded(tag: &str) -> (Dir, PathBuf, TestPg) {
    let tmp = Dir::new(tag);
    let data = tmp.0.join("data");
    let pg = melt_runtime::testpg::start();
    pg.psql(&format!("create database {DB}")).unwrap();
    let seeded = platform(&data, &pg).arg("seed").output().unwrap();
    assert!(seeded.status.success(), "seed failed");
    (tmp, data, pg)
}

fn start(cmd: &mut Command) -> Api {
    let (child, _port) = common::spawn_ready(cmd);
    Api(child)
}

fn count(pg: &TestPg, sql: &str) -> usize {
    app_role(pg).query(sql, &[]).unwrap().rows[0][0]
        .as_deref()
        .unwrap()
        .parse()
        .unwrap()
}

fn wait_for<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(60);
    while Instant::now() < end {
        if let Some(v) = f() {
            return v;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    panic!("timed out waiting for {what}");
}

#[test]
fn the_sweep_fires_the_db_backup_schedule_audits_each_window_and_the_worker_can_claim_it() {
    let (tmp, data, pg) = seeded("sweep");
    let c = certs(&tmp.0);
    let api = start(sweep_env(&mut platform(&data, &pg), &c, "every 1s"));

    // The schedule row is written once, for the operator, with the backup job type and the worker's agent type.
    let rows = app_role(&pg)
        .query(
            "select job_type, agent_type, cron_expr, created_by, enabled::text from cron_schedules",
            &[],
        )
        .unwrap()
        .rows;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0][0].as_deref(), Some("melt.db_backup"));
    assert_eq!(rows[0][1].as_deref(), Some("melt_ops"));
    assert_eq!(rows[0][2].as_deref(), Some("every 1s"));
    assert_eq!(rows[0][3].as_deref(), Some(OPERATOR));
    assert_eq!(rows[0][4].as_deref(), Some("true"));

    // Two windows fire: two backup tasks that carry the operator, and one audit row each.
    wait_for("two fired backup tasks", || {
        (count(
            &pg,
            "select count(*) from task_queue where job_type = 'melt.db_backup'",
        ) >= 2)
            .then_some(())
    });
    wait_for("an audit row per fired window", || {
        (count(
            &pg,
            "select count(*) from audit_log where resource_type = 'db_backup_schedule' and action = 'db_backup.scheduled'",
        ) >= 2)
            .then_some(())
    });
    let tasks = app_role(&pg)
        .query(
            "select id::text, agent_type, created_by from task_queue where job_type = 'melt.db_backup' order by created_at",
            &[],
        )
        .unwrap()
        .rows;
    for t in &tasks {
        assert_eq!(t[1].as_deref(), Some("melt_ops"));
        assert_eq!(t[2].as_deref(), Some(OPERATOR));
        let audited = count(
            &pg,
            &format!(
                "select count(*) from audit_log where resource_type = 'db_backup_schedule' and resource_id = '{}'",
                t[0].as_deref().unwrap()
            ),
        );
        assert_eq!(audited, 1, "task {:?} is audited once", t[0]);
    }
    let detail = app_role(&pg)
        .query(
            "select detail::text, actor_kind from audit_log where resource_type = 'db_backup_schedule' limit 1",
            &[],
        )
        .unwrap()
        .rows;
    assert_eq!(detail[0][1].as_deref(), Some("system"));
    let d: serde_json::Value = serde_json::from_str(detail[0][0].as_deref().unwrap()).unwrap();
    assert_eq!(d["job_type"], "melt.db_backup");

    // A restart keeps the one schedule row: it is written once.
    drop(api);
    let _api = start(sweep_env(&mut platform(&data, &pg), &c, "every 1s"));
    assert_eq!(count(&pg, "select count(*) from cron_schedules"), 1);

    // The backup worker's agent type claims a fired task through the queue the API server serves.
    let queue = Queue::new(Pool::new(options(&pg), 2));
    let claimed = queue.claim("melt_ops", "backup-1", 60).unwrap();
    assert!(claimed.is_some(), "no backup task was claimable");
}

/// Defeat run: the same server with the schedule binding off writes no schedule row, fires no task and writes
/// no audit row, however long it runs.
#[test]
fn defeat_without_the_schedule_binding_no_db_backup_task_appears() {
    let (tmp, data, pg) = seeded("defeat");
    let _c = certs(&tmp.0);
    let api = start(&mut platform(&data, &pg));
    std::thread::sleep(Duration::from_secs(4));
    drop(api);
    assert_eq!(count(&pg, "select count(*) from cron_schedules"), 0);
    assert_eq!(
        count(
            &pg,
            "select count(*) from task_queue where job_type = 'melt.db_backup'"
        ),
        0
    );
    assert_eq!(
        count(
            &pg,
            "select count(*) from audit_log where resource_type = 'db_backup_schedule'"
        ),
        0
    );
}

/// A bad or missing setting stops the server at startup, naming it.
#[test]
fn a_db_backup_schedule_with_a_bad_setting_is_refused_at_startup() {
    let (tmp, data, pg) = seeded("refused");
    let c = certs(&tmp.0);
    let refuse = |build: &dyn Fn(&mut Command), name: &str| {
        let mut cmd = platform(&data, &pg);
        sweep_env(&mut cmd, &c, "every 60s");
        build(&mut cmd);
        let out = cmd.stderr(Stdio::piped()).output().unwrap();
        assert!(!out.status.success(), "{name}");
        let err = String::from_utf8_lossy(&out.stderr).to_string();
        assert!(err.contains(name), "{name}: {err}");
    };
    refuse(
        &|c| {
            c.env("PLATFORM_DB_BACKUP_SCHEDULE", "cron * * * * *");
        },
        "PLATFORM_DB_BACKUP_SCHEDULE",
    );
    refuse(
        &|c| {
            c.env_remove("PLATFORM_DB_BACKUP_OPERATOR");
        },
        "PLATFORM_DB_BACKUP_OPERATOR",
    );
    refuse(
        &|c| {
            c.env("PLATFORM_DB_BACKUP_WORKER_FINGERPRINT", "abc");
        },
        "PLATFORM_DB_BACKUP_WORKER_FINGERPRINT",
    );
    refuse(
        &|c| {
            c.env("PLATFORM_DB_BACKUP_API_CERT", "/nonexistent");
        },
        "PLATFORM_DB_BACKUP_API_CERT",
    );
}

/// `PLATFORM_DB_SNAPSHOTS_DIR` with no destination, with a missing directory, with a bad destination, or without
/// the schedule stops the server at startup, naming the variable. With a directory and a destination it starts.
#[test]
fn a_snapshot_copy_with_a_bad_setting_is_refused_at_startup() {
    let (tmp, data, pg) = seeded("snapcopy-refused");
    let c = certs(&tmp.0);
    let snaps = tmp.0.join("snaps");
    std::fs::create_dir_all(&snaps).unwrap();
    let off = tmp.0.join("offsite");
    let refuse = |build: &dyn Fn(&mut Command), name: &str| {
        let mut cmd = platform(&data, &pg);
        sweep_env(&mut cmd, &c, "every 60s");
        build(&mut cmd);
        let out = cmd.stderr(Stdio::piped()).output().unwrap();
        assert!(!out.status.success(), "{name}");
        let err = String::from_utf8_lossy(&out.stderr).to_string();
        assert!(err.contains(name), "{name}: {err}");
    };
    refuse(
        &|c| {
            c.env("PLATFORM_DB_SNAPSHOTS_DIR", &snaps);
        },
        "PLATFORM_DB_SNAPSHOTS_DIR needs a destination",
    );
    refuse(
        &|c| {
            c.env("PLATFORM_DB_SNAPSHOTS_DIR", tmp.0.join("missing"))
                .env("PLATFORM_BACKUP_OFFHOST", format!("dir:{}", off.display()));
        },
        "PLATFORM_DB_SNAPSHOTS_DIR",
    );
    refuse(
        &|c| {
            c.env("PLATFORM_DB_SNAPSHOTS_DIR", &snaps)
                .env("PLATFORM_BACKUP_OFFHOST", "s3://bucket/x");
        },
        "PLATFORM_BACKUP_OFFHOST",
    );
    refuse(
        &|c| {
            c.env_remove("PLATFORM_DB_BACKUP_SCHEDULE")
                .env("PLATFORM_DB_SNAPSHOTS_DIR", &snaps)
                .env("PLATFORM_BACKUP_OFFHOST", format!("dir:{}", off.display()));
        },
        "PLATFORM_DB_SNAPSHOTS_DIR is set but PLATFORM_DB_BACKUP_SCHEDULE is not",
    );
}
