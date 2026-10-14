//! `melt deploy` runs the pinned Postgres image as a plain process on the unprivileged tier: a one-shot `initdb`
//! job into a persistent volume (skipped when the volume already holds a cluster), then `postgres` as a service on
//! that volume, on 127.0.0.1, as the invoking user. A row written before a redeploy is read back after it. The
//! defeat run mounts a different, empty volume and shows the row is gone. Never skips: the image comes from the
//! user's melt cache (the one `testpg` fills), else it is pulled from its registry.
//!
//! The tests run as the invoking user. In the privileged CI image they run as root with
//! `MELT_RUNTIME_TIER=unprivileged`, but Postgres refuses to run as root, so they skip with a message there
//! (`melt deploy` as root is the root tier's job, covered by `platform/tests/deploy.rs`).

use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};

const PASSWORD: &str = "deploy-test-password";
const BIN: &str = "/usr/lib/postgresql/16/bin";

struct Dirs {
    dir: PathBuf,
    identity: bool,
}

impl Dirs {
    fn new(tag: &str, identity: bool) -> Dirs {
        let home = std::env::var_os("HOME").expect("HOME");
        let dir = PathBuf::from(home)
            .join("tmp")
            .join(format!("melt-deploy-pg-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("cache")).unwrap();
        fs::write(dir.join("pgpass"), PASSWORD).unwrap();
        Dirs { dir, identity }
    }

    fn run(&self, args: &[&str]) -> (i32, String, String) {
        let mut c = Command::new(env!("CARGO_BIN_EXE_melt"));
        c.arg("deploy")
            .args(args)
            .arg(self.dir.join("deploy.yaml"))
            .env("XDG_CACHE_HOME", self.dir.join("cache"))
            .env("MELT_RUNTIME_TIER", "unprivileged");
        if self.identity {
            // Supply the passwd entry from the image's libnss_wrapper even though this uid has one.
            c.env("MELT_TEST_FORCE_IDENTITY", "1");
        }
        let out = c.output().unwrap();
        (
            out.status.code().unwrap(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    /// The image layout to import from: the store `testpg` fills, when it holds the image.
    fn layout(&self, digest_hex: &str) -> String {
        let home = std::env::var_os("HOME").expect("HOME");
        let images = PathBuf::from(home).join(".cache/melt/images");
        if images.join("blobs/sha256").join(digest_hex).is_file() {
            format!("    layout: {}\n", images.display())
        } else {
            String::new()
        }
    }

    /// The spec. `volume` names the data volume, and `extra` is added to the postgres arguments.
    fn write_spec(&self, port: u16, volume: &str, extra: &str) {
        let image = melt_runtime::testpg::IMAGE;
        let hex = image.rsplit("sha256:").next().unwrap();
        let layout = self.layout(hex);
        let data = "/var/lib/postgresql/data";
        let spec = format!(
            "release: pg\n\
             runtime:\n  root: {root}\n  cgroup: /sys/fs/cgroup/melt\n\
             jobs:\n  - name: initdb\n    image: {image}\n{layout}\
             \x20   entrypoint: [{BIN}/initdb]\n\
             \x20   args: [-D, {data}, -U, postgres, --auth=scram-sha-256, -E, UTF8, --locale=C, '--pwfile=/run/secrets/pgpass', --no-sync]\n\
             \x20   wrap: [{BIN}/postgres]\n\
             \x20   host_read: [/usr/share/zoneinfo]\n\
             \x20   network: host\n\
             \x20   volumes_of: postgres\n\
             \x20   volumes: {{{volume}: {data}}}\n\
             \x20   skip_if_exists: {data}/PG_VERSION\n\
             \x20   secrets: {{pgpass: {pass}}}\n\
             \x20   timeout_secs: 300\n\
             services:\n  - name: postgres\n    image: {image}\n{layout}\
             \x20   entrypoint: [{BIN}/postgres]\n\
             \x20   args: [-D, {data}, -c, 'listen_addresses=127.0.0.1', -p, '{port}', -c, 'unix_socket_directories=', -c, 'dynamic_shared_memory_type=mmap'{extra}]\n\
             \x20   network: host\n\
             \x20   host_read: [/usr/share/zoneinfo]\n\
             \x20   volumes: {{{volume}: {data}}}\n\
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
        // The secrets directory is read-only for its owner, so open it before removing the tree. The unpacked
        // image is large.
        let secrets = self.dir.join("runtime/secrets");
        if let Ok(entries) = fs::read_dir(&secrets) {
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

/// Like [`sql`], but waits while the server says it is starting up: the TCP probe is healthy when the port
/// accepts, which is a moment before the server accepts queries.
fn sql_up(port: u16, q: &str) -> Result<String, String> {
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        match sql(port, q) {
            Err(e) if e.contains("starting up") && std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(200));
            }
            other => return other,
        }
    }
}

fn sql(port: u16, q: &str) -> Result<String, String> {
    let mut c = Connection::connect(&ConnectOptions {
        host: "127.0.0.1".into(),
        port,
        user: "postgres".into(),
        password: Redacted::new(PASSWORD.to_string()),
        database: "postgres".into(),
        timeout: Some(Duration::from_secs(30)),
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

fn as_root() -> bool {
    unsafe { libc::geteuid() == 0 }
}

fn deploys_postgres_and_keeps_the_data(tag: &str, identity: bool) {
    if as_root() {
        eprintln!("skipped: Postgres refuses to run as root");
        return;
    }
    let d = Dirs::new(tag, identity);
    let port = free_port();
    d.write_spec(port, "data", "");

    let (code, out, err) = d.run(&[]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains("launcher tier: unprivileged"), "{out}");
    assert!(
        out.contains("job initdb: done"),
        "initdb should run once\n{out}"
    );
    assert!(out.contains("release pg is running"), "{out}");
    sql_up(
        port,
        "create table kept (v text); insert into kept values ('before the redeploy')",
    )
    .unwrap();
    assert_eq!(sql_up(port, "select current_user").unwrap(), "postgres");
    // The server runs as this process's user, and the cluster is in the volume on the host.
    let cluster = d.dir.join("runtime/volumes/postgres/data");
    assert!(cluster.join("PG_VERSION").is_file());
    let me = unsafe { libc::geteuid() };
    let owner = std::os::unix::fs::MetadataExt::uid(&fs::metadata(&cluster).unwrap());
    assert_eq!(owner, me);

    // Stop the release and run it again: initdb is skipped, postgres opens the same cluster.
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

    // A changed service (a new argument) replaces the running server. The data stays.
    d.write_spec(port, "data", ", -c, 'max_connections=40'");
    let (code, out, err) = d.run(&[]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains("job initdb: skipped"), "{out}");
    assert_eq!(sql_up(port, "show max_connections").unwrap(), "40");
    assert_eq!(
        sql_up(port, "select v from kept").unwrap(),
        "before the redeploy"
    );

    // Defeat run: mount a different, empty volume in place of the persistent one. initdb runs again, and the row
    // is gone, so the volume is what kept it.
    if tag == "plain" {
        d.write_spec(port, "other", "");
        let (code, out, err) = d.run(&[]);
        assert_eq!(code, 0, "{out}{err}");
        assert!(out.contains("job initdb: done"), "{out}");
        let e = sql_up(port, "select v from kept").unwrap_err();
        assert!(e.contains("kept"), "the row should be gone: {e}");
    }
}

#[test]
fn postgres_keeps_its_data_across_a_redeploy() {
    deploys_postgres_and_keeps_the_data("plain", false);
}

#[test]
fn postgres_runs_for_a_uid_with_no_passwd_entry() {
    deploys_postgres_and_keeps_the_data("nss", true);
}
