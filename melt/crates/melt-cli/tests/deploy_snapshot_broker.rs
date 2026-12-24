//! The snapshot before a migration and its restore go through the admin role's CCSD Postgres brokers (feature
//! `melt-snapshot-through-ccsd-broker`, ccsd ADR 0013, step 10; `docs/design/deploy.md`, "Snapshot before a
//! migration").
//!
//! Real parts: the pinned Postgres image (`testpg::IMAGE`) run by `melt deploy` as a process on the unprivileged tier,
//! as an ordinary user; CCSD core behind its real daemon socket and the real CCSD Postgres broker in this test process
//! (`tests/support_ccsd`). CCSD holds the admin password as the broker entry `/melt/db/postgres`. `initdb` gets only
//! its SCRAM verifier, as in `deploy_admin_verifier.rs`. A broker serves one role on one database, so the admin role
//! has one broker per database the snapshot's tools touch: the health check's on `postgres` (the dump), and the
//! snapshot's own on `template1` and `melt_restore` (the restore). The seed job reaches `postgres` through a broker of
//! its own. The password is never in a file the deploy, the snapshot, CCSD or a broker wrote, and no `.pgpass` file is
//! written. The test process stands in for the administrator: it imports the admin password and starts the brokers.
//! One UID plays administrator, broker and deployer, the development host's limit, as in `deploy_db_broker.rs`.
//!
//! The defeat run writes the `.pgpass` file the password path writes, into the snapshot's directory, and the same
//! no-secret scan then fails.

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
/// The numbers in the brokers' socket names. No TCP port is opened for any of them.
const HEALTH: u16 = 6581;
const MAINTENANCE: u16 = 6582;
const STAGING: u16 = 6583;
const SEED: u16 = 6584;
const SCRATCH: u16 = 6585;
/// The admin role's broker on the second database, `audit` (feature `melt-snapshot-covers-several-databases`).
const AUDIT: u16 = 6586;

/// The seed of the first release: the schema and a row.
const SEED_V1: &str = "q -c \"create table if not exists kept (v text primary key); insert into kept values ('by v1') on conflict do nothing\"";

/// The first release's seed, and a second database `audit` on the same server.
const SEED_TWO: &str = "q -c \"create table if not exists kept (v text primary key); insert into kept values ('by v1') on conflict do nothing\" && q -c \"create database audit\"";

/// A migration that changes the schema and the rows, commits, and then fails.
const SEED_FAILING: &str = "q -c \"alter table kept add column extra int; create table added_by_v2 (x int); insert into kept values ('by v2')\" && exit 3";

/// One host: CCSD holding the admin password, the admin role's brokers, and a deploy directory.
struct Host {
    dir: PathBuf,
    ccsd: TestCcsd,
    /// The health check's broker, on `postgres`: the dump goes through it.
    health: Dir,
    /// On `template1`.
    maintenance: Dir,
    /// On `melt_restore`.
    staging: Dir,
    /// The seed job's own broker, on `postgres`.
    seed: Dir,
    /// On `melt_verify`: a backup's check restores into it.
    scratch: Dir,
    /// On `audit`, the second database a snapshot of two covers.
    audit: Dir,
    /// Renew the brokers' sessions for as long as the host lives.
    _renew: Vec<KeepAlive>,
    port: u16,
    password: String,
}

fn runs_dir() -> PathBuf {
    let home = std::env::var_os("HOME").expect("HOME");
    PathBuf::from(home)
        .join("tmp")
        .join("melt-deploy-snap-broker")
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

fn free_port() -> u16 {
    TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Every file under `dir` named `.pgpass`.
fn pgpass_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let Ok(t) = e.file_type() else { continue };
            if t.is_dir() {
                stack.push(e.path());
            } else if e.file_name() == ".pgpass" {
                out.push(e.path());
            }
        }
    }
    out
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
        // The administrator puts the admin password in CCSD before the first deploy: a Tier 1 vault entry of the
        // Postgres provider, owned by the UID that deploys.
        let mut raw = [0u8; 32];
        getrandom::fill(&mut raw).unwrap();
        let password = URL_SAFE_NO_PAD.encode(raw);
        let mut client =
            melt_cred::ccsd::CcsdClient::connect(&ccsd.socket, Duration::from_secs(10)).unwrap();
        client.vault_init().unwrap();
        let mut client =
            melt_cred::ccsd::CcsdClient::connect(&ccsd.socket, Duration::from_secs(10)).unwrap();
        client
            .vault_import(me(), ADMIN_PATH, 1, PROVIDER, password.as_bytes())
            .unwrap();
        // One broker per database, each under a session of its own, as CCSD's daemon starts one per workload.
        let mut renew = Vec::new();
        let mut serve = |tag: &str, number: u16, database: &str| {
            let endpoint = Dir::new(tag);
            let mut incarnation = [0u8; 16];
            getrandom::fill(&mut incarnation).unwrap();
            let session = ccsd.session(ADMIN_PATH, incarnation);
            ccsd.broker(
                &endpoint.0,
                number,
                (session, incarnation),
                (ADMIN_PATH, "postgres", database),
            );
            renew.push(ccsd.keep_alive(session, incarnation));
            endpoint
        };
        let health = serve("hc", HEALTH, "postgres");
        let maintenance = serve("mt", MAINTENANCE, "template1");
        let staging = serve("st", STAGING, "melt_restore");
        let seed = serve("sd", SEED, "postgres");
        let scratch = serve("vf", SCRATCH, "melt_verify");
        let audit = serve("au", AUDIT, "audit");
        Host {
            dir,
            ccsd,
            health,
            maintenance,
            staging,
            seed,
            scratch,
            audit,
            _renew: renew,
            port,
            password,
        }
    }

    fn layout(&self) -> String {
        let store = melt_runtime::testpg::ensure_image().unwrap_or_else(|e| {
            panic!("the deploy test needs the pinned Postgres image in the melt image store, and could not get it: {e}")
        });
        format!("    layout: {}\n", store.display())
    }

    /// The guarded deploy: `initdb` from CCSD's verifier, `postgres` with a `pg` health check through the admin
    /// role's broker, a `seed` job after it that runs `seed_sh` (where `q` is psql through the seed's broker), and
    /// an `app` service after the seed. `app_tag` changes the app, so the jobs run. The snapshot names the brokers.
    fn spec(&self, seed_sh: &str, app_tag: &str) -> String {
        self.spec_with(seed_sh, app_tag, false)
    }

    /// [`Host::spec`], and with `scratch` the snapshot also names the scratch broker a backup's check needs.
    fn spec_with(&self, seed_sh: &str, app_tag: &str, scratch: bool) -> String {
        self.spec_full(seed_sh, app_tag, scratch, false)
    }

    /// [`Host::spec_with`], and with `two` the snapshot also covers `audit` through its own broker
    /// (`snapshot: databases:`).
    fn spec_full(&self, seed_sh: &str, app_tag: &str, scratch: bool, two: bool) -> String {
        let scratch = if scratch {
            format!(
                ", scratch: {{endpoint: {}, socket: {SCRATCH}}}",
                self.scratch.0.display()
            )
        } else {
            String::new()
        };
        let databases = if two {
            format!(
                ", databases: [{{name: audit, broker: {{endpoint: {}, socket: {AUDIT}}}}}]",
                self.audit.0.display()
            )
        } else {
            String::new()
        };
        let image = melt_runtime::testpg::IMAGE;
        let layout = self.layout();
        let port = self.port;
        let script = format!(
            "q() {{ {BIN}/psql -X -v ON_ERROR_STOP=1 \"host=$MELT_DB_HOST port=$MELT_DB_PORT user=$MELT_DB_USER dbname=$MELT_DB_NAME\" \"$@\"; }}; until q -c 'select 1' >/dev/null; do sleep 0.2; done; {seed_sh}"
        )
        .replace('\'', "''");
        format!(
            "release: pg\n\
             runtime:\n  root: {root}\n  cgroup: /sys/fs/cgroup/melt\n\
             snapshot: {{service: postgres, before: seed, pg_bin: {BIN}, brokers: {{maintenance: {{endpoint: {mt}, socket: {MAINTENANCE}}}, staging: {{endpoint: {st}, socket: {STAGING}}}{scratch}}}{databases}}}\n\
             jobs:\n  - name: seed\n    image: {image}\n{layout}\
             \x20   entrypoint: [/bin/sh, -c]\n\
             \x20   args: ['{script}']\n\
             \x20   after: postgres\n\
             \x20   database: {{role: postgres, name: postgres, endpoint: {sd}, socket: {SEED}}}\n\
             \x20   timeout_secs: 300\n\
             \x20 - name: initdb\n    image: {image}\n{layout}\
             \x20   entrypoint: [/bin/sh, -c]\n\
             \x20   args: ['v=\"$MELT_PG_ADMIN_VERIFIER\"; unset MELT_PG_ADMIN_VERIFIER; printf %s \"$v\" | {BIN}/initdb -D {DATA} -U postgres --auth=scram-sha-256 -E UTF8 --locale=C --pwfile=/dev/stdin --no-sync']\n\
             \x20   scram_verifier: {{ccsd_socket: {sock}, path: {ADMIN_PATH}}}\n\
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
             \x20   health: {{kind: pg, port: {port}, user: postgres, database: postgres, broker: {{endpoint: {hc}, socket: {HEALTH}}}, timeout_ms: 20000, deadline_secs: 120}}\n\
             \x20 - name: app\n    image: {image}\n{layout}\
             \x20   entrypoint: [/bin/sleep]\n\
             \x20   args: ['10000{app_tag}']\n\
             \x20   after: seed\n\
             \x20   network: host\n\
             \x20   health: {{kind: tcp, port: {port}, deadline_secs: 60}}\n",
            root = self.dir.join("runtime").display(),
            sock = self.ccsd.socket.display(),
            hc = self.health.0.display(),
            mt = self.maintenance.0.display(),
            st = self.staging.0.display(),
            sd = self.seed.0.display(),
        )
    }

    fn melt(&self, args: &[&str], spec: Option<&str>) -> (i32, String) {
        let file = self.dir.join("deploy.yaml");
        if let Some(spec) = spec {
            fs::write(&file, spec).unwrap();
        }
        let mut cmd = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak());
        cmd.arg("deploy");
        if let Some((first, rest)) = args.split_first() {
            cmd.arg(first).arg(&file).args(rest);
        } else {
            cmd.arg(&file);
        }
        let out = cmd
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

    fn deploy(&self, seed_sh: &str, app_tag: &str) -> (i32, String) {
        self.melt(&[], Some(&self.spec(seed_sh, app_tag)))
    }

    /// A login through the health check's broker, with no password, and one query.
    fn sql(&self, q: &str) -> Result<String, String> {
        self.sql_through(&self.health, HEALTH, "postgres", q)
    }

    /// A login through the admin role's broker on `audit`, with no password, and one query.
    fn audit_sql(&self, q: &str) -> Result<String, String> {
        self.sql_through(&self.audit, AUDIT, "audit", q)
    }

    fn sql_through(
        &self,
        broker: &Dir,
        socket: u16,
        database: &str,
        q: &str,
    ) -> Result<String, String> {
        let mut c = Connection::connect(&ConnectOptions {
            host: broker.0.display().to_string(),
            port: socket,
            user: "postgres".into(),
            password: Redacted::new(String::new()),
            database: database.into(),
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

    /// Every column of every table in `public`, and every row of `kept`.
    fn state(&self) -> String {
        let schema = self.sql("select table_name || '.' || column_name || ':' || data_type from information_schema.columns where table_schema = 'public' order by 1").unwrap();
        let rows = self.sql("select v from kept order by v").unwrap();
        format!("schema:\n{schema}\nrows:\n{rows}")
    }

    fn log_lines(&self) -> Vec<serde_json::Value> {
        fs::read_to_string(self.dir.join("runtime/deploy/deployments.jsonl"))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    /// The no-secret scan: every file holding the admin password under the deploy directory (the spec, the runtime
    /// root with its snapshots, volumes and records), CCSD's store and every broker endpoint, and every `.pgpass`
    /// file under the deploy directory.
    fn no_secret_scan(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for d in [
            &self.dir,
            &self.ccsd.store.0,
            &self.health.0,
            &self.maintenance.0,
            &self.staging.0,
            &self.seed.0,
            &self.scratch.0,
            &self.audit.0,
        ] {
            out.extend(files_holding(d, self.password.as_bytes()));
        }
        for f in pgpass_files(&self.dir) {
            if !out.contains(&f) {
                out.push(f);
            }
        }
        out
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        stop_run(&self.dir);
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

/// The label `melt deploy` printed for the snapshot it took, if it took one.
fn label_in(out: &str) -> Option<String> {
    out.lines()
        .find(|l| l.starts_with("snapshot ") && l.contains(": taken before job"))
        .map(|l| l["snapshot ".len()..l.find(':').unwrap()].to_string())
}

/// Criteria 1 and 2: a snapshot before a guarded job, and the restore of it after a migration that failed, both go
/// through the admin role's brokers, one per database, and succeed. No password file and no `.pgpass` file is
/// written: the scan finds nothing under the deploy directory, CCSD's store or any broker's endpoint.
#[test]
fn a_snapshot_and_its_restore_go_through_ccsd_brokers_with_no_password_or_pgpass_file() {
    let h = Host::new("ok");
    let (code, out) = h.deploy(SEED_V1, "1");
    assert_eq!(code, 0, "{out}");
    let label = label_in(&out).unwrap_or_else(|| panic!("no snapshot in the run:\n{out}"));
    let at = |s: &str| {
        out.find(s)
            .unwrap_or_else(|| panic!("no {s:?} in the run:\n{out}"))
    };
    assert!(at("postgres: running") < at("snapshot "), "{out}");
    assert!(at("snapshot ") < at("job seed: done"), "{out}");
    let snap = h.dir.join("runtime/deploy/snapshots").join(&label);
    let record: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(snap.join("snapshot.json")).unwrap()).unwrap();
    assert_eq!(record["service"], "postgres");
    assert_eq!(record["database"], "postgres");
    assert_eq!(record["before_job"], "seed");
    assert!(fs::read(snap.join("dump")).unwrap().starts_with(b"PGDMP"));
    assert!(!h.dir.join("runtime/secrets").exists(), "no secret copied");
    assert_eq!(h.no_secret_scan(), Vec::<PathBuf>::new());

    // Rows written after the deploy, then a migration that changes the schema and fails.
    h.sql("insert into kept values ('row a'), ('row b')")
        .unwrap();
    let before = h.state();
    let (code, out) = h.deploy(SEED_FAILING, "2");
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("no service was changed"), "{out}");
    let label = label_in(&out).unwrap_or_else(|| panic!("no snapshot in the run:\n{out}"));
    assert_ne!(h.state(), before, "the failed migration changed the schema");

    // The restore builds melt_restore through its broker and swaps it in through template1's.
    let (code, rout) = h.melt(&["restore", &label], None);
    assert_eq!(code, 0, "{rout}");
    let restored = h.log_lines().pop().unwrap();
    assert_eq!(restored["outcome"], "restored", "{restored}");
    assert_eq!(restored["snapshot"], label.as_str(), "{restored}");
    assert_eq!(h.state(), before, "the database is back at the snapshot");

    assert!(!h.dir.join("runtime/secrets").exists(), "no secret copied");
    assert_eq!(h.no_secret_scan(), Vec::<PathBuf>::new());
    for text in [&out, &rout] {
        assert!(
            !text.contains(&h.password),
            "the run's output holds the password"
        );
    }
}

/// Defeat run: write the `.pgpass` file again, as the password path writes it, into the snapshot's directory. The
/// same no-secret scan then fails, so it is not blind to the file this feature stopped writing.
#[test]
fn defeat_run_writing_the_pgpass_file_again_fails_the_no_secret_scan() {
    let h = Host::new("defeat");
    let (code, out) = h.deploy(SEED_V1, "1");
    assert_eq!(code, 0, "{out}");
    let label = label_in(&out).unwrap_or_else(|| panic!("no snapshot in the run:\n{out}"));
    assert_eq!(h.no_secret_scan(), Vec::<PathBuf>::new());
    let pgpass = h
        .dir
        .join("runtime/deploy/snapshots")
        .join(&label)
        .join(".pgpass");
    fs::write(
        &pgpass,
        format!("127.0.0.1:{}:*:postgres:{}\n", h.port, h.password),
    )
    .unwrap();
    let found = h.no_secret_scan();
    assert!(
        found.contains(&pgpass),
        "the scan missed the .pgpass file: {found:?}"
    );
}

/// The last line of the backup log next to the labeled snapshots.
fn last_backup(h: &Host) -> serde_json::Value {
    let text = fs::read_to_string(h.dir.join("runtime/deploy/snapshots/backups.jsonl")).unwrap();
    serde_json::from_str(text.lines().last().unwrap()).unwrap()
}

/// Feature `melt-native-snapshot-and-init-host-through-brokers`, criterion 4: a legacy backup's check restores the
/// dump through the scratch broker on `melt_verify`, against real Postgres, and drops the scratch database again
/// through the broker on `template1`. No password file and no `.pgpass` file is written.
#[test]
fn a_legacy_backup_checks_its_dump_through_the_scratch_broker_against_real_postgres() {
    let h = Host::new("backup");
    let (code, out) = h.melt(&[], Some(&h.spec_with(SEED_V1, "1", true)));
    assert_eq!(code, 0, "{out}");
    h.sql("insert into kept values ('row a')").unwrap();

    let (code, bout) = h.melt(&["backup"], None);
    assert_eq!(code, 0, "{bout}");
    let line = bout
        .lines()
        .find(|l| {
            l.starts_with("backup ") && l.contains(": taken, and restored into a scratch database")
        })
        .unwrap_or_else(|| panic!("no backup in the run:\n{bout}"));
    let label = &line["backup ".len()..line.find(':').unwrap()];
    let record: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(
            h.dir
                .join("runtime/deploy/snapshots")
                .join(label)
                .join("snapshot.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(record["kind"], "backup", "{record}");
    assert_eq!(record["restored_into"], "melt_verify", "{record}");
    assert_eq!(last_backup(&h)["outcome"], "taken");
    // The check dropped its scratch database again, and the database itself is untouched.
    assert_eq!(
        h.sql("select count(*)::text from pg_database where datname = 'melt_verify'")
            .unwrap(),
        "0"
    );
    assert!(h.state().contains("row a"), "{}", h.state());

    assert!(!h.dir.join("runtime/secrets").exists(), "no secret copied");
    assert_eq!(h.no_secret_scan(), Vec::<PathBuf>::new());
    assert!(
        !bout.contains(&h.password),
        "the run's output holds the password"
    );
}

/// The same backup with no scratch broker in the spec is refused by name before anything is created: the check
/// never asks another broker for `melt_verify`, and the failed backup leaves no restorable label.
#[test]
fn a_legacy_backup_without_the_scratch_broker_is_refused_by_name() {
    let h = Host::new("backup-noscratch");
    let (code, out) = h.deploy(SEED_V1, "1");
    assert_eq!(code, 0, "{out}");
    let (code, bout) = h.melt(&["backup"], None);
    assert_eq!(code, 1, "{bout}");
    assert!(
        bout.contains("no broker of the snapshot serves the database melt_verify"),
        "{bout}"
    );
    let failed = last_backup(&h);
    assert_eq!(failed["outcome"], "failed", "{failed}");
    let restorable = fs::read_dir(h.dir.join("runtime/deploy/snapshots"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains("-backup-"))
        .any(|e| e.path().join("snapshot.json").exists());
    assert!(!restorable, "a failed backup left a restorable label");
    assert_eq!(
        h.sql("select count(*)::text from pg_database where datname = 'melt_verify'")
            .unwrap(),
        "0"
    );
    assert_eq!(h.no_secret_scan(), Vec::<PathBuf>::new());
}

/// Feature `melt-snapshot-covers-several-databases`, criterion 7: on the legacy launcher a backup and a restore of
/// two databases on one server, `postgres` and `audit`, go through the admin role's real CCSD brokers, one per
/// database, and succeed. No password file, `.pgpass` file or `PGPASSFILE` is written: the tool containers' environment
/// is empty, and the scan finds nothing under the deploy directory, CCSD's store or any broker's endpoint.
#[test]
fn a_backup_and_restore_of_two_databases_go_through_ccsd_brokers_with_no_password_or_pgpass_file() {
    let h = Host::new("two");
    // The first deploy creates `audit`. Its snapshot before the seed covers `postgres` alone, because `audit` does
    // not exist until the seed runs.
    let (code, out) = h.melt(&[], Some(&h.spec_full(SEED_TWO, "1", true, false)));
    assert_eq!(code, 0, "{out}");
    h.audit_sql("create table entries (n int primary key, what text not null); insert into entries select i, 'audit ' || i from generate_series(1, 50) i")
        .unwrap();
    h.sql("insert into kept values ('row a')").unwrap();
    let audit_rows = || {
        h.audit_sql("select count(*)::text || ':' || string_agg(what, ',' order by n) from entries")
            .unwrap()
    };
    let (state, audit) = (h.state(), audit_rows());

    let (code, bout) = h.melt(&["backup"], Some(&h.spec_full(SEED_TWO, "1", true, true)));
    assert_eq!(code, 0, "{bout}");
    let line = bout
        .lines()
        .find(|l| {
            l.starts_with("backup ")
                && l.contains(": database audit: taken, and restored into a scratch database")
        })
        .unwrap_or_else(|| panic!("no backup of audit in the run:\n{bout}"));
    let label = line["backup ".len()..line.find(':').unwrap()].to_string();
    assert!(
        bout.contains(&format!("backup {label}: database postgres: taken")),
        "{bout}"
    );
    let snap = h.dir.join("runtime/deploy/snapshots").join(&label);
    let record: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(snap.join("snapshot.json")).unwrap()).unwrap();
    let names: Vec<&str> = record["databases"]
        .as_array()
        .unwrap_or_else(|| panic!("no databases in {record}"))
        .iter()
        .map(|e| e["database"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["postgres", "audit"], "{record}");
    assert!(fs::read(snap.join("databases/audit/dump"))
        .unwrap()
        .starts_with(b"PGDMP"));
    assert_eq!(last_backup(&h)["outcome"], "taken");

    // Rows written after the backup, in both databases, which the restore removes.
    h.sql("insert into kept values ('row late')").unwrap();
    h.audit_sql("insert into entries values (51, 'late')")
        .unwrap();
    assert_ne!((h.state(), audit_rows()), (state.clone(), audit.clone()));
    let (code, rout) = h.melt(&["restore", &label], None);
    assert_eq!(code, 0, "{rout}");
    for d in ["postgres", "audit"] {
        assert!(
            rout.contains(&format!("database {d} is back at snapshot {label}")),
            "{rout}"
        );
    }
    assert_eq!((h.state(), audit_rows()), (state, audit));
    assert_eq!(
        h.sql("select count(*)::text from pg_database where datname ~ '^melt_(restore|verify)'")
            .unwrap(),
        "0"
    );

    assert!(!h.dir.join("runtime/secrets").exists(), "no secret copied");
    assert_eq!(h.no_secret_scan(), Vec::<PathBuf>::new());
    for text in [&out, &bout, &rout] {
        assert!(
            !text.contains(&h.password),
            "the run's output holds the password"
        );
        assert!(!text.contains("PGPASSFILE"), "{text}");
    }
}
