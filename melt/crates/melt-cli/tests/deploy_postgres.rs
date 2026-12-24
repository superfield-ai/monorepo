//! `melt deploy` runs the pinned Postgres image (`testpg::IMAGE`) as a plain-process workload on the unprivileged
//! tier, as an ordinary user, the way Platform runs with Postgres beside it (platform/docs/architecture.md, "Running
//! Platform on a host"). A one-shot `initdb` job (an entrypoint override) writes the cluster into the service's
//! persistent volume, and is skipped once the volume holds one. The `postgres` service (another entrypoint override)
//! runs on that volume on 127.0.0.1. The invoking uid has no entry in the image's own `/etc/passwd`, so the image's
//! `libnss_wrapper.so` supplies one, the same code `testpg` uses. A row written before a redeploy is read after it.
//! A `seed` job with `after: postgres` runs in the same deploy, once the server is healthy.
//! The defeat run swaps the persistent volume for a new, empty one, and the row is gone.
//!
//! The image is put in the user's melt image store by `melt_runtime::testpg::ensure_image` (from the node registry
//! when `FORGE_OCI_REGISTRY` is set, else from its own registry), and the spec imports it with `layout:`, so
//! `melt deploy` never pulls. A host that cannot get the image fails the test by name. Never skips.
//!
//! The snapshot tests go through the admin role's CCSD Postgres brokers (feature
//! `melt-snapshot-password-secret-refused-and-grant-run`, modeled on `deploy_snapshot_broker.rs`): a snapshot of a
//! database whose `pg` health check names `password_secret` is refused by name, and the last test is that refusal's
//! defeat run. CCSD core and the real broker run in this test process (`tests/support_ccsd`).

mod support_ccsd;

use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};
use support_ccsd::{me, Dir, KeepAlive, TestCcsd, PROVIDER};

const PASSWORD: &str = "deploy-test-password";
const BIN: &str = "/usr/lib/postgresql/16/bin";
const DATA: &str = "/var/lib/postgresql/data";
/// What the seed job runs against the deployed server. It runs on every deploy that changes a service, so it is
/// idempotent.
const SEED: &str = "create table if not exists seeded (v text primary key); insert into seeded values (''by the seed job'') on conflict do nothing";

struct Dirs {
    dir: PathBuf,
}

impl Dirs {
    fn new(tag: &str) -> Dirs {
        let home = std::env::var_os("HOME").expect("HOME");
        let dir = PathBuf::from(home)
            .join("tmp")
            .join(format!("melt-deploy-pg-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("cache")).unwrap();
        fs::write(dir.join("pgpass"), PASSWORD).unwrap();
        Dirs { dir }
    }

    fn run(&self, args: &[&str]) -> (i32, String, String) {
        let out = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
            .arg("deploy")
            .args(args)
            .arg(self.dir.join("deploy.yaml"))
            .env("XDG_CACHE_HOME", self.dir.join("cache"))
            .env("MELT_RUNTIME_TIER", "unprivileged")
            .output()
            .unwrap();
        (
            out.status.code().unwrap(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    /// The `layout:` line: the store that holds the image, so `melt deploy` imports it and never pulls.
    fn layout(&self) -> String {
        let store = melt_runtime::testpg::ensure_image().unwrap_or_else(|e| {
            panic!("the deploy test needs the pinned Postgres image in the melt image store, and could not get it: {e}")
        });
        format!("    layout: {}\n", store.display())
    }

    /// The spec. `volume` names the data volume. `extra` is added to the postgres arguments. The `seed` job is listed
    /// first, but `after: postgres` holds it until initdb has run and the server is healthy: one deploy, no phases.
    fn write_spec(&self, port: u16, volume: &str, extra: &str) {
        let image = melt_runtime::testpg::IMAGE;
        let layout = self.layout();
        let spec = format!(
            "release: pg\n\
             runtime:\n  root: {root}\n  cgroup: /sys/fs/cgroup/melt\n\
             jobs:\n  - name: seed\n    image: {image}\n{layout}\
             \x20   entrypoint: [/bin/sh, -c]\n\
             \x20   args: ['until {BIN}/psql \"host=127.0.0.1 port={port} user=postgres dbname=postgres password=$(cat /run/secrets/pgpass)\" -v ON_ERROR_STOP=1 -c \"{SEED}\"; do sleep 0.2; done']\n\
             \x20   after: postgres\n\
             \x20   network: host\n\
             \x20   ports: [{port}]\n\
             \x20   secrets: {{pgpass: {pass}}}\n\
             \x20   timeout_secs: 120\n\
             \x20 - name: initdb\n    image: {image}\n{layout}\
             \x20   entrypoint: [{BIN}/initdb]\n\
             \x20   args: [-D, {DATA}, -U, postgres, --auth=scram-sha-256, -E, UTF8, --locale=C, --pwfile=/run/secrets/pgpass, --no-sync]\n\
             \x20   network: host\n\
             \x20   volumes_of: postgres\n\
             \x20   volumes: {{{volume}: {DATA}}}\n\
             \x20   skip_if_exists: {DATA}/PG_VERSION\n\
             \x20   secrets: {{pgpass: {pass}}}\n\
             \x20   timeout_secs: 300\n\
             services:\n  - name: postgres\n    image: {image}\n{layout}\
             \x20   entrypoint: [{BIN}/postgres]\n\
             \x20   args: [-D, {DATA}, -c, listen_addresses=127.0.0.1, -p, '{port}', -c, unix_socket_directories=, -c, dynamic_shared_memory_type=mmap, -c, shared_buffers=32MB{extra}]\n\
             \x20   network: host\n\
             \x20   volumes: {{{volume}: {DATA}}}\n\
             \x20   limits: {{memory_mb: 1024, pids: 256}}\n\
             \x20   stop_grace_secs: 30\n\
             \x20   health: {{kind: tcp, port: {port}, deadline_secs: 120}}\n",
            root = self.dir.join("runtime").display(),
            pass = self.dir.join("pgpass").display(),
        );
        fs::write(self.dir.join("deploy.yaml"), spec).unwrap();
    }
}

/// The path of the admin password in CCSD, the brokers' vault entry.
const ADMIN_PATH: &str = "/melt/db/postgres";
/// The numbers in the brokers' socket names. No TCP port is opened for any of them.
const HEALTH: u16 = 6591;
const MAINTENANCE: u16 = 6592;
const STAGING: u16 = 6593;
const SEED_BROKER: u16 = 6594;

/// The snapshot tests' host (feature `melt-snapshot-password-secret-refused-and-grant-run`): CCSD holding the admin
/// password, and the admin role's CCSD Postgres brokers, one per database, as in `deploy_snapshot_broker.rs`. A
/// snapshot never reads a password, so `initdb` gets only the SCRAM verifier, the health check and the snapshot's
/// tools go through the brokers, and the seed job reaches `postgres` through a broker of its own. The test process
/// stands in for the administrator.
struct Brokers {
    ccsd: TestCcsd,
    /// The health check's broker, on `postgres`: the dump goes through it, and so does the test's own SQL.
    health: Dir,
    /// On `template1`.
    maintenance: Dir,
    /// On `melt_restore`.
    staging: Dir,
    /// The seed job's own broker, on `postgres`.
    seed: Dir,
    _renew: Vec<KeepAlive>,
    /// The port Postgres listens on, 127.0.0.1 only. The brokers' upstream.
    port: u16,
}

impl Brokers {
    fn new() -> Brokers {
        let port = free_port();
        let upstream = format!("127.0.0.1:{port}").parse().unwrap();
        let ccsd = TestCcsd::start_with(upstream, &[ADMIN_PATH], &[ADMIN_PATH]);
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
        let health = serve("phc", HEALTH, "postgres");
        let maintenance = serve("pmt", MAINTENANCE, "template1");
        let staging = serve("pst", STAGING, "melt_restore");
        let seed = serve("psd", SEED_BROKER, "postgres");
        Brokers {
            ccsd,
            health,
            maintenance,
            staging,
            seed,
            _renew: renew,
            port,
        }
    }

    /// The `snapshot:` section, through the admin role's brokers on `template1` and `melt_restore`.
    fn section(&self, pg_bin: &str) -> String {
        format!(
            "snapshot: {{service: postgres, before: seed, pg_bin: {pg_bin}, brokers: {{maintenance: {{endpoint: {mt}, socket: {MAINTENANCE}}}, staging: {{endpoint: {st}, socket: {STAGING}}}}}}}\n",
            mt = self.maintenance.0.display(),
            st = self.staging.0.display(),
        )
    }

    /// One query through the health check's broker, with no password.
    fn sql(&self, q: &str) -> Result<String, String> {
        let mut c = Connection::connect(&ConnectOptions {
            host: self.health.0.display().to_string(),
            port: HEALTH,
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
            .map(|r| {
                r.iter()
                    .map(|v| v.clone().unwrap_or_default())
                    .collect::<Vec<_>>()
                    .join("|")
            })
            .collect::<Vec<_>>()
            .join("\n"))
    }

    /// Like [`Brokers::sql`], but waits while the server is starting up.
    fn sql_up(&self, q: &str) -> Result<String, String> {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            match self.sql(q) {
                Err(e) if e.contains("starting up") && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(200));
                }
                other => return other,
            }
        }
    }
}

/// The guarded deploy of "Snapshot before a migration" (docs/design/deploy.md): `postgres` with a `pg` health check
/// through the admin role's broker, a `seed` job after it that runs `seed_sh` (a shell script where `q` is a psql
/// that reaches the server through the seed's broker), and an `app` service after the seed. `app_tag` is the app's
/// argument, so changing it changes a service and the jobs run. `snapshot` is the `snapshot:` section, or empty for
/// none. `initdb` gets only CCSD's SCRAM verifier of the admin password, and no password file is named anywhere.
fn write_snap_spec(d: &Dirs, b: &Brokers, seed_sh: &str, app_tag: &str, snapshot: &str) {
    let image = melt_runtime::testpg::IMAGE;
    let layout = d.layout();
    let port = b.port;
    // `q` is psql against the deployed server through the seed's broker. The script waits for the server, then
    // runs `seed_sh`. Single quotes are doubled for the YAML string they go in.
    let script = format!(
        "q() {{ {BIN}/psql -X -v ON_ERROR_STOP=1 \"host=$MELT_DB_HOST port=$MELT_DB_PORT user=$MELT_DB_USER dbname=$MELT_DB_NAME\" \"$@\"; }}; until q -c 'select 1' >/dev/null; do sleep 0.2; done; {seed_sh}"
    )
    .replace('\'', "''");
    let spec = format!(
        "release: pg\n\
         runtime:\n  root: {root}\n  cgroup: /sys/fs/cgroup/melt\n\
         {snapshot}\
         jobs:\n  - name: seed\n    image: {image}\n{layout}\
         \x20   entrypoint: [/bin/sh, -c]\n\
         \x20   args: ['{script}']\n\
         \x20   after: postgres\n\
         \x20   database: {{role: postgres, name: postgres, endpoint: {sd}, socket: {SEED_BROKER}}}\n\
         \x20   timeout_secs: 120\n\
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
        root = d.dir.join("runtime").display(),
        sock = b.ccsd.socket.display(),
        hc = b.health.0.display(),
        sd = b.seed.0.display(),
    );
    fs::write(d.dir.join("deploy.yaml"), spec).unwrap();
}

/// The seed of the first release: the schema, a row, and the time the job started, by the database's clock.
const SEED_V1: &str = "q -c \"create table if not exists kept (v text primary key); insert into kept values ('by v1') on conflict do nothing; create table if not exists job_runs (at_ms bigint); insert into job_runs values ((extract(epoch from clock_timestamp()) * 1000)::bigint)\"";

/// A migration that changes the schema and the rows, commits, and then fails.
const SEED_FAILING: &str = "q -c \"alter table kept add column extra int; create table added_by_v2 (x int); insert into kept values ('by v2')\" && exit 3";

/// The label `melt deploy` printed for the snapshot it took, if it took one.
fn label_in(out: &str) -> Option<String> {
    out.lines()
        .find(|l| l.starts_with("snapshot ") && l.contains(": taken before job"))
        .map(|l| l["snapshot ".len()..l.find(':').unwrap()].to_string())
}

/// Every column of every table in `public`, and every row of `kept`.
fn state(b: &Brokers) -> String {
    let schema = b.sql_up("select table_name || '.' || column_name || ':' || data_type from information_schema.columns where table_schema = 'public' order by 1").unwrap();
    let rows = b.sql_up("select v from kept order by v").unwrap();
    format!("schema:\n{schema}\nrows:\n{rows}")
}

fn log_lines(d: &Dirs) -> Vec<serde_json::Value> {
    fs::read_to_string(d.dir.join("runtime/deploy/deployments.jsonl"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn restore(d: &Dirs, label: &str) -> (i32, String, String) {
    let out = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
        .args(["deploy", "restore"])
        .arg(d.dir.join("deploy.yaml"))
        .arg(label)
        .env("XDG_CACHE_HOME", d.dir.join("cache"))
        .env("MELT_RUNTIME_TIER", "unprivileged")
        .output()
        .unwrap();
    (
        out.status.code().unwrap(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// Deploy, write rows, run a migration that changes the schema and then fails, and restore the snapshot the failed
/// deploy took, if it took one. `Err` when the database does not end as it was before the migration. The snapshot
/// test and its defeat run share this, so the only difference between them is the snapshot step.
fn failing_migration_then_restore(d: &Dirs, b: &Brokers, snapshot: &str) -> Result<(), String> {
    write_snap_spec(d, b, SEED_V1, "1", snapshot);
    let (code, out, err) = d.run(&[]);
    assert_eq!(code, 0, "{out}{err}");
    b.sql_up("insert into kept values ('row a'), ('row b')")
        .unwrap();
    let before = state(b);

    write_snap_spec(d, b, SEED_FAILING, "2", snapshot);
    let (code, out, err) = d.run(&[]);
    assert_eq!(code, 1, "{out}{err}");
    assert!(out.contains("no service was changed"), "{out}");
    assert_ne!(state(b), before, "the failed migration changed the schema");

    if let Some(label) = label_in(&out) {
        let failed = log_lines(d).pop().unwrap();
        assert_eq!(failed["outcome"], "failed", "{failed}");
        assert_eq!(failed["snapshot"], label.as_str(), "{failed}");
        let (code, rout, rerr) = restore(d, &label);
        assert_eq!(code, 0, "{rout}{rerr}");
        let restored = log_lines(d).pop().unwrap();
        assert_eq!(restored["outcome"], "restored", "{restored}");
        assert_eq!(restored["snapshot"], label.as_str(), "{restored}");
    }
    let after = state(b);
    if after != before {
        return Err(format!(
            "the database differs from the snapshot.\nbefore the migration:\n{before}\nafter:\n{after}"
        ));
    }
    Ok(())
}

#[test]
fn snapshot_then_failing_migration_then_restore() {
    let d = Dirs::new("snap");
    let b = Brokers::new();
    write_snap_spec(&d, &b, SEED_V1, "1", &b.section(BIN));
    let (code, out, err) = d.run(&[]);
    assert_eq!(code, 0, "{out}{err}");
    // The snapshot is taken before the guarded job, which runs after the database is healthy.
    let label = label_in(&out).unwrap_or_else(|| panic!("no snapshot in the run:\n{out}"));
    assert!(label.starts_with("pg-"), "{label}");
    let at = |s: &str| {
        out.find(s)
            .unwrap_or_else(|| panic!("no {s:?} in the run:\n{out}"))
    };
    assert!(at("postgres: running") < at("snapshot "), "{out}");
    assert!(at("snapshot ") < at("job seed: done"), "{out}");
    let dir = d.dir.join("runtime/deploy/snapshots").join(&label);
    let record: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(dir.join("snapshot.json")).unwrap()).unwrap();
    assert_eq!(record["label"], label.as_str());
    assert_eq!(record["service"], "postgres");
    assert_eq!(record["before_job"], "seed");
    assert!(fs::read(dir.join("dump")).unwrap().starts_with(b"PGDMP"));
    assert!(
        !dir.join(".pgpass").exists(),
        "the password file is removed"
    );
    // Its recorded time precedes the job's start, by the database's clock on the same host.
    let job_start: u64 = b
        .sql_up("select min(at_ms) from job_runs")
        .unwrap()
        .parse()
        .unwrap();
    let verified = record["verified_ms"].as_u64().unwrap();
    assert!(
        record["started_ms"].as_u64().unwrap() <= verified && verified <= job_start,
        "snapshot {record} must precede the job's start {job_start}"
    );
    // deployments.jsonl names the snapshot of the release.
    let line = log_lines(&d).pop().unwrap();
    assert_eq!(line["outcome"], "deployed", "{line}");
    assert_eq!(line["snapshot"], label.as_str(), "{line}");
    drop(d);
    drop(b);

    // A migration that changes the schema and fails is undone by the restore, in rows and schema.
    let d = Dirs::new("snap-restore");
    let b = Brokers::new();
    failing_migration_then_restore(&d, &b, &b.section(BIN)).unwrap();
    // A label that names no snapshot is refused by name.
    let (code, out, err) = restore(&d, "pg-19700101T000000Z");
    assert_eq!(code, 2, "{out}{err}");
    assert!(
        err.contains("no snapshot labeled pg-19700101T000000Z"),
        "{err}"
    );
}

/// Defeat run: the same failing migration and the same restore assertion, with the snapshot step removed from the
/// spec. No snapshot is taken, nothing can be restored, and the database keeps what the migration did.
#[test]
fn defeat_snapshot_restore_fails_without_the_snapshot_step() {
    let d = Dirs::new("snap-defeat");
    let b = Brokers::new();
    let e = failing_migration_then_restore(&d, &b, "").unwrap_err();
    assert!(e.contains("differs from the snapshot"), "{e}");
    assert!(e.contains("added_by_v2"), "{e}");
    assert!(!d.dir.join("runtime/deploy/snapshots").exists());
    let (code, out, err) = restore(&d, "pg-19700101T000000Z");
    assert_eq!(code, 2, "{out}{err}");
    assert!(err.contains("this spec has no snapshot section"), "{err}");
}

/// The `pid=` of `name` in `melt deploy status`.
fn pid_of(d: &Dirs, name: &str) -> String {
    let (code, out, err) = d.run(&["status"]);
    assert_eq!(code, 0, "{out}{err}");
    let line = out
        .lines()
        .find(|l| l.starts_with(&format!("{name} ")))
        .unwrap_or_else(|| panic!("no {name} in:\n{out}"));
    line.split_whitespace()
        .find_map(|w| w.strip_prefix("pid="))
        .unwrap()
        .to_string()
}

#[test]
fn snapshot_failure_blocks_the_job() {
    let d = Dirs::new("snap-fail");
    let b = Brokers::new();
    write_snap_spec(&d, &b, SEED_V1, "1", &b.section(BIN));
    let (code, out, err) = d.run(&[]);
    assert_eq!(code, 0, "{out}{err}");
    let first = label_in(&out).unwrap();
    let (db_pid, app_pid) = (pid_of(&d, "postgres"), pid_of(&d, "app"));
    let lines_before = log_lines(&d).len();

    // The forced failure: the tools are not where pg_bin says. The app changes, so the jobs would run.
    let marker = "q -c \"create table ran_marker (x int)\"";
    write_snap_spec(&d, &b, marker, "2", &b.section("/nonexistent/bin"));
    let (code, out, err) = d.run(&[]);
    assert_eq!(code, 1, "{out}{err}");
    assert!(
        out.contains(
            "snapshot of postgres before job seed could not be taken, so the job did not run"
        ),
        "{out}"
    );
    assert!(out.contains("no service was changed"), "{out}");
    assert!(!out.contains("job seed: done"), "{out}");
    // The job never ran: its table is not there.
    let e = b.sql_up("select * from ran_marker").unwrap_err();
    assert!(e.contains("ran_marker"), "{e}");
    // No service changed: the same processes run, and the app is not replaced.
    assert_eq!(pid_of(&d, "postgres"), db_pid);
    assert_eq!(pid_of(&d, "app"), app_pid);
    // The half-taken snapshot is not kept, and the run is logged without a label.
    let kept: Vec<String> = fs::read_dir(d.dir.join("runtime/deploy/snapshots"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(kept, vec![first]);
    let log = log_lines(&d);
    assert_eq!(log.len(), lines_before + 1);
    let last = log.last().unwrap();
    assert_eq!(last["outcome"], "failed", "{last}");
    assert!(last.get("snapshot").is_none(), "{last}");
}

/// Feature `melt-snapshot-password-secret-refused-and-grant-run`, defeat run of criterion 1: the guarded deploy of
/// the password path, a `pg` health check with `password_secret` and a snapshot section, is refused by name with
/// exit 2 before anything runs: no snapshot, no runtime root.
#[test]
fn defeat_a_legacy_snapshot_with_password_secret_is_refused_by_name() {
    let d = Dirs::new("snap-pw");
    let b = Brokers::new();
    write_snap_spec(&d, &b, SEED_V1, "1", &b.section(BIN));
    let file = d.dir.join("deploy.yaml");
    let pw = fs::read_to_string(&file).unwrap().replace(
        &format!(
            "broker: {{endpoint: {}, socket: {HEALTH}}}, timeout_ms: 20000",
            b.health.0.display()
        ),
        "password_secret: pgpass",
    );
    let pw = pw.replacen(
        "    volumes: {data: /var/lib/postgresql/data}\n    limits:",
        &format!(
            "    volumes: {{data: /var/lib/postgresql/data}}\n    secrets: {{pgpass: {}}}\n    limits:",
            d.dir.join("pgpass").display()
        ),
        1,
    );
    assert!(pw.contains("password_secret: pgpass"), "{pw}");
    assert!(pw.contains("secrets: {pgpass:"), "{pw}");
    fs::write(&file, pw).unwrap();
    let (code, out, err) = d.run(&[]);
    assert_eq!(code, 2, "{out}{err}");
    assert!(
        err.contains(
            "snapshot: password_secret is refused: service postgres's pg health check names it"
        ),
        "{err}"
    );
    assert!(!d.dir.join("runtime").exists(), "nothing was started");
}

impl Drop for Dirs {
    fn drop(&mut self) {
        self.run(&["stop"]);
        // A secrets directory is read-only for its owner, so open each before removing the tree.
        if let Ok(entries) = fs::read_dir(self.dir.join("runtime/secrets")) {
            for e in entries.flatten() {
                let _ = fs::set_permissions(e.path(), fs::Permissions::from_mode(0o700));
            }
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn free_port() -> u16 {
    TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn sql(port: u16, q: &str) -> Result<String, String> {
    let mut c = Connection::connect(&ConnectOptions {
        host: "127.0.0.1".into(),
        port,
        user: "postgres".into(),
        password: Redacted::new(PASSWORD.to_string()),
        database: "postgres".into(),
        timeout: Some(Duration::from_secs(30)),
        statement_timeout: None,
    })
    .map_err(|e| e.to_string())?;
    let rows = c.batch_execute(q).map_err(|e| e.to_string())?;
    Ok(rows
        .rows
        .iter()
        .map(|r| {
            r.iter()
                .map(|v| v.clone().unwrap_or_default())
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

/// Like [`sql`], but waits while the server is starting up: the TCP probe is healthy once the port accepts, a
/// moment before the server accepts queries (`57P03`).
fn sql_up(port: u16, q: &str) -> Result<String, String> {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match sql(port, q) {
            Err(e) if e.contains("starting up") && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(200));
            }
            other => return other,
        }
    }
}

#[test]
fn postgres_runs_from_its_image_and_keeps_its_data_across_a_redeploy() {
    let d = Dirs::new("a");
    let port = free_port();
    d.write_spec(port, "data", "");

    let (code, out, err) = d.run(&[]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains("launcher tier: unprivileged"), "{out}");
    assert!(out.contains("job initdb: done"), "{out}");
    assert!(out.contains("release pg is running"), "{out}");
    // The order of the run: initdb, then postgres started and healthy, then the seed job that needs it.
    let at = |s: &str| {
        out.find(s)
            .unwrap_or_else(|| panic!("no {s:?} in the run:\n{out}"))
    };
    assert!(at("job initdb: done") < at("postgres: running"), "{out}");
    assert!(at("postgres: running") < at("job seed: done"), "{out}");
    assert_eq!(
        sql_up(port, "select v from seeded").unwrap(),
        "by the seed job"
    );
    sql_up(
        port,
        "create table kept (v text); insert into kept values ('before the redeploy')",
    )
    .unwrap();
    // The server listens on 127.0.0.1 only, and its backends run as this process's uid.
    assert_eq!(sql_up(port, "show listen_addresses").unwrap(), "127.0.0.1");
    let me = unsafe { libc::geteuid() };
    let cluster = d.dir.join("runtime/volumes/postgres/data");
    assert!(
        cluster.join("PG_VERSION").is_file(),
        "the cluster is in the volume"
    );
    assert_eq!(fs::metadata(&cluster).unwrap().uid(), me);
    // The connection stays open while its backend is looked at: a backend exits when its connection closes.
    let mut c = Connection::connect(&ConnectOptions {
        host: "127.0.0.1".into(),
        port,
        user: "postgres".into(),
        password: Redacted::new(PASSWORD.to_string()),
        database: "postgres".into(),
        timeout: Some(Duration::from_secs(30)),
        statement_timeout: None,
    })
    .unwrap();
    let pid: u32 = c.batch_execute("select pg_backend_pid()").unwrap().rows[0][0]
        .clone()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(
        fs::metadata(format!("/proc/{pid}")).unwrap().uid(),
        me,
        "a backend runs as the invoking user"
    );
    drop(c);
    // The image's libnss_wrapper supplied the passwd entry: the image's own file has no entry for this uid.
    let containers = d.dir.join("runtime/containers");
    let supplied = fs::read_dir(&containers)
        .unwrap()
        .flatten()
        .any(|e| e.path().join("data/nss-passwd").is_file());
    assert!(supplied, "no nss-passwd under {}", containers.display());

    // Stop the release and run it again: initdb is skipped, and postgres opens the same cluster.
    let (code, out, err) = d.run(&["stop"]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(sql(port, "select 1").is_err(), "postgres should be stopped");
    let (code, out, err) = d.run(&[]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains("job initdb: skipped"), "{out}");
    assert_eq!(
        sql_up(port, "select v from kept").unwrap(),
        "before the redeploy",
        "the row must survive a redeploy"
    );

    // A changed service (one more argument) replaces the running server. The data stays.
    d.write_spec(port, "data", ", -c, max_connections=40");
    let (code, out, err) = d.run(&[]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains("job initdb: skipped"), "{out}");
    assert_eq!(sql_up(port, "show max_connections").unwrap(), "40");
    assert_eq!(
        sql_up(port, "select v from kept").unwrap(),
        "before the redeploy"
    );

    // Defeat run: the persistent volume is no longer mounted. A new, empty volume takes its place, initdb runs
    // again, and the row is gone. So the volume is what kept it.
    d.write_spec(port, "other", "");
    let (code, out, err) = d.run(&[]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains("job initdb: done"), "{out}");
    let e = sql_up(port, "select v from kept").unwrap_err();
    assert!(e.contains("kept"), "the row should be gone: {e}");
}
