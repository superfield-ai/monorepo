//! The scheduled backup against real Postgres: a `cron_schedules` row fires the task, the handler dumps the database
//! with the image's own `pg_dump`, checks it, restores it into a scratch database, and the retention keeps the
//! newest backups and every snapshot before a migration.
//!
//! The tool runner plays the native provider: it runs each tool the snapshot code asks for as a plain process from
//! the pinned Postgres image (`testpg::server_programs`), pointed at the shared test cluster instead of the database
//! service's egress name, with the snapshot volume's target mapped to the host directory. Everything else is the
//! code a native deploy runs. Evidence class: ADVISORY (developer-host rootless Postgres).

use super::*;
use crate::deploy::snapshot::{scratch_name, valid_label, KIND_PRE_MIGRATION, TARGET};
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
    password: String,
    /// Cut the dump short right after `pg_dump` wrote it: its header and table of contents still read back, and
    /// its data does not restore.
    corrupt: bool,
    seen: Mutex<Vec<String>>,
}

impl NativeTools for PgTools {
    fn run(
        &self,
        command: Vec<String>,
        _env: Vec<(String, String)>,
        what: &str,
    ) -> Result<(), String> {
        let mut args: Vec<String> = Vec::new();
        let mut it = command[1..].iter();
        while let Some(a) = it.next() {
            if a == "-h" {
                // The tool reaches the database by its egress name: the test cluster here.
                assert_eq!(it.next().map(String::as_str), Some("db"), "{command:?}");
                args.extend(["-h".into(), self.host.clone()]);
            } else if let Some(rest) = a.strip_prefix(&format!("{TARGET}/")) {
                args.push(self.snaps.join(rest).display().to_string());
            } else {
                args.push(a.clone());
            }
        }
        let mut cmd = Command::new(&command[0]);
        cmd.args(&args).env("PGPASSWORD", &self.password);
        for (k, v) in &programs().env {
            cmd.env(k, v);
        }
        let out = cmd
            .output()
            .map_err(|e| format!("{what}: cannot run {}: {e}", command[0]))?;
        self.seen.lock().unwrap().push(what.to_string());
        if !out.status.success() {
            return Err(format!(
                "{what} ended with {:?}: {}",
                out.status.code(),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        if what == "pg_dump" && self.corrupt {
            let dump = PathBuf::from(&args[args.iter().position(|a| a == "-f").unwrap() + 1]);
            let len = fs::metadata(&dump).unwrap().len();
            let f = fs::OpenOptions::new().write(true).open(&dump).unwrap();
            f.set_len(len * 3 / 4).unwrap();
        }
        Ok(())
    }

    fn db_healthy(&self) -> Result<bool, String> {
        Ok(true)
    }
}

/// A database with data, a queue database, and a native spec whose snapshot section names the database.
struct Env {
    dir: PathBuf,
    data: TestDb,
    queue_db: TestDb,
    keep: u64,
}

impl Env {
    fn new(tag: &str, keep: u64) -> Env {
        let dir = std::env::temp_dir().join(format!("mbk-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("melt")).unwrap();
        fs::create_dir_all(dir.join("snaps")).unwrap();
        fs::write(dir.join("fastenv.token"), "job-token\n").unwrap();
        // A cluster of these tests' own. Other tests of this binary create roles on the default shared cluster
        // (scheduler_wiring, scheduler_real_recovery), and a shared cluster refuses databases once it holds any. A
        // distinct `cluster_roles` list is a distinct cluster, and these tests create no role on it.
        let pg = testpg::shared_image(testpg::IMAGE, &["melt_backup_tests"]);
        fs::write(dir.join("pg_pw"), &pg.password).unwrap();
        let data = pg.database();
        // Enough rows that the data section is most of the dump, so cutting its last quarter cuts data only.
        data.connect()
            .batch_execute(
                "create table t (id int primary key, v text not null);
                 insert into t select i, md5(i::text) || md5((i * 7)::text) from generate_series(1, 5000) i;",
            )
            .unwrap();
        let queue_db = pg.database();
        apply(&mut queue_db.connect()).unwrap();
        Env {
            dir,
            data,
            queue_db,
            keep,
        }
    }

    fn snaps(&self) -> PathBuf {
        self.dir.join("snaps")
    }

    fn spec(&self) -> Spec {
        let d = self.dir.display();
        let bin = programs().bin_dir.display();
        let (port, db, keep) = (self.data.port(), &self.data.name, self.keep);
        Spec::parse(&format!(
            "release: r1\nprovider: fastenv\ntier: grant\nfastenv: {{socket: {d}/fastenv.sock, token_file: {d}/fastenv.token, deployment: nr}}\nsnapshot: {{service: db, before: migrate, pg_bin: {bin}, timeout_secs: 120, volume: snaps, volume_dir: {d}/snaps, port: {port}, user: postgres, database: {db}, password_secret: pg_pw, keep_backups: {keep}}}\nruntime:\n  root: {d}/melt\n  cgroup: /sys/fs/cgroup/melt\njobs:\n  - name: migrate\n    image: registry.example/app:1@{DIGEST}\n    entrypoint: [/migrate]\n    profile: native-service\n    after: [db]\nservices:\n  - name: db\n    image: registry.example/db:1@{DIGEST}\n    entrypoint: [/db]\n    profile: native-service\n    secrets: {{pg_pw: {d}/pg_pw}}\n    health: {{kind: http, port: 9100, path: /healthz}}\n"
        ))
        .unwrap()
    }

    fn tools(&self, corrupt: bool) -> PgTools {
        PgTools {
            snaps: self.snaps(),
            host: self.data.host().to_string(),
            password: self.data.password().to_string(),
            corrupt,
            seen: Mutex::new(Vec::new()),
        }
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
            .data
            .connect()
            .query(
                "select count(*)::text from pg_database where datname = $1",
                &[Some(name)],
            )
            .unwrap();
        r.rows[0][0].as_deref() == Some("1")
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
    let text = |extra: &str| {
        format!("release: r1\nruntime:\n  root: /var/lib/melt\n  cgroup: /sys/fs/cgroup/melt\nsnapshot: {{service: db, before: seed, pg_bin: /usr/lib/postgresql/16/bin{extra}}}\njobs:\n  - name: seed\n    image: registry.example/app:1@{DIGEST}\n    after: [db]\nservices:\n  - name: db\n    image: registry.example/db:1@{DIGEST}\n    network: host\n    secrets: {{pg_pw: /srv/pg_pw}}\n    health: {{kind: pg, port: 5432, user: app_admin, database: app, password_secret: pg_pw}}\n")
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
    assert_eq!(
        record["restored_into"],
        json!(scratch_name(&env.data.name, &label))
    );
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
        !env.database_exists(&scratch_name(&env.data.name, &label)),
        "the scratch database was left behind"
    );
    let dir = env.snaps().join(&label);
    for left in [".pgpass", "verify.sql", "verify_drop.sql"] {
        assert!(!dir.join(left).exists(), "{left} was left behind");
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
