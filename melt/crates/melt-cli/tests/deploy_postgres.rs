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

use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};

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
        let out = Command::new(env!("CARGO_BIN_EXE_melt"))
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
