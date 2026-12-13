//! The scheduled backup against real Postgres: a `cron_schedules` row fires the task, the handler dumps the database
//! with the image's own `pg_dump`, checks it, restores it into a scratch database, and the retention keeps the
//! newest backups and every snapshot before a migration.
//!
//! The tool runner plays the native provider: it runs each tool the snapshot code asks for as a plain process from
//! the pinned Postgres image (`testpg::server_programs`), pointed at the shared test cluster instead of the database
//! service's egress name, with the snapshot volume's target mapped to the host directory. Everything else is the
//! code a native deploy runs. Evidence class: ADVISORY (developer-host rootless Postgres).
//!
//! The snapshot goes through the admin role's CCSD brokers (feature `melt-native-snapshot-through-brokers`, ccsd
//! ADR 0013, step 12): the spec names `broker_volume`, whose directory holds one listening socket per broker, bound
//! by the test in place of `ccsd-pg-broker`. The tool runner checks that each tool dials `/run/pg-brokers` on the
//! socket of the broker for the database it names, then plays that broker: it logs in to the test cluster with the
//! cluster's own login, as the broker logs in with the password CCSD holds. No password, `.pgpass` file or secret
//! is in the spec or written by the code under test. A broker serves one fixed scratch database, `melt_verify`, so
//! the tests that check a backup are serialized (`VERIFY`).

use super::*;
use crate::deploy::snapshot::{
    valid_label, BROKERS_TARGET, BROKER_SCRATCH, KIND_PRE_MIGRATION, TARGET,
};
use melt_queue::schedules::{NewSchedule, DB_BACKUP_JOB_TYPE};
use melt_queue::{apply, NewTask, Queue};
use melt_runtime::testpg::{self, ServerPrograms, TestDb};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Mutex, OnceLock};

const DIGEST: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000001";
/// 2026-11-04T00:00:00Z, a multiple of 300.
const T0: i64 = 1_793_750_400;
const AGENT: &str = "melt_ops";
/// The socket numbers of the admin role's brokers in the broker volume: main, maintenance, staging, scratch.
const BROKERS: [u16; 4] = [6581, 6582, 6583, 6584];
/// The socket of the admin role's broker on the second database, `snapshot: databases:` (feature
/// `melt-snapshot-covers-several-databases`).
const OTHER_BROKER: u16 = 6585;

/// A test switch of the tool runner: fail the program named here when it reaches the database named here, by its
/// `-d` or by the dump of that database it reads (`<label>/databases/<name>/dump`).
type Fail = Option<(&'static str, String)>;

/// One backup check at a time on the cluster: every check restores into the one scratch database `melt_verify`.
static VERIFY: Mutex<()> = Mutex::new(());

fn programs() -> &'static ServerPrograms {
    static P: OnceLock<ServerPrograms> = OnceLock::new();
    P.get_or_init(|| {
        testpg::server_programs(testpg::IMAGE)
            .unwrap_or_else(|e| panic!("the Postgres programs of the pinned image: {e}"))
    })
}

/// The native provider's tool runner, played by plain processes against the shared test cluster.
struct PgTools {
    snaps: PathBuf,
    host: String,
    port: u16,
    /// Each broker's socket number and the one database it serves.
    brokers: Vec<(u16, String)>,
    /// The container cluster's login, from [`TestDb::client_env`].
    client_env: Vec<(&'static str, String)>,
    /// Cut the dump short right after `pg_dump` wrote it: its header and table of contents still read back, and
    /// its data does not restore.
    corrupt: bool,
    fail: Fail,
    seen: Mutex<Vec<String>>,
}

impl NativeTools for PgTools {
    fn run(
        &self,
        command: Vec<String>,
        _env: Vec<(String, String)>,
        what: &str,
    ) -> Result<(), String> {
        let r = run_real_tool(
            &self.snaps,
            (&self.host, self.port, &self.brokers),
            &self.client_env,
            &command,
            what,
            self.corrupt,
            self.fail.as_ref().map(|(p, d)| (*p, d.as_str())),
        );
        if r.is_ok() || !r.as_ref().unwrap_err().contains("cannot run") {
            self.seen.lock().unwrap().push(what.to_string());
        }
        r
    }

    fn db_healthy(&self) -> Result<bool, String> {
        Ok(true)
    }
}

/// Run one snapshot tool the snapshot code asks for as a plain process of the pinned Postgres image, with the
/// snapshot volume's target mapped to `snaps`. `cluster` is the test cluster's host and port, and each broker's
/// socket and database: a tool must dial the broker volume on the socket of the broker for the database it names,
/// and this runner then plays that broker, pointing it at the test cluster. `corrupt` cuts a dump short right after
/// `pg_dump` wrote it.
fn run_real_tool(
    snaps: &std::path::Path,
    cluster: (&str, u16, &[(u16, String)]),
    client_env: &[(&'static str, String)],
    command: &[String],
    what: &str,
    corrupt: bool,
    fail: Option<(&str, &str)>,
) -> Result<(), String> {
    let (host, port, brokers) = cluster;
    let flag = |f: &str| {
        command
            .iter()
            .position(|a| a == f)
            .map(|i| command[i + 1].clone())
    };
    if let Some((program, database)) = fail {
        let reaches = flag("-d").as_deref() == Some(database)
            || command
                .iter()
                .any(|a| a.contains(&format!("/databases/{database}/")));
        if command[0].rsplit('/').next() == Some(program) && reaches {
            return Err(format!(
                "{what} ended with Some(1): the test switch failed {program} for database {database}"
            ));
        }
    }
    let mut args: Vec<String> = Vec::new();
    let mut it = command[1..].iter();
    while let Some(a) = it.next() {
        if a == "-h" {
            // The tool reaches the database only through the broker volume, mounted read-only.
            assert_eq!(
                it.next().map(String::as_str),
                Some(BROKERS_TARGET),
                "{command:?}"
            );
            args.extend(["-h".into(), host.to_string()]);
        } else if a == "-p" {
            // The socket of the broker for the one database the tool names. The broker reaches the test cluster.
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
    // The broker's login, which this runner plays, comes from the container helper. `host` is the test cluster's
    // container, never a host Postgres. The tool itself was given no password.
    cmd.args(&args).envs(client_env.iter().map(|(k, v)| (k, v)));
    for (k, v) in &programs().env {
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
        let len = fs::metadata(&dump).unwrap().len();
        let f = fs::OpenOptions::new().write(true).open(&dump).unwrap();
        f.set_len(len * 3 / 4).unwrap();
    }
    Ok(())
}

/// A database with data, a queue database, and a native spec whose snapshot section names the database.
struct Env {
    dir: PathBuf,
    pg: &'static testpg::SharedPg,
    data: TestDb,
    /// The second database, which `snapshot: databases:` names, when the test covers two.
    other: Option<TestDb>,
    queue_db: TestDb,
    keep: u64,
    /// The brokers' listening sockets in the broker volume, held for the test's life.
    _brokers: Vec<std::os::unix::net::UnixListener>,
    _verify: std::sync::MutexGuard<'static, ()>,
}

impl Env {
    fn new(tag: &str, keep: u64) -> Env {
        Env::with(tag, keep, false)
    }

    /// An env whose snapshot also names a second database, `snapshot: databases: [{name, socket}]`, holding rows of
    /// its own in a table of its own.
    fn two(tag: &str, keep: u64) -> Env {
        Env::with(tag, keep, true)
    }

    fn with(tag: &str, keep: u64, two: bool) -> Env {
        let dir = std::env::temp_dir().join(format!("mbk-{}-{tag}", std::process::id()));
        let verify = VERIFY.lock().unwrap_or_else(|p| p.into_inner());
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("melt")).unwrap();
        fs::create_dir_all(dir.join("snaps")).unwrap();
        fs::create_dir_all(dir.join("pgb")).unwrap();
        fs::write(dir.join("fastenv.token"), "job-token\n").unwrap();
        let brokers = BROKERS
            .iter()
            .chain(two.then_some(&OTHER_BROKER))
            .map(|s| {
                std::os::unix::net::UnixListener::bind(
                    dir.join("pgb").join(format!(".s.PGSQL.{s}")),
                )
                .unwrap()
            })
            .collect();
        // A cluster of these tests' own. Other tests of this binary create roles on the default shared cluster
        // (scheduler_wiring, scheduler_real_recovery), and a shared cluster refuses databases once it holds any. A
        // distinct `cluster_roles` list is a distinct cluster, and these tests create no role on it.
        let pg = testpg::shared_image(testpg::IMAGE, &["melt_backup_tests"]);
        let data = pg.database();
        // Enough rows that the data section is most of the dump, so cutting its last quarter cuts data only.
        data.connect()
            .batch_execute(
                "create table t (id int primary key, v text not null);
                 insert into t select i, md5(i::text) || md5((i * 7)::text) from generate_series(1, 5000) i;",
            )
            .unwrap();
        let other = two.then(|| {
            let other = pg.database();
            other
                .connect()
                .batch_execute(
                    "create table audit (n int primary key, what text not null);
                     insert into audit select i, 'audit row ' || i from generate_series(1, 300) i;",
                )
                .unwrap();
            other
        });
        let queue_db = pg.database();
        apply(&mut queue_db.connect()).unwrap();
        Env {
            dir,
            pg,
            data,
            other,
            queue_db,
            keep,
            _brokers: brokers,
            _verify: verify,
        }
    }

    fn snaps(&self) -> PathBuf {
        self.dir.join("snaps")
    }

    fn spec(&self) -> Spec {
        Spec::parse(&self.spec_text()).unwrap()
    }

    fn spec_text(&self) -> String {
        let d = self.dir.display();
        let bin = programs().bin_dir.display();
        let (db, keep) = (&self.data.name, self.keep);
        let [m, t, s, v] = BROKERS;
        let databases = match &self.other {
            Some(o) => format!(
                ", databases: [{{name: {}, socket: {OTHER_BROKER}}}]",
                o.name
            ),
            None => String::new(),
        };
        format!(
            "release: r1\nprovider: fastenv\ntier: grant\nfastenv: {{socket: {d}/fastenv.sock, token_file: {d}/fastenv.token, deployment: nr}}\nsnapshot: {{service: db, before: migrate, pg_bin: {bin}, timeout_secs: 120, volume: snaps, volume_dir: {d}/snaps, user: postgres, database: {db}, broker_volume: {{volume: pgb, volume_dir: {d}/pgb, main: {m}, maintenance: {t}, staging: {s}, scratch: {v}}}, keep_backups: {keep}{databases}}}\nruntime:\n  root: {d}/melt\n  cgroup: /sys/fs/cgroup/melt\njobs:\n  - name: migrate\n    image: registry.example/app:1@{DIGEST}\n    entrypoint: [/migrate]\n    profile: native-service\n    limits: {{cpu_millis: 500, disk_mb: 256}}\n    after: [db]\nservices:\n  - name: db\n    image: registry.example/db:1@{DIGEST}\n    entrypoint: [/db]\n    profile: native-service\n    limits: {{cpu_millis: 500, disk_mb: 256}}\n    health: {{kind: http, port: 9100, path: /healthz}}\n"
        )
    }

    fn tools(&self, corrupt: bool) -> PgTools {
        self.failing(corrupt, None)
    }

    fn failing(&self, corrupt: bool, fail: Fail) -> PgTools {
        PgTools {
            snaps: self.snaps(),
            host: self.data.host().to_string(),
            port: self.data.port(),
            brokers: self.brokers(),
            client_env: self.data.client_env(),
            corrupt,
            fail,
            seen: Mutex::new(Vec::new()),
        }
    }

    /// Each broker's socket and the one database it serves.
    fn brokers(&self) -> Vec<(u16, String)> {
        let [m, t, s, v] = BROKERS;
        vec![
            (m, self.data.name.clone()),
            (t, "template1".into()),
            (s, "melt_restore".into()),
            (v, BROKER_SCRATCH.into()),
        ]
        .into_iter()
        .chain(self.other.as_ref().map(|o| (OTHER_BROKER, o.name.clone())))
        .collect()
    }

    fn queue(&self) -> Queue {
        Queue::new(melt_pg::Pool::new(self.queue_db.options(), 4))
    }

    /// The labels of the snapshots on disk, sorted.
    fn labels(&self) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(self.snaps())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_dir())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    fn record(&self, label: &str) -> Value {
        serde_json::from_str(
            &fs::read_to_string(self.snaps().join(label).join("snapshot.json")).unwrap(),
        )
        .unwrap()
    }

    fn log(&self) -> Vec<Value> {
        fs::read_to_string(self.snaps().join(BACKUP_LOG))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn database_exists(&self, name: &str) -> bool {
        let r = self
            .queue_db
            .connect()
            .query(
                "select count(*)::text from pg_database where datname = $1",
                &[Some(name)],
            )
            .unwrap();
        r.rows[0][0].as_deref() == Some("1")
    }

    /// The databases a restore builds that are left on the cluster: `melt_restore` and `melt_restore_<n>`.
    fn staging_left(&self) -> Vec<String> {
        let r = self
            .queue_db
            .connect()
            .batch_execute(
                "select datname from pg_database where datname = 'melt_restore' or datname ~ '^melt_restore_[0-9]+$' order by 1",
            )
            .unwrap();
        r.rows.iter().filter_map(|row| row[0].clone()).collect()
    }

    /// What one database holds: each table of `public` with its row count and a hash of its rows. A database that
    /// does not exist reads as `None`.
    fn holds(&self, name: &str) -> Option<String> {
        if !self.database_exists(name) {
            return None;
        }
        let mut opts = self.data.options();
        opts.database = name.to_string();
        let mut c = melt_pg::Connection::connect(&opts).unwrap();
        let tables = c
            .batch_execute(
                "select table_name from information_schema.tables where table_schema = 'public' order by 1",
            )
            .unwrap();
        let mut out = Vec::new();
        for t in tables.rows.iter().filter_map(|r| r[0].clone()) {
            let r = c
                .batch_execute(&format!(
                    "select count(*)::text || ':' || md5(coalesce(string_agg(x::text, ',' order by x::text), '')) from {t} x"
                ))
                .unwrap();
            out.push(format!("{t}={}", r.rows[0][0].clone().unwrap_or_default()));
        }
        Some(out.join(";"))
    }

    /// The second database's name.
    fn other(&self) -> &str {
        &self.other.as_ref().expect("an env of two databases").name
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// A backup schedule written by an operator at `T0 - 1`, so its first window is `T0`.
fn schedule(q: &Queue) -> String {
    let payload = json!({});
    q.create_schedule(
        &NewSchedule {
            created_by: "operator-a",
            agent_type: AGENT,
            job_type: DB_BACKUP_JOB_TYPE,
            payload_template: &payload,
            cron_expr: "every 300s",
            timezone: "UTC",
        },
        T0 - 1,
    )
    .unwrap()
}

/// Sweep at `now`, claim the one task it fired, and hand it to the worker's handler.
fn fire_and_handle<T: NativeTools + Send + Sync>(
    q: &Queue,
    now: i64,
    handler: &BackupHandler<T>,
) -> (melt_queue::Claimed, Outcome) {
    let tick = q.sweep_schedules(now).unwrap();
    assert_eq!(tick.fired.len(), 1, "{tick:?}");
    assert!(tick.fired[0].task_id.is_some());
    let c = q
        .claim(AGENT, "backup-worker", 300)
        .unwrap()
        .expect("the fired task");
    assert_eq!(c.job_type, DB_BACKUP_JOB_TYPE);
    let task = Task {
        id: c.id.clone(),
        job_type: c.job_type.clone(),
        payload: c.payload.clone(),
        idempotency_key: c.idempotency_key.clone(),
        attempt: c.attempt,
        max_attempts: c.max_attempts,
        token: c.token.clone(),
        traceparent: c.traceparent.clone(),
    };
    q.start(&c.id, &c.token).unwrap();
    let outcome = handler.handle(&task);
    (c, outcome)
}

/// Report a finished task as the worker loop does.
fn finish(q: &Queue, c: &melt_queue::Claimed) {
    q.submitting(&c.id, &c.token).unwrap();
    q.complete(&c.id, &c.token).unwrap();
}

#[test]
fn the_backup_job_type_is_the_one_the_queue_names() {
    assert_eq!(BACKUP_JOB_TYPE, DB_BACKUP_JOB_TYPE);
}

#[test]
fn keep_backups_defaults_to_seven_and_is_bounded() {
    // Through the admin role's brokers: a snapshot of a password_secret health check is refused by name (feature
    // `melt-snapshot-password-secret-refused-and-grant-run`).
    let text = |extra: &str| {
        format!("release: r1\nruntime:\n  root: /var/lib/melt\n  cgroup: /sys/fs/cgroup/melt\nsnapshot: {{service: db, before: seed, pg_bin: /usr/lib/postgresql/16/bin, brokers: {{maintenance: {{endpoint: /srv/ccsd/m, socket: 11}}, staging: {{endpoint: /srv/ccsd/s, socket: 12}}, scratch: {{endpoint: /srv/ccsd/v, socket: 13}}}}{extra}}}\njobs:\n  - name: seed\n    image: registry.example/app:1@{DIGEST}\n    after: [db]\nservices:\n  - name: db\n    image: registry.example/db:1@{DIGEST}\n    network: host\n    health: {{kind: pg, port: 5432, user: app_admin, database: app, broker: {{endpoint: /srv/ccsd/h, socket: 10}}}}\n")
    };
    let s = Spec::parse(&text("")).unwrap();
    assert_eq!(s.snapshot.unwrap().keep_backups, 7);
    let s = Spec::parse(&text(", keep_backups: 3")).unwrap();
    assert_eq!(s.snapshot.unwrap().keep_backups, 3);
    for bad in [
        ", keep_backups: 0",
        ", keep_backups: 1001",
        ", keep_backups: x",
    ] {
        assert!(Spec::parse(&text(bad)).is_err(), "{bad}");
    }
}

/// Scheduler test: a cron row fires the task, and a verified labeled snapshot appears.
#[test]
fn a_cron_row_fires_the_backup_task_and_a_verified_labeled_snapshot_appears() {
    let env = Env::new("fire", 7);
    let q = env.queue();
    schedule(&q);
    let handler = BackupHandler::new(env.spec(), env.tools(false));
    let (c, outcome) = fire_and_handle(&q, T0, &handler);
    let Outcome::Done(label) = outcome else {
        panic!("the backup failed: {outcome:?}");
    };
    finish(&q, &c);
    let label = String::from_utf8(label).unwrap();
    assert!(
        label.starts_with("r1-backup-") && valid_label(&label),
        "{label}"
    );
    assert_eq!(env.labels(), std::slice::from_ref(&label));
    let record = env.record(&label);
    assert_eq!(record["kind"], KIND_BACKUP);
    assert_eq!(record["service"], "db");
    assert_eq!(record["database"], json!(env.data.name));
    assert_eq!(record["restored_into"], json!(BROKER_SCRATCH));
    // The same code as the snapshot before a migration: dump, read back, then the backup's restore check.
    assert_eq!(
        *handler.tools.seen.lock().unwrap(),
        [
            "pg_dump",
            "pg_restore --list",
            "verify: create scratch",
            "verify: pg_restore",
            "verify: drop scratch",
        ]
    );
    assert!(
        !env.database_exists(BROKER_SCRATCH),
        "the scratch database was left behind"
    );
    let dir = env.snaps().join(&label);
    for left in [".pgpass", "verify.sql", "verify_drop.sql"] {
        assert!(!dir.join(left).exists(), "{left} was left behind");
    }
    // Through the brokers no password file was written anywhere: not in the label, the volumes or the runtime root.
    let mut stack = vec![env.dir.clone()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap().flatten() {
            assert_ne!(e.file_name(), ".pgpass", "{}", e.path().display());
            if e.file_type().unwrap().is_dir() {
                stack.push(e.path());
            }
        }
    }
    let log = env.log();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0]["outcome"], "taken");
    assert_eq!(log[0]["label"], json!(label));
    // The snapshot restores the way any labeled snapshot does: the dump matches its record.
    assert!(snapshot::checked_for_test(&env.spec(), &label).is_ok());
}

/// A dump that does not restore fails the backup: no label is kept, the failure is recorded and the task goes dead,
/// which the dead-task alert counts. Other work and the next window run on.
#[test]
fn a_corrupt_dump_fails_the_backup_which_is_recorded_alerts_and_blocks_nothing() {
    let env = Env::new("corrupt", 7);
    let q = env.queue();
    schedule(&q);
    let handler = BackupHandler::new(env.spec(), env.tools(true));
    let (c, outcome) = fire_and_handle(&q, T0, &handler);
    let Outcome::Terminal(error) = outcome else {
        panic!("a corrupt dump was kept as a backup: {outcome:?}");
    };
    assert!(
        error.contains("does not restore into a scratch database"),
        "{error}"
    );
    assert!(
        env.labels().is_empty(),
        "a failed backup left {:?}",
        env.labels()
    );
    let log = env.log();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0]["outcome"], "failed");
    assert_eq!(log[0]["error"], json!(error));
    // The worker reports a terminal outcome as a terminal failure: the task is dead and the alert counts it.
    assert!(q.fail(&c.id, &c.token, &error, true).unwrap());
    assert_eq!(
        q.dead_counts().unwrap(),
        [(AGENT.to_string(), DB_BACKUP_JOB_TYPE.to_string(), 1)]
    );
    // Nothing waits on it: another task of the same agent type is claimed and finished.
    let p = json!({});
    q.enqueue(&NewTask::new(AGENT, "other.work", &p, "k-1"))
        .unwrap();
    let other = q
        .claim(AGENT, "backup-worker", 60)
        .unwrap()
        .expect("other work");
    assert_eq!(other.job_type, "other.work");
    q.start(&other.id, &other.token).unwrap();
    finish(&q, &other);
    // The next window fires and, with a sound dump, is taken.
    let next = BackupHandler::new(env.spec(), env.tools(false));
    let (c, outcome) = fire_and_handle(&q, T0 + 300, &next);
    assert!(matches!(outcome, Outcome::Done(_)), "{outcome:?}");
    finish(&q, &c);
    assert_eq!(env.labels().len(), 1);
}

/// Defeat run: skip the restore check and corrupt the dump. The backup is then kept, so the corrupt-dump test's
/// assertion fails without the check.
#[test]
fn defeat_a_backup_without_the_restore_check_keeps_a_corrupt_dump() {
    let env = Env::new("defeatverify", 7);
    let tools = env.tools(true);
    let r = run_with(
        &Tools::Native(&tools),
        &env.spec(),
        Defeat {
            skip_verify: true,
            ..Defeat::default()
        },
    );
    let b = r.expect("without the check the corrupt dump is a backup");
    assert_eq!(env.labels(), std::slice::from_ref(&b.label));
    assert!(!tools
        .seen
        .lock()
        .unwrap()
        .iter()
        .any(|w| w.starts_with("verify")));
}

/// A tool runner that counts the tool jobs in flight. Each run holds its slot a while before the real tool, so two
/// backups that overlap are seen to.
struct Overlap {
    inner: PgTools,
    now: std::sync::atomic::AtomicUsize,
    most: std::sync::atomic::AtomicUsize,
}

impl NativeTools for Overlap {
    fn run(
        &self,
        command: Vec<String>,
        env: Vec<(String, String)>,
        what: &str,
    ) -> Result<(), String> {
        use std::sync::atomic::Ordering::SeqCst;
        let n = self.now.fetch_add(1, SeqCst) + 1;
        self.most.fetch_max(n, SeqCst);
        std::thread::sleep(std::time::Duration::from_millis(500));
        let r = self.inner.run(command, env, what);
        self.now.fetch_sub(1, SeqCst);
        r
    }

    fn db_healthy(&self) -> Result<bool, String> {
        self.inner.db_healthy()
    }
}

/// Two backup tasks handed to one worker's handler, the second while the first still runs, as a window fired during a
/// backup. The second starts 1.2 s after the first, so its label (to the second) is not the first one's: the first's
/// tools hold their slot 500 ms each, so it still runs then. The most tool jobs that were in flight together, and
/// each task's outcome.
fn two_windows_at_once(tag: &str, defeat: Defeat) -> (usize, [Outcome; 2]) {
    let env = Env::new(tag, 7);
    let handler = BackupHandler {
        defeat,
        ..BackupHandler::new(
            env.spec(),
            Overlap {
                inner: env.tools(false),
                now: Default::default(),
                most: Default::default(),
            },
        )
    };
    let task = |id: &str| Task {
        id: id.into(),
        job_type: BACKUP_JOB_TYPE.into(),
        payload: json!({}),
        idempotency_key: id.into(),
        attempt: 1,
        max_attempts: 1,
        token: format!("token-{id}"),
        traceparent: None,
    };
    let outcomes = std::thread::scope(|s| {
        let a = s.spawn(|| handler.handle(&task("first")));
        let b = s.spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(1200));
            handler.handle(&task("second"))
        });
        [a.join().unwrap(), b.join().unwrap()]
    });
    let most = handler.tools.most.load(std::sync::atomic::Ordering::SeqCst);
    (most, outcomes)
}

/// The worker runs several tasks at once, and every backup of a spec starts its tools as one provider job and checks
/// its dump in one scratch database. A second backup waits for the one in progress, and both are verified backups.
#[test]
fn a_backup_fired_while_one_runs_waits_for_it_and_both_complete() {
    let (most, outcomes) = two_windows_at_once("overlap", Defeat::default());
    assert_eq!(most, 1, "two backups ran their tool jobs at once");
    for o in &outcomes {
        assert!(matches!(o, Outcome::Done(_)), "{outcomes:?}");
    }
}

/// Defeat run: with the handler letting a second backup run alongside, their tool jobs overlap.
#[test]
fn defeat_a_handler_that_runs_backups_concurrently_overlaps_their_tool_jobs() {
    let (most, _) = two_windows_at_once(
        "overlapdefeat",
        Defeat {
            run_concurrently: true,
            ..Defeat::default()
        },
    );
    assert!(most >= 2, "the defeat ran no tool jobs at once: {most}");
}

/// Take a snapshot before a migration, then `n` backups with `defeat`. Returns the pre-migration label and the
/// backup labels in the order they were taken.
fn premigration_then_backups(env: &Env, n: usize, defeat: Defeat) -> (String, Vec<String>) {
    let spec = env.spec();
    let tools = env.tools(false);
    let pre = snapshot::take(&Tools::Native(&tools), &spec, "migrate").unwrap();
    assert_eq!(env.record(&pre)["kind"], KIND_PRE_MIGRATION);
    let backups = (0..n)
        .map(|_| {
            run_with(&Tools::Native(&tools), &spec, defeat)
                .unwrap()
                .label
        })
        .collect();
    (pre, backups)
}

/// Retention test: after N+2 runs exactly N backups remain, the newest, and the snapshot before a migration survives.
#[test]
fn retention_keeps_the_newest_n_backups_and_never_a_pre_migration_snapshot() {
    let env = Env::new("retain", 2);
    let (pre, backups) = premigration_then_backups(&env, 4, Defeat::default());
    let mut want = vec![pre.clone(), backups[2].clone(), backups[3].clone()];
    want.sort();
    assert_eq!(env.labels(), want);
    let log = env.log();
    assert_eq!(log.len(), 4);
    assert_eq!(log[2]["removed"], json!([backups[0]]));
    assert_eq!(log[3]["removed"], json!([backups[1]]));
    assert!(env.snaps().join(&pre).join("snapshot.json").exists());
}

/// Defeat run: a retention that ignores the label's kind counts the snapshot before a migration as a backup and
/// removes it, so the retention test's assertion fails.
#[test]
fn defeat_a_retention_that_ignores_the_kind_removes_the_pre_migration_snapshot() {
    let env = Env::new("defeatretain", 2);
    let (pre, _) = premigration_then_backups(
        &env,
        4,
        Defeat {
            ignore_kind: true,
            ..Defeat::default()
        },
    );
    assert!(
        !env.labels().contains(&pre),
        "the defeat kept the pre-migration snapshot: {:?}",
        env.labels()
    );
}

// ---- hosting: the worker loop and the API server's sweep (feature melt-scheduled-backup-hosting-and-native) ----

/// What one hosted run left: the backup task's row and the labels on disk.
struct HostedRun {
    status: String,
    last_error: Option<String>,
    created_by: Option<String>,
    /// Tasks in the queue while the sweep's clock was still before the first window.
    tasks_before_window: usize,
    report: melt_worker::worker::Report,
}

fn backup_task(env: &Env) -> Option<(String, Option<String>, Option<String>)> {
    let r = env
        .queue_db
        .connect()
        .query(
            "select status, last_error, created_by from task_queue where job_type = $1",
            &[Some(DB_BACKUP_JOB_TYPE)],
        )
        .unwrap();
    r.rows
        .first()
        .map(|row| (row[0].clone().unwrap(), row[1].clone(), row[2].clone()))
}

/// A deploy's two processes with nothing of a test in their path: the API server bound with its schedule sweep on
/// a fixed clock, and the worker loop the worker process runs, over authenticated QUIC, hosting the handlers
/// `backup_handlers` gives it. The clock starts before the first window and is then advanced past one period.
fn hosted_run(env: &Env, defeat: HostDefeat) -> HostedRun {
    use crate::scheduler_wiring::tests::Pki;
    use melt_queue::api::{WorkerApiHandler, WorkerApiServer, WorkerBinding};
    // SCOUT(orphan-code-keep-or-delete-decisions) EDIT: decision pending: a melt-worker delete forces this use to change (see the melt-worker line in Cargo.toml).
    use melt_worker::{QuicWorkerApi, Shutdown, WorkerConfig, WorkerScope};
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    const TENANT: &str = "tenant_a";
    const WORKER: &str = "backup-1";
    const INC: &str = "inc-1";
    let queue = Arc::new(env.queue());
    schedule(&queue);
    let now = Arc::new(AtomicI64::new(T0 - 1));
    let clock = {
        let now = Arc::clone(&now);
        Arc::new(move || now.load(Ordering::SeqCst))
    };
    let api_handler = WorkerApiHandler::new(Arc::clone(&queue));
    let pki = Pki::new();
    let (server_id, worker_id) = (pki.issue("api"), pki.issue("backup-worker"));
    let server = WorkerApiServer::bind_with_schedule_sweep(
        "127.0.0.1:0".parse().unwrap(),
        &server_id,
        &pki.trust(),
        Arc::clone(&api_handler),
        Duration::from_millis(100),
        clock,
    )
    .unwrap();
    assert!(server.hosts_schedule_sweep());
    api_handler.enroll_worker(
        worker_id.fingerprint(),
        WorkerBinding {
            tenant: TENANT.into(),
            agent_type: AGENT.into(),
            worker_id: WORKER.into(),
            incarnation: INC.into(),
        },
    );
    let api = QuicWorkerApi::connect(
        server.local_addr(),
        "localhost",
        &worker_id,
        &pki.trust(),
        WorkerScope {
            tenant: TENANT.into(),
            agent_type: AGENT.into(),
            worker_id: WORKER.into(),
            incarnation: INC.into(),
        },
    )
    .unwrap();
    let cfg = WorkerConfig {
        agent_type: AGENT.into(),
        worker_id: WORKER.into(),
        max_concurrent: 1,
        claim_secs: 300,
        drain_secs: 10,
        poll_ms: 100,
        incarnation: Some(INC.into()),
        report_ms: 200,
    };
    let handlers = backup_handlers(env.spec(), env.tools(false), defeat);
    let stop = Shutdown::new();
    let worker = {
        let stop = stop.clone();
        std::thread::spawn(move || host(cfg, Arc::new(api), handlers, &stop))
    };
    // Several sweeps at a clock before the window fire nothing.
    std::thread::sleep(Duration::from_millis(500));
    let tasks_before_window = usize::from(backup_task(env).is_some());
    // Advance the clock past one period: the window at T0 is due, the next one is not.
    now.store(T0 - 1 + 300, Ordering::SeqCst);
    let end = Instant::now() + Duration::from_secs(180);
    let (status, last_error, created_by) = loop {
        if let Some(t) = backup_task(env) {
            if t.0 == "completed" || t.0 == "dead" {
                break t;
            }
        }
        assert!(
            Instant::now() < end,
            "the backup task never finished: {:?}",
            backup_task(env)
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    stop.trigger();
    let report = worker.join().unwrap();
    drop(server);
    HostedRun {
        status,
        last_error,
        created_by,
        tasks_before_window,
        report,
    }
}

/// End-to-end test: a backup schedule, the API server's own sweep and the real worker loop. Once the clock passes one
/// period, a verified labeled backup appears and the task completes, with no test code in the path.
#[test]
fn a_hosted_worker_and_the_api_server_sweep_take_a_scheduled_verified_backup() {
    let env = Env::new("hosted", 7);
    let run = hosted_run(&env, HostDefeat::default());
    assert_eq!(
        run.tasks_before_window, 0,
        "a window fired before it was due"
    );
    assert_eq!(run.status, "completed", "{:?}", run.last_error);
    assert_eq!(run.created_by.as_deref(), Some("operator-a"));
    assert!(run.report.registered, "{:?}", run.report);
    assert_eq!(run.report.completed, 1, "{:?}", run.report);
    let labels = env.labels();
    assert_eq!(labels.len(), 1, "{labels:?}");
    let label = &labels[0];
    assert!(label.starts_with("r1-backup-"), "{label}");
    let record = env.record(label);
    assert_eq!(record["kind"], KIND_BACKUP);
    assert_eq!(record["restored_into"], json!(BROKER_SCRATCH));
    assert!(!env.database_exists(BROKER_SCRATCH));
    assert!(snapshot::checked_for_test(&env.spec(), label).is_ok());
    let log = env.log();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0]["outcome"], "taken");
}

/// Defeat run: a worker that does not host the backup handler. The fired task goes dead naming its job type and no
/// backup appears, so the end-to-end test's assertions fail without the registration.
#[test]
fn defeat_a_worker_without_the_backup_handler_takes_no_backup() {
    let env = Env::new("hostdefeat", 7);
    let run = hosted_run(
        &env,
        HostDefeat {
            unregister_backup: true,
        },
    );
    assert_eq!(run.status, "dead");
    assert!(
        run.last_error
            .as_deref()
            .is_some_and(|e| e.contains("no handler for job type melt.db_backup")),
        "{:?}",
        run.last_error
    );
    assert!(env.labels().is_empty(), "{:?}", env.labels());
    assert!(env.log().is_empty());
}

// ---- melt deploy backup on a native spec ----

/// The native provider for `melt deploy backup`: the fixture provider served on the spec's socket, with an operator
/// thread that ends the migration job and runs each snapshot tool job's command as a real process of the pinned
/// Postgres image against the test cluster. It returns what the tool jobs ran, in order.
fn native_provider(
    env: &Env,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> (
    melt_runtime::native_job_fixture::FixtureProvider,
    std::sync::Arc<Mutex<Vec<String>>>,
) {
    let (p, seen, _) = native_provider_failing(env, stop);
    (p, seen)
}

/// [`native_provider`], with a switch the test sets to fail one tool job for one database ([`Fail`]).
#[allow(clippy::type_complexity)]
fn native_provider_failing(
    env: &Env,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> (
    melt_runtime::native_job_fixture::FixtureProvider,
    std::sync::Arc<Mutex<Vec<String>>>,
    std::sync::Arc<Mutex<Fail>>,
) {
    use melt_runtime::native_job_fixture::{serve, FixtureProvider};
    use std::collections::HashMap;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;
    let provider = FixtureProvider::new();
    provider.set_relay(&[], &[("hc", 9100, &["/healthz"])]);
    provider.set_egress(&["db"]);
    // Each tool job after the first is a replace of the one before, as on the real server.
    provider.offer_replace(true);
    provider.set_volume_root(&env.dir);
    serve(&env.dir.join("fastenv.sock"), Arc::new(provider.clone())).unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let fail: Arc<Mutex<Fail>> = Arc::new(Mutex::new(None));
    let (p, snaps, log, switch) = (
        provider.clone(),
        env.snaps(),
        Arc::clone(&seen),
        Arc::clone(&fail),
    );
    let (host, port, brokers, client_env) = (
        env.data.host().to_string(),
        env.data.port(),
        env.brokers(),
        env.data.client_env(),
    );
    std::thread::spawn(move || {
        let mut ended: HashMap<String, usize> = HashMap::new();
        while !stop.load(Ordering::SeqCst) {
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
                assert_eq!(
                    spec["volumes"],
                    json!([
                        {"name": "snaps", "path": TARGET, "read_only": false},
                        {"name": "pgb", "path": BROKERS_TARGET, "read_only": true},
                    ])
                );
                let program = cmd[0].rsplit('/').next().unwrap().to_string();
                let fail = switch.lock().unwrap().clone();
                let r = run_real_tool(
                    &snaps,
                    (&host, port, &brokers),
                    &client_env,
                    &cmd,
                    &program,
                    false,
                    fail.as_ref().map(|(p, d)| (*p, d.as_str())),
                );
                log.lock().unwrap().push(format!(
                    "{program}: {}",
                    if r.is_ok() { "ok" } else { "failed" }
                ));
                p.finish("db-snapshot", if r.is_ok() { 0 } else { 1 });
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    });
    (provider, seen, fail)
}

/// Native test: `melt deploy backup` on a native fixture spec, deployed first, takes a verified labeled backup with
/// provider jobs as its tools.
#[test]
fn melt_deploy_backup_on_a_native_spec_takes_a_verified_backup() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    let env = Env::new("native", 7);
    let stop = Arc::new(AtomicBool::new(false));
    let (_provider, seen) = native_provider(&env, Arc::clone(&stop));
    let path = env.dir.join("spec.yaml");
    fs::write(&path, env.spec_text()).unwrap();
    let deployed = crate::native_deploy::deploy(&env.spec()).unwrap();
    assert_eq!(deployed.code, 0, "{:?}", deployed.lines);
    let before: Vec<String> = env.labels();
    seen.lock().unwrap().clear();

    let (code, text) =
        crate::deploy::cli(&["backup".to_string(), path.display().to_string()]).unwrap();
    stop.store(true, Ordering::SeqCst);
    assert_eq!(code, 0, "{text}");
    let new: Vec<String> = env
        .labels()
        .into_iter()
        .filter(|l| !before.contains(l))
        .collect();
    assert_eq!(new.len(), 1, "{new:?} {text}");
    let label = &new[0];
    assert!(label.starts_with("r1-backup-"), "{label}");
    assert!(
        text.contains(&format!(
            "backup {label}: taken, and restored into a scratch database"
        )),
        "{text}"
    );
    let record = env.record(label);
    assert_eq!(record["kind"], KIND_BACKUP);
    assert_eq!(record["restored_into"], json!(BROKER_SCRATCH));
    assert!(!env.database_exists(BROKER_SCRATCH));
    assert!(snapshot::checked_for_test(&env.spec(), label).is_ok());
    // Each tool ran as its own provider job: dump, read back, then the restore check into a scratch database.
    assert_eq!(
        *seen.lock().unwrap(),
        [
            "pg_dump: ok",
            "pg_restore: ok",
            "psql: ok",
            "pg_restore: ok",
            "psql: ok"
        ]
    );
    // The snapshot taken before the migration is still there.
    assert!(before
        .iter()
        .any(|l| env.record(l)["kind"] == KIND_PRE_MIGRATION));
}

/// Defeat run: without the native branch `melt deploy backup` refuses the native spec, and no backup appears, so the
/// native test fails.
#[test]
fn defeat_without_the_native_branch_a_native_spec_is_refused_and_no_backup_appears() {
    let env = Env::new("nativedefeat", 7);
    let Err(e) = cli_with(
        &env.spec(),
        CliDefeat {
            refuse_native: true,
        },
    ) else {
        panic!("the defeat still backed up the native spec");
    };
    assert!(e.contains("runs on the legacy launcher"), "{e}");
    assert!(env.labels().is_empty(), "{:?}", env.labels());
}

// ---- a snapshot of several databases (feature melt-snapshot-covers-several-databases) ----

/// The sha256 of a file, as the record keeps it.
fn sha256_of(path: &std::path::Path) -> String {
    use sha2::{Digest as _, Sha256};
    crate::deploy::hex(&Sha256::digest(fs::read(path).unwrap()))
}

/// A native env of two databases, deployed through the fixture provider, with `spec.yaml` written. Returns the
/// spec's path, the stop flag, the tool jobs' log and the failure switch.
#[allow(clippy::type_complexity)]
fn deployed_two(
    env: &Env,
) -> (
    PathBuf,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
    std::sync::Arc<Mutex<Vec<String>>>,
    std::sync::Arc<Mutex<Fail>>,
    melt_runtime::native_job_fixture::FixtureProvider,
) {
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    let stop = Arc::new(AtomicBool::new(false));
    let (provider, seen, fail) = native_provider_failing(env, Arc::clone(&stop));
    let path = env.dir.join("spec.yaml");
    fs::write(&path, env.spec_text()).unwrap();
    let deployed = crate::native_deploy::deploy(&env.spec()).unwrap();
    assert_eq!(deployed.code, 0, "{:?}", deployed.lines);
    (path, stop, seen, fail, provider)
}

/// `melt deploy <verb> <spec> [args]`, as the command line runs it.
fn melt_deploy(verb: &str, path: &std::path::Path, rest: &[&str]) -> Result<(i32, String), String> {
    let mut args = vec![verb.to_string(), path.display().to_string()];
    args.extend(rest.iter().map(|a| a.to_string()));
    crate::deploy::cli(&args)
}

/// The backup labels on disk that are not in `before`.
fn new_labels(env: &Env, before: &[String]) -> Vec<String> {
    env.labels()
        .into_iter()
        .filter(|l| !before.contains(l))
        .collect()
}

/// Criterion 1: a native spec whose snapshot names database A and `databases: [B]`. `melt deploy backup` writes one
/// label whose record lists A and B, each with a dump whose sha256 matches. Both databases are dropped, and
/// `melt deploy restore` brings each back with exactly its own rows.
#[test]
fn a_backup_and_its_restore_cover_every_database_the_snapshot_names() {
    use std::sync::atomic::Ordering;
    let env = Env::two("several", 7);
    let (a, b) = (env.data.name.clone(), env.other().to_string());
    let (path, stop, _seen, _fail, _provider) = deployed_two(&env);
    let held = (env.holds(&a).unwrap(), env.holds(&b).unwrap());
    assert!(held.0.starts_with("t=5000:"), "{}", held.0);
    assert!(held.1.starts_with("audit=300:"), "{}", held.1);
    let before = env.labels();

    let (code, text) = melt_deploy("backup", &path, &[]).unwrap();
    assert_eq!(code, 0, "{text}");
    let new = new_labels(&env, &before);
    assert_eq!(new.len(), 1, "{new:?} {text}");
    let label = &new[0];
    for d in [&a, &b] {
        assert!(
            text.contains(&format!(
                "backup {label}: database {d}: taken, and restored into a scratch database that was dropped again"
            )),
            "{text}"
        );
    }
    let record = env.record(label);
    assert_eq!(record["database"], json!(a));
    let listed = record["databases"].as_array().expect("a databases list");
    let names: Vec<&str> = listed
        .iter()
        .map(|e| e["database"].as_str().unwrap())
        .collect();
    assert_eq!(names, [a.as_str(), b.as_str()]);
    let dir = env.snaps().join(label);
    assert_eq!(listed[0]["dump"], "dump");
    assert_eq!(listed[1]["dump"], json!(format!("databases/{b}/dump")));
    for e in listed {
        let dump = dir.join(e["dump"].as_str().unwrap());
        assert!(fs::read(&dump).unwrap().starts_with(b"PGDMP"));
        assert_eq!(e["dump_sha256"], json!(sha256_of(&dump)), "{e}");
        assert_eq!(e["dump_bytes"], json!(fs::metadata(&dump).unwrap().len()));
    }
    // The top-level fields stay the snapshot's own database's, so a reader of a one-database record still reads it.
    assert_eq!(record["dump_sha256"], listed[0]["dump_sha256"]);
    assert!(!env.database_exists(BROKER_SCRATCH));

    for d in [&a, &b] {
        env.pg
            .psql(&format!("drop database \"{d}\" with (force)"))
            .unwrap();
        assert!(!env.database_exists(d));
    }
    let (code, text) = melt_deploy("restore", &path, &[label]).unwrap();
    stop.store(true, Ordering::SeqCst);
    assert_eq!(code, 0, "{text}");
    for d in [&a, &b] {
        assert!(
            text.contains(&format!("database {d} is back at snapshot {label}")),
            "{text}"
        );
    }
    // Each database holds exactly its own rows again: A only `t`, B only `audit`.
    assert_eq!((env.holds(&a).unwrap(), env.holds(&b).unwrap()), held);
    assert_eq!(env.staging_left(), Vec::<String>::new());
}

/// Criterion 2: a pg_dump that fails for B fails the whole backup. It exits 1 naming B, leaves no label directory,
/// appends `outcome: failed` naming B, and the retention removes nothing.
#[test]
fn a_failed_dump_of_one_database_fails_the_whole_backup_and_keeps_no_label() {
    use std::sync::atomic::Ordering;
    let env = Env::two("faildump", 1);
    let b = env.other().to_string();
    let (path, stop, _seen, fail, _provider) = deployed_two(&env);
    // One backup kept: a backup that was taken would make the retention (keep 1) remove it.
    let (code, text) = melt_deploy("backup", &path, &[]).unwrap();
    assert_eq!(code, 0, "{text}");
    let before = env.labels();

    *fail.lock().unwrap() = Some(("pg_dump", b.clone()));
    let (code, text) = melt_deploy("backup", &path, &[]).unwrap();
    stop.store(true, Ordering::SeqCst);
    assert_eq!(code, 1, "{text}");
    assert!(text.contains(&format!("database {b}")), "{text}");
    assert_eq!(
        env.labels(),
        before,
        "a failed backup left or removed a label"
    );
    let last = env.log().pop().unwrap();
    assert_eq!(last["outcome"], "failed", "{last}");
    assert!(
        last["error"]
            .as_str()
            .unwrap()
            .contains(&format!("database {b}")),
        "{last}"
    );
    assert!(last.get("removed").is_none(), "{last}");
}

/// Criterion 3: a pg_restore that fails for B leaves A and B as they were, and leaves no database the restore built.
#[test]
fn a_failed_restore_of_one_database_leaves_every_database_as_it_was() {
    use std::sync::atomic::Ordering;
    let env = Env::two("failrestore", 7);
    let (a, b) = (env.data.name.clone(), env.other().to_string());
    let (path, stop, _seen, fail, _provider) = deployed_two(&env);
    let before = env.labels();
    let (code, text) = melt_deploy("backup", &path, &[]).unwrap();
    assert_eq!(code, 0, "{text}");
    let label = new_labels(&env, &before).pop().unwrap();
    // Rows written after the backup, which a whole restore would remove.
    env.data
        .connect()
        .batch_execute("insert into t values (100001, 'after the backup')")
        .unwrap();
    env.other
        .as_ref()
        .unwrap()
        .connect()
        .batch_execute("insert into audit values (100001, 'after the backup')")
        .unwrap();
    let held = (env.holds(&a), env.holds(&b));

    *fail.lock().unwrap() = Some(("pg_restore", b.clone()));
    let (code, text) = melt_deploy("restore", &path, &[&label]).unwrap();
    stop.store(true, Ordering::SeqCst);
    assert_eq!(code, 1, "{text}");
    assert!(text.contains(&format!("database {b}")), "{text}");
    assert_eq!((env.holds(&a), env.holds(&b)), held);
    assert_eq!(env.staging_left(), Vec::<String>::new());
}

/// Criterion 4: a label whose record lists only A, against a spec naming A and B, is refused naming B, and a label
/// whose B dump has one changed byte is refused naming B's dump. Neither runs a tool, so no database is touched.
#[test]
fn a_label_that_does_not_cover_the_specs_databases_or_whose_dump_changed_is_refused() {
    let env = Env::two("refuse", 7);
    let (a, b) = (env.data.name.clone(), env.other().to_string());
    let two = env.spec();
    // The spec without `databases`: a label of A alone.
    let one = Spec::parse(&env.spec_text().replace(
        &format!(", databases: [{{name: {b}, socket: {OTHER_BROKER}}}]"),
        "",
    ))
    .unwrap();
    assert!(one.snapshot.as_ref().unwrap().databases.is_empty());
    let tools = env.tools(false);
    let only_a = run_with(&Tools::Native(&tools), &one, Defeat::default())
        .unwrap()
        .label;
    let tools = env.tools(false);
    let Err(e) = snapshot::restore_native(&two, &only_a, &tools) else {
        panic!("a label of A alone restored over A and B");
    };
    assert!(e.contains(&format!("does not cover database {b}")), "{e}");
    assert!(
        tools.seen.lock().unwrap().is_empty(),
        "a refusal ran a tool"
    );

    let both = run_with(&Tools::Native(&env.tools(false)), &two, Defeat::default())
        .unwrap()
        .label;
    let dump = env.snaps().join(&both).join(format!("databases/{b}/dump"));
    let mut bytes = fs::read(&dump).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0x01;
    fs::write(&dump, bytes).unwrap();
    let held = (env.holds(&a), env.holds(&b));
    let tools = env.tools(false);
    let Err(e) = snapshot::restore_native(&two, &both, &tools) else {
        panic!("a label with a changed dump restored");
    };
    assert!(
        e.contains("is damaged") && e.contains(&format!("databases/{b}/dump")),
        "{e}"
    );
    assert!(
        tools.seen.lock().unwrap().is_empty(),
        "a refusal ran a tool"
    );
    assert_eq!((env.holds(&a), env.holds(&b)), held);
}

/// Criterion 5: a label written before this feature, whose record has no `databases`, restores with a spec that
/// names no `databases`.
#[test]
fn a_label_with_no_databases_in_its_record_restores_with_a_spec_that_names_none() {
    let env = Env::new("oldlabel", 7);
    let a = env.data.name.clone();
    let spec = env.spec();
    let label = run_with(&Tools::Native(&env.tools(false)), &spec, Defeat::default())
        .unwrap()
        .label;
    // The record a one-database spec writes is the record written before several databases: no `databases`, and
    // the dump at `<label>/dump`.
    let record = env.record(&label);
    assert!(record.get("databases").is_none(), "{record}");
    assert!(env.snaps().join(&label).join("dump").exists());
    assert!(!env.snaps().join(&label).join("databases").exists());
    let held = env.holds(&a);
    env.data
        .connect()
        .batch_execute("delete from t where id <= 10")
        .unwrap();
    assert_ne!(env.holds(&a), held);
    let tools = env.tools(false);
    let r = snapshot::restore_native(&spec, &label, &tools).unwrap();
    assert_eq!(r.code, 0, "{:?}", r.lines);
    assert_eq!(
        r.lines.last().unwrap(),
        &format!("database {a} is back at snapshot {label}. A rollback of images and configuration is separate: run melt deploy with the release that matches it")
    );
    assert_eq!(env.holds(&a), held);
    // Built and swapped as before: one prepare, one pg_restore, one swap.
    assert_eq!(
        *tools.seen.lock().unwrap(),
        ["restore: prepare", "restore: pg_restore", "restore: swap"]
    );
}

/// Defeat run: dump only the snapshot's own database, as before `snapshot: databases:`. The label then lists A alone,
/// so the first criterion's assertions fail: B has no record entry, no dump, and its restore is refused by name.
#[test]
fn defeat_a_snapshot_of_only_its_own_database_leaves_the_second_out() {
    let env = Env::two("defeatseveral", 7);
    let (a, b) = (env.data.name.clone(), env.other().to_string());
    let spec = env.spec();
    let tools = env.tools(false);
    snapshot::DUMP_ONLY_OWN.with(|d| d.set(true));
    let r = run_with(&Tools::Native(&tools), &spec, Defeat::default());
    snapshot::DUMP_ONLY_OWN.with(|d| d.set(false));
    let label = r.unwrap().label;
    let record = env.record(&label);
    let names: Vec<&str> = record["databases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["database"].as_str().unwrap())
        .collect();
    assert_eq!(names, [a.as_str()], "the defeat still covered {b}");
    assert!(!env
        .snaps()
        .join(&label)
        .join(format!("databases/{b}/dump"))
        .exists());
    let Err(e) = snapshot::restore_native(&spec, &label, &env.tools(false)) else {
        panic!("the defeat's label restored over A and B");
    };
    assert!(e.contains(&format!("does not cover database {b}")), "{e}");
}
