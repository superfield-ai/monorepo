//! `melt deploy`'s snapshot before a migration on the root launcher tier (docs/design/deploy.md, "Snapshot before a
//! migration"). The unprivileged path is `deploy_postgres.rs`, where every container runs as the invoking user. Here
//! the database service, its `initdb` and `seed` jobs, and so the snapshot's tool containers, run as the image's
//! `postgres` user, the numeric `999:999`.
//!
//! The test deploys the pinned Postgres image (`testpg::IMAGE`), writes rows, deploys a migration that changes the
//! schema and then fails, and restores the snapshot that run took. The database ends as it was before the migration.
//! The dump and its table of contents are written by `pg_dump` and `pg_restore --list` inside the tool containers,
//! so the files' owner is the uid the tool ran as, and the test requires the service's uid.
//!
//! It needs root with CAP_SYS_ADMIN, cgroup v2, and overlayfs. As an ordinary user it fails on `require_root` with
//! that cause, and never skips. Run it as root on a host that opts in:
//!   sudo -E cargo test -p melt-cli --features root-tier --test deploy_snapshot_root
//! The `root-tier` feature builds it, so an ordinary `cargo test -p melt-cli` (the docs and ci profiles, as an
//! ordinary user) does not. ci/not-run-in-ci.tsv lists it, because the CI job never runs as root.
//!
//! Defeat run: in `crates/melt-cli/src/deploy/snapshot.rs`, `Db::tool`, set `s.user = None` so the tool container
//! runs as root. The dump is then owned by uid 0, and the owner assertion fails.
//!
//! Through brokers, with no password (feature `melt-snapshot-password-secret-refused-and-grant-run`, ccsd ADR 0013,
//! step 13). A broker admits only its session's principal UID. The deployer (root) runs the `pg` health check
//! through the admin role's broker whose session is root's. The tools and the seed job run as `999`, so their
//! brokers (`dump` on `postgres`, `maintenance` on `template1`, `staging` on `melt_restore`, the seed's on
//! `postgres`) have sessions bound to `999`, over a vault entry `999` owns that holds the same admin password. The
//! tools never share the health check's broker. `initdb` gets only CCSD's SCRAM verifier of root's entry. CCSD core
//! and the real broker run in this test process (`tests/support_ccsd`), which stands in for the administrator.

#[path = "../../melt-runtime/tests/support/mod.rs"]
mod support;
mod support_ccsd;

use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};
use support::*;
use support_ccsd::{me, Dir, KeepAlive, TestCcsd, PROVIDER};

const BIN: &str = "/usr/lib/postgresql/16/bin";
const DATA: &str = "/var/lib/postgresql/data";
/// The image's `postgres` user and group.
const SERVICE_UID: u32 = 999;
const SERVICE_USER: &str = "'999:999'";
/// The admin password's vault entry the deployer (root) owns: the health check's broker and `initdb`'s verifier.
const ADMIN_PATH: &str = "/melt/db/postgres";
/// The same admin password, in an entry the service user owns: the brokers of the tools and the seed job.
const SERVICE_PATH: &str = "/melt/db/postgres-service";
/// The numbers in the brokers' socket names. No TCP port is opened for any of them.
const HEALTH: u16 = 6601;
const DUMP: u16 = 6602;
const MAINTENANCE: u16 = 6603;
const STAGING: u16 = 6604;
const SEED: u16 = 6605;

/// The seed of the first release: the schema and a row.
const SEED_V1: &str = "q -c \"create table if not exists kept (v text primary key); insert into kept values ('by v1') on conflict do nothing\"";

/// A migration that changes the schema and the rows, commits, and then fails.
const SEED_FAILING: &str = "q -c \"alter table kept add column extra int; create table added_by_v2 (x int); insert into kept values ('by v2')\" && exit 3";

struct Host {
    _tmpfs: Tmpfs,
    _cgroup: TestCgroup,
    root: PathBuf,
    cgroup: PathBuf,
    dir: PathBuf,
    ccsd: TestCcsd,
    /// Root's broker on `postgres`: the health check, and the test's own SQL.
    health: Dir,
    /// The service user's brokers.
    dump: Dir,
    maintenance: Dir,
    staging: Dir,
    seed: Dir,
    _renew: Vec<KeepAlive>,
    port: u16,
}

impl Host {
    fn new() -> Host {
        require_root();
        let tmpfs = Tmpfs::new("deploy-snapshot-root");
        let cgroup = TestCgroup::new("deploy-snapshot-root");
        let dir = tmpfs.0.clone();
        let port = free_port();
        let upstream = format!("127.0.0.1:{port}").parse().unwrap();
        let ccsd = TestCcsd::start_for(
            upstream,
            &[SERVICE_UID],
            &[ADMIN_PATH, SERVICE_PATH],
            &[ADMIN_PATH],
        );
        let mut raw = [0u8; 32];
        getrandom::fill(&mut raw).unwrap();
        let password = URL_SAFE_NO_PAD.encode(raw);
        let mut client =
            melt_cred::ccsd::CcsdClient::connect(&ccsd.socket, Duration::from_secs(10)).unwrap();
        client.vault_init().unwrap();
        for (owner, path) in [(me(), ADMIN_PATH), (SERVICE_UID, SERVICE_PATH)] {
            let mut client =
                melt_cred::ccsd::CcsdClient::connect(&ccsd.socket, Duration::from_secs(10))
                    .unwrap();
            client
                .vault_import(owner, path, 1, PROVIDER, password.as_bytes())
                .unwrap();
        }
        let mut renew = Vec::new();
        let mut serve = |tag: &str, (uid, path): (u32, &str), number: u16, database: &str| {
            let endpoint = Dir::new(tag);
            // The service user enters its endpoint directory to reach the socket, which the broker makes 0666.
            fs::set_permissions(&endpoint.0, fs::Permissions::from_mode(0o755)).unwrap();
            let mut incarnation = [0u8; 16];
            getrandom::fill(&mut incarnation).unwrap();
            let session = ccsd.session_as(uid, path, incarnation);
            ccsd.broker(
                &endpoint.0,
                number,
                (session, incarnation),
                (path, "postgres", database),
            );
            renew.push(ccsd.keep_alive_as(uid, session, incarnation));
            endpoint
        };
        let root_entry = (me(), ADMIN_PATH);
        let service_entry = (SERVICE_UID, SERVICE_PATH);
        let health = serve("rhc", root_entry, HEALTH, "postgres");
        let dump = serve("rdp", service_entry, DUMP, "postgres");
        let maintenance = serve("rmt", service_entry, MAINTENANCE, "template1");
        let staging = serve("rst", service_entry, STAGING, "melt_restore");
        let seed = serve("rsd", service_entry, SEED, "postgres");
        Host {
            root: dir.join("runtime"),
            cgroup: cgroup.0.clone(),
            dir,
            _tmpfs: tmpfs,
            _cgroup: cgroup,
            ccsd,
            health,
            dump,
            maintenance,
            staging,
            seed,
            _renew: renew,
            port,
        }
    }

    fn spec_file(&self) -> PathBuf {
        self.dir.join("deploy.yaml")
    }

    /// The `layout:` line: the store that holds the image, so `melt deploy` imports it and never pulls.
    fn layout(&self) -> String {
        let store = melt_runtime::testpg::ensure_image().unwrap_or_else(|e| {
            panic!("the root snapshot test needs the pinned Postgres image in the melt image store, and could not get it: {e}")
        });
        format!("    layout: {}\n", store.display())
    }

    /// The guarded deploy: `postgres` with a `pg` health check through root's broker, a `seed` job after it that
    /// runs `seed_sh` through its own broker, and an `app` service after the seed. `app_tag` changes the app, so the
    /// jobs run. Every workload runs as the image's `postgres` user. The snapshot names the service user's brokers.
    fn write_spec(&self, seed_sh: &str, app_tag: &str) {
        let image = melt_runtime::testpg::IMAGE;
        let layout = self.layout();
        let port = self.port;
        let script = format!(
            "q() {{ {BIN}/psql -X -v ON_ERROR_STOP=1 \"host=$MELT_DB_HOST port=$MELT_DB_PORT user=$MELT_DB_USER dbname=$MELT_DB_NAME\" \"$@\"; }}; until q -c 'select 1' >/dev/null; do sleep 0.2; done; {seed_sh}"
        )
        .replace('\'', "''");
        let spec = format!(
            "release: pg\n\
             runtime:\n  root: {root}\n  cgroup: {cgroup}\n\
             snapshot: {{service: postgres, before: seed, pg_bin: {BIN}, brokers: {{dump: {{endpoint: {dp}, socket: {DUMP}}}, maintenance: {{endpoint: {mt}, socket: {MAINTENANCE}}}, staging: {{endpoint: {st}, socket: {STAGING}}}}}}}\n\
             jobs:\n  - name: seed\n    image: {image}\n{layout}\
             \x20   user: {SERVICE_USER}\n\
             \x20   entrypoint: [/bin/sh, -c]\n\
             \x20   args: ['{script}']\n\
             \x20   after: postgres\n\
             \x20   database: {{role: postgres, name: postgres, endpoint: {sd}, socket: {SEED}}}\n\
             \x20   timeout_secs: 120\n\
             \x20 - name: initdb\n    image: {image}\n{layout}\
             \x20   user: {SERVICE_USER}\n\
             \x20   entrypoint: [/bin/sh, -c]\n\
             \x20   args: ['v=\"$MELT_PG_ADMIN_VERIFIER\"; unset MELT_PG_ADMIN_VERIFIER; printf %s \"$v\" | {BIN}/initdb -D {DATA} -U postgres --auth=scram-sha-256 -E UTF8 --locale=C --pwfile=/dev/stdin --no-sync']\n\
             \x20   scram_verifier: {{ccsd_socket: {sock}, path: {ADMIN_PATH}}}\n\
             \x20   network: host\n\
             \x20   volumes_of: postgres\n\
             \x20   volumes: {{data: {DATA}}}\n\
             \x20   skip_if_exists: {DATA}/PG_VERSION\n\
             \x20   timeout_secs: 300\n\
             services:\n  - name: postgres\n    image: {image}\n{layout}\
             \x20   user: {SERVICE_USER}\n\
             \x20   entrypoint: [{BIN}/postgres]\n\
             \x20   args: [-D, {DATA}, -c, listen_addresses=127.0.0.1, -p, '{port}', -c, unix_socket_directories=, -c, dynamic_shared_memory_type=mmap, -c, shared_buffers=32MB]\n\
             \x20   network: host\n\
             \x20   read_only_root: false\n\
             \x20   volumes: {{data: {DATA}}}\n\
             \x20   limits: {{memory_mb: 1024, pids: 256}}\n\
             \x20   stop_grace_secs: 30\n\
             \x20   health: {{kind: pg, port: {port}, user: postgres, database: postgres, broker: {{endpoint: {hc}, socket: {HEALTH}}}, timeout_ms: 20000, deadline_secs: 120}}\n\
             \x20 - name: app\n    image: {image}\n{layout}\
             \x20   user: {SERVICE_USER}\n\
             \x20   entrypoint: [/bin/sleep]\n\
             \x20   args: ['10000{app_tag}']\n\
             \x20   after: seed\n\
             \x20   network: host\n\
             \x20   health: {{kind: tcp, port: {port}, deadline_secs: 60}}\n",
            root = self.root.display(),
            cgroup = self.cgroup.display(),
            sock = self.ccsd.socket.display(),
            hc = self.health.0.display(),
            dp = self.dump.0.display(),
            mt = self.maintenance.0.display(),
            st = self.staging.0.display(),
            sd = self.seed.0.display(),
        );
        fs::write(self.spec_file(), spec).unwrap();
    }

    fn melt(&self, args: &[&str]) -> (i32, String, String) {
        let out = Command::new((&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak()))
            .arg("deploy")
            .args(args)
            .arg(self.spec_file())
            .env_remove("MELT_RUNTIME_TIER")
            .output()
            .unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    fn restore(&self, label: &str) -> (i32, String, String) {
        let out = Command::new((&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak()))
            .args(["deploy", "restore"])
            .arg(self.spec_file())
            .arg(label)
            .env_remove("MELT_RUNTIME_TIER")
            .output()
            .unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    fn log_lines(&self) -> Vec<serde_json::Value> {
        fs::read_to_string(self.root.join("deploy/deployments.jsonl"))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    /// One query through root's broker, with no password.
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

    /// Like [`Host::sql`], but waits while the server is starting up.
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

    /// Every column of every table in `public`, and every row of `kept`.
    fn state(&self) -> String {
        let schema = self.sql_up("select table_name || '.' || column_name || ':' || data_type from information_schema.columns where table_schema = 'public' order by 1").unwrap();
        let rows = self.sql_up("select v from kept order by v").unwrap();
        format!("schema:\n{schema}\nrows:\n{rows}")
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        if self.spec_file().exists() {
            let _ = self.melt(&["stop"]);
        }
    }
}

/// The label `melt deploy` printed for the snapshot it took, if it took one.
fn label_in(out: &str) -> Option<String> {
    out.lines()
        .find(|l| l.starts_with("snapshot ") && l.contains(": taken before job"))
        .map(|l| l["snapshot ".len()..l.find(':').unwrap()].to_string())
}

/// The uid that owns `path`, named in the failure.
fn owner(path: &Path) -> u32 {
    fs::metadata(path)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        .uid()
}

#[test]
fn root_tier_snapshot_runs_its_tools_as_the_service_user_and_restores_a_failed_migration() {
    let h = Host::new();

    // r1: the database, the seed, the app. The snapshot is taken before the seed, by tools running as 999.
    h.write_spec(SEED_V1, "1");
    let (code, out, err) = h.melt(&[]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains("launcher tier: root"), "{out}");
    let first = label_in(&out).unwrap_or_else(|| panic!("no snapshot in the run:\n{out}"));
    let dir = h.root.join("deploy/snapshots").join(&first);
    assert!(fs::read(dir.join("dump")).unwrap().starts_with(b"PGDMP"));
    assert!(
        !dir.join(".pgpass").exists(),
        "the password file is removed"
    );
    for f in ["dump", "toc.txt"] {
        assert_eq!(
            owner(&dir.join(f)),
            SERVICE_UID,
            "{f} was written by a tool container that did not run as the service's user {SERVICE_USER}"
        );
    }

    h.sql_up("insert into kept values ('row a'), ('row b')")
        .unwrap();
    let before = h.state();

    // r2: a migration that changes the schema and fails. Its snapshot is taken first, again as 999.
    h.write_spec(SEED_FAILING, "2");
    let (code, out, err) = h.melt(&[]);
    assert_eq!(code, 1, "{out}{err}");
    assert!(out.contains("no service was changed"), "{out}");
    assert_ne!(h.state(), before, "the failed migration changed the schema");
    let label = label_in(&out).unwrap_or_else(|| panic!("no snapshot in the failed run:\n{out}"));
    assert_ne!(label, first);
    let dir = h.root.join("deploy/snapshots").join(&label);
    assert_eq!(
        owner(&dir.join("dump")),
        SERVICE_UID,
        "the dump before the failing migration was not written as the service's user"
    );
    let failed = h.log_lines().pop().unwrap();
    assert_eq!(failed["outcome"], "failed", "{failed}");
    assert_eq!(failed["snapshot"], label.as_str(), "{failed}");

    // The restore, with pg_restore in a tool container as 999, returns the schema and the rows.
    let (code, rout, rerr) = h.restore(&label);
    assert_eq!(code, 0, "{rout}{rerr}");
    let restored = h.log_lines().pop().unwrap();
    assert_eq!(restored["outcome"], "restored", "{restored}");
    assert_eq!(restored["snapshot"], label.as_str(), "{restored}");
    assert_eq!(
        h.state(),
        before,
        "the database differs from the snapshot after the restore"
    );
}

fn free_port() -> u16 {
    TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}
