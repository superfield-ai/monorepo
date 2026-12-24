//! A native `melt deploy` runs `initdb` from the pinned upstream Postgres image as the image's `postgres` user,
//! through the shipped `fastenv serve` (feature `melt-native-first-initdb-guide-and-image-user`).
//!
//! Canonical docs: "The image user" in `melt/docs/design/deploy.md` and "An image identity" in
//! `crates/fastenv/docs/service-seam.md`.
//!
//! REAL: the pinned upstream Postgres image; the shipped `melt registry serve` and `melt deploy`; the shipped
//! `fastenv serve` and `fastenv watchdog` with the installed `fastenv-ns` (its `map-user`, relay and pinned trees);
//! the shipped `fastenv run-enrolled`, which runs `melt deploy` with a deploy token. The image comes from this
//! user's melt image store, which pulls it from Docker Hub when it lacks it. The test copies it into the run's own
//! image store, so the deploy itself needs no network: it reads the user from that store and imports the image into
//! the node registry from it.
//!
//! With `FASTENV_HOST_GRANT=1` on a host with a delegated cgroup v2 subtree (`grant_host_*`) the tests run, and a
//! missing prerequisite fails them. Elsewhere they print `not run:`. Both are named in `ci/not-run-in-ci.tsv`.
//! Advisory developer-host evidence, never protected-runner proof.

use std::io::{BufRead, BufReader};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use fastenv::wire_serve::{operator_socket, placement_for, OperatorConfig};
use melt_runtime::testpg;
use serde_json::{json, Value};

const PRINCIPAL: &str = "melt-deploy";
const DEPLOYMENT: &str = "image-user";
const PG_DATA: &str = "/var/lib/postgresql/data";
/// What `initdb` prints when the uid it runs as has no passwd entry.
const NO_ENTRY: &str = "could not look up effective user ID";

// ---- the host ----------------------------------------------------------------------------------

/// True when the grant-host runs should run. With the grant asked for, a missing prerequisite fails the test.
fn host_ready(test: &str) -> bool {
    if std::env::var("FASTENV_HOST_GRANT").as_deref() != Ok("1") {
        fastenv::conformance::record_skip(
            env!("CARGO_CRATE_NAME"),
            &format!(
                "{test}: needs the installed fastenv-ns with its AppArmor userns grant, \
             set FASTENV_HOST_GRANT=1 on a grant host"
            ),
        );
        return false;
    }
    if let Err(e) = fastenv::grant::probe() {
        panic!("FASTENV_HOST_GRANT=1, yet the probe refuses: {e}");
    }
    if let Err(e) = fastenv::wire_serve::delegated_placement() {
        panic!("FASTENV_HOST_GRANT=1, yet this uid has no delegated cgroup v2 subtree: {e}");
    }
    true
}

/// Cache trees are sealed read-only: make them removable before the directory goes.
fn unseal(p: &Path) {
    if let Ok(m) = std::fs::symlink_metadata(p) {
        if m.is_dir() {
            let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700));
            for e in std::fs::read_dir(p).into_iter().flatten().flatten() {
                unseal(&e.path());
            }
        }
    }
}

/// A private directory under `~/tmp` with a short name, so a unix socket path inside fits. Removed on drop.
struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
        let d = base.join(format!("{tag}{}", std::process::id()));
        unseal(&d);
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
        Dir(d)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        unseal(&self.0);
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Kill every process under a cgroup and remove it.
fn drop_cgroup(dir: &Path) {
    let _ = std::fs::write(dir.join("cgroup.kill"), "1");
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if e.path().is_dir() {
            drop_cgroup(&e.path());
        }
    }
    let until = Instant::now() + Duration::from_secs(10);
    while std::fs::remove_dir(dir).is_err() && dir.exists() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A running `fastenv serve` and its watchdog. Drop kills them and every job they left.
struct Serve {
    children: Vec<Child>,
    cfg: Value,
}

impl Drop for Serve {
    fn drop(&mut self) {
        for c in &mut self.children {
            let _ = c.kill();
            let _ = c.wait();
        }
        if let Ok(c) = OperatorConfig::parse(&self.cfg.to_string()) {
            if let Ok(p) = placement_for(&c) {
                drop_cgroup(&p.root);
            }
        }
    }
}

/// The shipped `fastenv` binary, built into this test's own target directory.
fn fastenv_binary() -> PathBuf {
    let melt = Path::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak());
    let target = melt.ancestors().nth(2).unwrap();
    let built = Command::new(env!("CARGO"))
        .args([
            "build",
            "-p",
            "fastenv-cli",
            "--bin",
            "fastenv",
            "--target-dir",
        ])
        .arg(target)
        .current_dir(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .status()
        .unwrap();
    assert!(built.success(), "building fastenv failed");
    let bin = target.join("debug").join("fastenv");
    assert!(bin.is_file(), "no {}", bin.display());
    bin
}

/// Whether any file under `dir` holds `needle`.
fn holds(dir: &Path, needle: &[u8]) -> bool {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| match e.file_type() {
            Ok(t) if t.is_dir() => holds(&e.path(), needle),
            Ok(t) if t.is_file() => {
                std::fs::read(e.path()).is_ok_and(|b| b.windows(needle.len()).any(|w| w == needle))
            }
            _ => false,
        })
}

/// One run: its root, the shipped registry and server, and what `melt deploy` answered.
struct Run {
    // Dropped in this order: the processes before the directory they serve.
    _serve: Serve,
    root: Dir,
    deployed: (Option<i32>, String),
}

impl Run {
    /// Deploy an `initdb` job and the `postgres` service from the pinned image, each with `user_line` in its spec.
    fn new(tag: &str, user_line: &str) -> Run {
        let root = Dir::new(&format!("niu{tag}"));
        let r = root.0.clone();
        for d in ["melt", "v/data/pgdata", "registry"] {
            std::fs::create_dir_all(r.join(d)).unwrap();
        }
        for d in ["v", "v/data"] {
            std::fs::set_permissions(r.join(d), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let image = melt_runtime::ImageRef::parse(testpg::IMAGE).unwrap();
        let cached = testpg::ensure_image().expect("the pinned Postgres image");
        melt_runtime::ImageStore::open(r.join("melt/images"))
            .unwrap()
            .import_layout(&cached, &image)
            .expect("copy the image into the run's store");

        let mut registry = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
            .args(["registry", "serve", "--listen", "127.0.0.1:0", "--store"])
            .arg(r.join("registry"))
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(r.join("registry.log")).unwrap())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(registry.stdout.take().unwrap()).lines();
        let node = lines
            .find_map(|l| l.unwrap().strip_prefix("listening: ").map(str::to_owned))
            .expect("the registry says where it listens");
        // The pipe stays read, so the registry never writes into a closed one.
        std::thread::spawn(move || lines.for_each(drop));
        // The guard from here on: a failed assertion below leaves no process behind.
        let mut serve = Serve {
            children: vec![registry],
            cfg: Value::Null,
        };

        let volume = json!({"id": "pgdata", "owner": PRINCIPAL, "scope": format!("{DEPLOYMENT}/postgres"),
            "byte_budget": 1u64 << 30, "inode_budget": 100_000, "retain": "retain",
            "shared_readonly": false, "generation": 0, "attachments": []});
        std::fs::write(
            r.join("v/volumes.json"),
            json!({"version": 1, "volumes": {"pgdata": volume}}).to_string(),
        )
        .unwrap();
        let cfg = json!({
            "state_dir": r.join("op"),
            "cgroup_root": format!("fe-niu{tag}-{}", std::process::id()),
            "images": {
                "cache_dir": r.join("cache"), "node_registry": format!("http://{node}"),
                "policy_revision": 1,
                "principals": {PRINCIPAL: [format!("{node}/library/postgres")]},
                "max_bytes": 1u64 << 31, "max_files": 200_000, "max_secs": 600,
            },
            "volumes": {"dir": r.join("v")},
            "capture": {"max_raw_bytes": 1u64 << 20},
            "relay": [{"name": "pg-health", "class": "health",
                       "to": {"kind": "job_port", "port": 6543}, "slots": 8,
                       "max_buffer_bytes": 65536, "health_paths": []}],
            "controllers": {PRINCIPAL: {
                "ops": ["capabilities", "status", "operation", "pull", "create", "prepare",
                        "activate", "replace", "stop", "remove", "snapshot", "events", "logs"],
                "deployments": [DEPLOYMENT], "services": ["initdb", "postgres"],
                "images": [image.digest().to_string()],
                "mounts": ["pgdata"], "profiles": ["native-worker"], "tiers": ["grant"],
                "ceilings": {"memory_bytes": 1u64 << 40, "cpus": 8_000, "pids": 4_096,
                             "disk_bytes": 1u64 << 40, "wall_clock_secs": 86_400},
            }},
        });
        std::fs::write(r.join("op.json"), cfg.to_string()).unwrap();
        serve.cfg = cfg.clone();
        let fastenv = fastenv_binary();
        let spawn = |args: &[&str], log: &str| {
            Command::new(&fastenv)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(std::fs::File::create(r.join(log)).unwrap())
                .spawn()
                .unwrap()
        };
        let (op, v1) = (r.join("op.json"), r.join("v1.sock"));
        let (op, v1) = (op.to_str().unwrap(), v1.to_str().unwrap());
        serve.children.push(spawn(
            &["serve", "--wire-config", op, "--wire-socket", v1],
            "serve.log",
        ));
        serve
            .children
            .push(spawn(&["watchdog", "--wire-config", op], "watchdog.log"));
        let operator = operator_socket(&OperatorConfig::parse(&cfg.to_string()).unwrap());
        let until = Instant::now() + Duration::from_secs(30);
        while !(operator.exists() && Path::new(v1).exists()) {
            if let Some(st) = serve.children[1].try_wait().unwrap() {
                let log = std::fs::read_to_string(r.join("serve.log")).unwrap_or_default();
                panic!("fastenv serve exited {st}: {log}");
            }
            assert!(Instant::now() < until, "fastenv serve opened no sockets");
            std::thread::sleep(Duration::from_millis(50));
        }
        // Recovery marks the authority ready a moment after the sockets open.
        std::thread::sleep(Duration::from_millis(500));

        let limits = "    profile: native-worker\n    limits: {memory_mb: 512, pids: 128, cpu_millis: 1000, disk_mb: 512}\n";
        let spec = r.join("deploy.yaml");
        std::fs::write(
            &spec,
            format!(
                "release: r1\nprovider: fastenv\ntier: grant\nfastenv: {{socket: {r}/v1.sock, token_file: {r}/token, deployment: {DEPLOYMENT}, registry: 'http://{node}'}}\nruntime:\n  root: {r}/melt\n  cgroup: /sys/fs/cgroup/melt\njobs:\n  - name: initdb\n    image: {pg}\n{user_line}    entrypoint: [/usr/lib/postgresql/16/bin/initdb]\n    args: [-D, {PG_DATA}, -U, postgres, -A, trust, -E, UTF8, --locale=C]\n    volumes_of: postgres\n    volumes: {{pgdata: {PG_DATA}}}\n    timeout_secs: 180\n{limits}services:\n  - name: postgres\n    after: [initdb]\n    image: {pg}\n{user_line}    entrypoint: [/usr/lib/postgresql/16/bin/postgres]\n    args: [-D, {PG_DATA}, -c, listen_addresses=127.0.0.1, -p, '6543', -c, unix_socket_directories=, -c, dynamic_shared_memory_type=mmap]\n    volumes: {{pgdata: {PG_DATA}}}\n    health: {{kind: tcp, port: 6543, deadline_secs: 120}}\n{limits}",
                r = r.display(),
                pg = testpg::IMAGE,
            ),
        )
        .unwrap();
        let out = Command::new(&fastenv)
            .arg("run-enrolled")
            .arg("--wire-config")
            .arg(r.join("op.json"))
            .args(["--principal", PRINCIPAL, "--out"])
            .arg(r.join("token"))
            .arg("--")
            .arg(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
            .arg("deploy")
            .arg(&spec)
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        println!("melt deploy exited {:?}:\n{text}", out.status.code());
        Run {
            _serve: serve,
            root,
            deployed: (out.status.code(), text),
        }
    }

    /// Whether the server's state, which holds the capture of every job's output, holds `needle`.
    fn output_holds(&self, needle: &str) -> bool {
        holds(&self.root.0.join("op"), needle.as_bytes())
    }

    fn pg_version(&self) -> PathBuf {
        self.root.0.join("v/data/pgdata/PG_VERSION")
    }
}

#[test]
fn grant_host_initdb_runs_as_the_postgres_user_of_the_upstream_image() {
    let name = "grant_host_initdb_runs_as_the_postgres_user_of_the_upstream_image";
    if !host_ready(name) {
        return;
    }
    let run = Run::new("ok", "    user: postgres\n");
    let (code, text) = &run.deployed;
    assert_eq!(*code, Some(0), "{text}");
    assert!(text.contains("job initdb: ran to exit 0"), "{text}");
    assert!(text.contains("postgres: healthy"), "{text}");
    // initdb looked its uid up in the image's passwd file and found the user the spec names.
    assert!(
        run.output_holds("will be owned by user \"postgres\""),
        "initdb did not name its user"
    );
    assert!(!run.output_holds(NO_ENTRY));
    // The mapping grants nothing on the host: what the job made is this uid's.
    let made = std::fs::metadata(run.pg_version()).expect("initdb wrote PG_VERSION");
    assert_eq!(made.uid(), std::fs::metadata("/proc/self").unwrap().uid());
}

/// Defeat run: the same deploy with no `user:` runs `initdb` as the host uid, which the image does not name.
#[test]
fn grant_host_defeat_without_user_the_upstream_initdb_finds_no_passwd_entry() {
    let name = "grant_host_defeat_without_user_the_upstream_initdb_finds_no_passwd_entry";
    if !host_ready(name) {
        return;
    }
    let run = Run::new("no", "");
    let (code, text) = &run.deployed;
    assert_ne!(*code, Some(0), "{text}");
    assert!(run.output_holds(NO_ENTRY), "{text}");
    assert!(!run.pg_version().exists());
}
