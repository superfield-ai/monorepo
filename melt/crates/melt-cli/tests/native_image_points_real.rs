//! A native `melt deploy` of a `layout` image with a secret, a volume and a broker volume, through the shipped
//! `fastenv serve` (feature `melt-image-build-writes-native-mount-points`).
//!
//! Canonical docs: "Building an image" and "Native replacements" in `melt/docs/design/deploy.md`.
//!
//! REAL: the shipped `melt image build` and `melt deploy`; the shipped `fastenv serve` and `fastenv watchdog` with
//! the installed `fastenv-ns`, its relay and pinned trees; the shipped `fastenv run-enrolled`, which runs
//! `melt deploy` with a deploy token. The node registry is a stand-in in this test process that accepts pushes. The
//! broker is a unix socket this test listens on, not a CCSD broker.
//!
//! The image is built with `--points-from` before the run's temporary root exists, so it can hold no host path of
//! the run. The job's image is shaped as an upstream image: pushed to the node registry by this test, never built by
//! melt, and it holds its own mount point.
//!
//! With `FASTENV_HOST_GRANT=1` on a host with a delegated cgroup v2 subtree (`grant_host_*`) the tests run, and a
//! missing prerequisite fails them. Elsewhere they print `not run:`. Both are named in `ci/not-run-in-ci.tsv`.
//! Advisory developer-host evidence, never protected-runner proof.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fastenv::conformance::registry_stand_in::job_root_layer_with;
use fastenv::wire_serve::{operator_socket, placement_for, OperatorConfig};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};

const PRINCIPAL: &str = "melt-deploy";
const DEPLOYMENT: &str = "image-points";
const SECRET: &str = "s3cret-from-the-host-file";
const PORT: u16 = 6543;
const MANIFEST_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";

/// The service: it reads its secret, writes it into its volume, sends it to the socket in its broker volume, and
/// only then serves its health check.
const PROBE: &str = r#"
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;

fn main() {
    let secret = std::fs::read("/run/secrets/token").expect("read the secret");
    std::fs::write("/var/lib/data/written", &secret).expect("write into the volume");
    let socket = format!(
        "{}/.s.PGSQL.{}",
        std::env::var("MELT_DB_HOST").expect("MELT_DB_HOST"),
        std::env::var("MELT_DB_PORT").expect("MELT_DB_PORT"),
    );
    UnixStream::connect(&socket)
        .and_then(|mut s| s.write_all(&secret))
        .expect("send through the broker volume");
    let listener = std::net::TcpListener::bind("0.0.0.0:8080").expect("listen");
    for conn in listener.incoming() {
        let Ok(mut conn) = conn else { continue };
        let _ = conn.read(&mut [0u8; 1024]);
        let _ = conn.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    }
}
"#;

fn sha(bytes: &[u8]) -> String {
    let hex: String = Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("sha256:{hex}")
}

// ---- the node registry stand-in ----------------------------------------------------------------

#[derive(Clone)]
struct NodeRegistry {
    port: u16,
    blobs: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
    log: Arc<Mutex<Vec<String>>>,
}

impl NodeRegistry {
    fn start() -> NodeRegistry {
        let l = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let reg = NodeRegistry {
            port: l.local_addr().unwrap().port(),
            blobs: Arc::default(),
            log: Arc::default(),
        };
        let r = reg.clone();
        std::thread::spawn(move || {
            for conn in l.incoming().flatten() {
                r.answer(conn);
            }
        });
        reg
    }

    fn host(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    fn answer(&self, mut conn: std::net::TcpStream) {
        let mut r = BufReader::new(conn.try_clone().unwrap());
        let mut line = String::new();
        if r.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let mut len = 0usize;
        loop {
            let mut h = String::new();
            if r.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                break;
            }
            if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                len = v.trim().parse().unwrap();
            }
        }
        let mut body = vec![0u8; len];
        r.read_exact(&mut body).unwrap();
        let line = line.trim_end().to_owned();
        self.log.lock().unwrap().push(line.clone());
        let mut parts = line.split(' ');
        let (method, path) = (parts.next().unwrap(), parts.next().unwrap());
        let last = path.rsplit('/').next().unwrap();
        let mut blobs = self.blobs.lock().unwrap();
        let (status, extra, out): (&str, String, Vec<u8>) = match method {
            "HEAD" | "GET" => match blobs.get(last) {
                Some(b) => ("200 OK", String::new(), b.clone()),
                None => ("404 Not Found", String::new(), Vec::new()),
            },
            "POST" => ("202 Accepted", format!("Location: {path}u\r\n"), Vec::new()),
            "PUT" => {
                let d = path.split_once("?digest=").map_or(last, |(_, d)| d);
                if sha(&body) == d {
                    blobs.insert(d.to_owned(), body);
                    ("201 Created", String::new(), Vec::new())
                } else {
                    ("400 Bad Request", String::new(), Vec::new())
                }
            }
            _ => ("405 Method Not Allowed", String::new(), Vec::new()),
        };
        let _ = write!(
            conn,
            "HTTP/1.1 {status}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n",
            out.len()
        );
        if method != "HEAD" {
            let _ = conn.write_all(&out);
        }
    }

    /// Hold an image shaped as an upstream one, with `/bin/sh` and its own mount point `/data`. Returns its
    /// manifest digest.
    fn hold_upstream_image(&self) -> String {
        let layer = job_root_layer_with(&["/bin/sh"], &["data"]).unwrap();
        let config = serde_json::to_vec(&json!({"architecture": "amd64", "os": "linux",
            "rootfs": {"type": "layers", "diff_ids": []}}))
        .unwrap();
        let manifest = serde_json::to_vec(&json!({
            "schemaVersion": 2, "mediaType": MANIFEST_TYPE,
            "config": {"mediaType": "application/vnd.oci.image.config.v1+json",
                       "digest": sha(&config), "size": config.len()},
            "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
                        "digest": sha(&layer), "size": layer.len()}],
        }))
        .unwrap();
        let digest = sha(&manifest);
        let mut blobs = self.blobs.lock().unwrap();
        for b in [layer, config, manifest] {
            blobs.insert(sha(&b), b);
        }
        digest
    }
}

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

/// [`PROBE`] as one static binary under `dir`.
fn probe_binary(dir: &Path) -> PathBuf {
    let src = dir.join("probe.rs");
    std::fs::write(&src, PROBE).unwrap();
    let bin = dir.join("probe");
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
    let status = Command::new(rustc)
        .args([
            "--edition",
            "2021",
            "-C",
            "target-feature=+crt-static",
            "-o",
        ])
        .arg(&bin)
        .arg(&src)
        .status()
        .unwrap();
    assert!(status.success(), "building the static probe failed");
    bin
}

/// The spec of one run whose host files live under `root`.
fn spec_text(root: &Path, node: &str, tool: &str, app: &str, layout: &Path) -> String {
    let r = root.display();
    let limits = "    profile: native-worker\n    limits: {memory_mb: 256, pids: 64, cpu_millis: 1000, disk_mb: 64}\n";
    format!(
        "release: r1\nprovider: fastenv\ntier: grant\nfastenv: {{socket: {r}/v1.sock, token_file: {r}/token, deployment: {DEPLOYMENT}, registry: 'http://{node}'}}\nruntime:\n  root: {r}/melt\n  cgroup: /sys/fs/cgroup/melt\njobs:\n  - name: seed\n    image: {node}/library/tool@{tool}\n    entrypoint: [/bin/sh, -c, 'echo seeded > /data/seeded']\n    volumes: {{seed: /data}}\n    timeout_secs: 60\n{limits}services:\n  - name: web\n    image: registry.example/acme/app:1@{app}\n    layout: {layout}\n    entrypoint: [/app/probe]\n    secrets: {{token: {r}/secrets/token}}\n    volumes: {{data: /var/lib/data}}\n    database: {{role: app_rw, name: app, endpoint: {r}/v/data/pg, socket: {PORT}, volume: pg}}\n    health: {{kind: http, port: 8080, path: /healthz, deadline_secs: 30}}\n{limits}",
        layout = layout.display()
    )
}

/// Everything one run needs: the images, then the run's own root, the registry and the shipped server.
struct Host {
    // Dropped in this order: the server before the directories it serves.
    serve: Option<Serve>,
    root: Option<Dir>,
    build: Dir,
    registry: NodeRegistry,
    fastenv: PathBuf,
    probe: PathBuf,
    tool: String,
    tag: String,
}

impl Host {
    fn new(tag: &str) -> Host {
        let build = Dir::new(&format!("nib-{tag}"));
        let registry = NodeRegistry::start();
        let tool = registry.hold_upstream_image();
        let probe = probe_binary(&build.0);
        Host {
            serve: None,
            root: None,
            fastenv: fastenv_binary(),
            build,
            registry,
            probe,
            tool,
            tag: tag.to_owned(),
        }
    }

    /// `melt image build` of the probe into `<build>/<name>`. `points` builds with `--points-from` a spec whose host
    /// paths name a directory that does not exist. Returns the layout and its digest.
    fn image(&self, name: &str, points: bool, extra: &[&str]) -> (PathBuf, String) {
        let layout = self.build.0.join(name);
        let mut c = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak());
        c.args(["image", "build", "--binary"])
            .arg(&self.probe)
            .arg("--out")
            .arg(&layout)
            .args(extra);
        if points {
            let absent = self.build.0.join("no-run-root-yet");
            let spec = self.build.0.join("points.yaml");
            let zero = format!("sha256:{}", "0".repeat(64));
            std::fs::write(
                &spec,
                spec_text(&absent, &self.registry.host(), &self.tool, &zero, &layout),
            )
            .unwrap();
            c.arg("--points-from")
                .arg(&spec)
                .args(["--repository", "registry.example/acme/app"]);
            assert!(!absent.exists() && self.root.is_none());
        }
        let out = c.output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            out.status.success(),
            "{text}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let digest = text
            .lines()
            .find_map(|l| l.strip_prefix("digest: "))
            .expect("a digest line")
            .to_owned();
        (layout, digest)
    }

    /// Make the run's root, its secret and registered volumes, and start the shipped `fastenv serve` for the images
    /// `apps`.
    fn start(&mut self, apps: &[&str]) -> PathBuf {
        let root = Dir::new(&format!("nip-{}", self.tag));
        let r = root.0.clone();
        for d in ["secrets", "melt", "v/data/data", "v/data/pg", "v/data/seed"] {
            std::fs::create_dir_all(r.join(d)).unwrap();
        }
        for d in ["v", "v/data"] {
            std::fs::set_permissions(r.join(d), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        std::fs::write(r.join("secrets/token"), SECRET).unwrap();
        let volume = |id: &str, scope: &str| {
            json!({"id": id, "owner": PRINCIPAL, "scope": format!("{DEPLOYMENT}/{scope}"),
                   "byte_budget": 1 << 20, "inode_budget": 1000, "retain": "retain",
                   "shared_readonly": false, "generation": 0, "attachments": []})
        };
        std::fs::write(
            r.join("v/volumes.json"),
            json!({"version": 1, "volumes": {"data": volume("data", "web"),
                   "pg": volume("pg", "web"), "seed": volume("seed", "seed")}})
            .to_string(),
        )
        .unwrap();
        let node = self.registry.host();
        let mut images: Vec<&str> = apps.to_vec();
        images.push(&self.tool);
        let cfg = json!({
            "state_dir": r.join("op"),
            "cgroup_root": format!("fe-nip-{}-{}", self.tag, std::process::id()),
            "images": {
                "cache_dir": r.join("cache"), "node_registry": format!("http://{node}"),
                "policy_revision": 1,
                "principals": {PRINCIPAL: [format!("{node}/acme/app"), format!("{node}/library/tool")]},
                "max_bytes": 1u64 << 30, "max_files": 100_000, "max_secs": 120,
            },
            "volumes": {"dir": r.join("v")},
            "capture": {"max_raw_bytes": 1u64 << 20},
            "relay": [{"name": "web-health", "class": "health",
                       "to": {"kind": "job_port", "port": 8080}, "slots": 8,
                       "max_buffer_bytes": 65536, "health_paths": ["/healthz"]}],
            "controllers": {PRINCIPAL: {
                "ops": ["capabilities", "status", "operation", "pull", "create", "prepare",
                        "activate", "replace", "stop", "remove", "snapshot", "events", "logs"],
                "deployments": [DEPLOYMENT], "services": ["web", "seed"], "images": images,
                "mounts": ["data", "pg", "seed"], "profiles": ["native-worker"], "tiers": ["grant"],
                "ceilings": {"memory_bytes": 1u64 << 40, "cpus": 8_000, "pids": 4_096,
                             "disk_bytes": 1u64 << 40, "wall_clock_secs": 86_400},
            }},
        });
        std::fs::write(r.join("op.json"), cfg.to_string()).unwrap();
        let spawn = |args: &[&str], log: &str| {
            Command::new(&self.fastenv)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(std::fs::File::create(r.join(log)).unwrap())
                .spawn()
                .unwrap()
        };
        let (op, v1) = (r.join("op.json"), r.join("v1.sock"));
        let (op, v1) = (op.to_str().unwrap(), v1.to_str().unwrap());
        let mut serve = Serve {
            children: vec![
                spawn(
                    &["serve", "--wire-config", op, "--wire-socket", v1],
                    "serve.log",
                ),
                spawn(&["watchdog", "--wire-config", op], "watchdog.log"),
            ],
            cfg: cfg.clone(),
        };
        let operator = operator_socket(&OperatorConfig::parse(&cfg.to_string()).unwrap());
        let until = Instant::now() + Duration::from_secs(30);
        while !(operator.exists() && Path::new(v1).exists()) {
            if let Some(st) = serve.children[0].try_wait().unwrap() {
                let log = std::fs::read_to_string(r.join("serve.log")).unwrap_or_default();
                panic!("fastenv serve exited {st}: {log}");
            }
            assert!(Instant::now() < until, "fastenv serve opened no sockets");
            std::thread::sleep(Duration::from_millis(50));
        }
        // Recovery marks the authority ready a moment after the sockets open.
        std::thread::sleep(Duration::from_millis(500));
        self.serve = Some(serve);
        self.root = Some(root);
        r
    }

    /// `fastenv run-enrolled -- melt deploy <spec>` for the service image `app` from `layout`.
    fn deploy(&self, layout: &Path, app: &str, env: &[(&str, &str)]) -> (Option<i32>, String) {
        let r = &self.root.as_ref().expect("started").0;
        let spec = r.join("deploy.yaml");
        std::fs::write(
            &spec,
            spec_text(r, &self.registry.host(), &self.tool, app, layout),
        )
        .unwrap();
        let out: Output = Command::new(&self.fastenv)
            .arg("run-enrolled")
            .arg("--wire-config")
            .arg(r.join("op.json"))
            .args(["--principal", PRINCIPAL, "--out"])
            .arg(r.join("token"))
            .arg("--")
            .arg(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
            .arg("deploy")
            .arg(&spec)
            .envs(env.iter().copied())
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        println!("melt deploy exited {:?}:\n{text}", out.status.code());
        (out.status.code(), text)
    }

    /// How many files of the server's state directory, its journal included, hold `needle`.
    fn server_state_holds(&self, needle: &str) -> usize {
        fn count(dir: &Path, needle: &[u8]) -> usize {
            std::fs::read_dir(dir)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| match e.file_type() {
                    Ok(t) if t.is_dir() => count(&e.path(), needle),
                    Ok(t) if t.is_file() => usize::from(
                        std::fs::read(e.path())
                            .is_ok_and(|b| b.windows(needle.len()).any(|w| w == needle)),
                    ),
                    _ => 0,
                })
                .sum()
        }
        let r = &self.root.as_ref().expect("started").0;
        count(&r.join("op"), needle.as_bytes())
    }
}

#[test]
fn grant_host_a_layout_with_a_secret_and_a_volume_deploys_through_the_shipped_serve() {
    let name = "grant_host_a_layout_with_a_secret_and_a_volume_deploys_through_the_shipped_serve";
    if !host_ready(name) {
        return;
    }
    let mut host = Host::new("ok");
    let (layout, app) = host.image("layout", true, &[]);
    let root = host.start(&[&app]);
    let broker = UnixListener::bind(root.join(format!("v/data/pg/.s.PGSQL.{PORT}"))).unwrap();
    let received = Arc::new(Mutex::new(Vec::new()));
    let seen = received.clone();
    std::thread::spawn(move || {
        for conn in broker.incoming().flatten() {
            let mut conn = conn;
            let mut bytes = Vec::new();
            let _ = conn.read_to_end(&mut bytes);
            seen.lock().unwrap().push(bytes);
        }
    });
    let (code, text) = host.deploy(&layout, &app, &[]);
    assert_eq!(code, Some(0), "{text}");
    assert!(text.contains("web: healthy"), "{text}");
    assert!(text.contains("job seed: ran to exit 0"), "{text}");
    assert_eq!(
        std::fs::read_to_string(root.join("v/data/data/written")).unwrap(),
        SECRET,
        "the service wrote its secret into its volume"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("v/data/seed/seeded")).unwrap(),
        "seeded\n"
    );
    let until = Instant::now() + Duration::from_secs(10);
    while received.lock().unwrap().is_empty() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        received.lock().unwrap().first().map(Vec::as_slice),
        Some(SECRET.as_bytes()),
        "the service reached the broker socket through MELT_DB_HOST"
    );
    // The control of the defeat run's journal check: a create is found in the server's state.
    assert!(host.server_state_holds(&app) > 0);
}

#[test]
fn grant_host_defeat_a_layout_built_without_points_is_refused_by_melt_and_never_reaches_the_server()
{
    let name = "grant_host_defeat_a_layout_built_without_points_is_refused_by_melt_and_never_reaches_the_server";
    if !host_ready(name) {
        return;
    }
    let mut host = Host::new("no");
    let (bare, bare_app) = host.image("bare", false, &[]);
    // Every mount point and no secret file, so the server's refusal is the delivered file's.
    let (dirs, dirs_app) = host.image(
        "dirs",
        false,
        &[
            "--mount-dir",
            "/var/lib/data",
            "--mount-dir",
            "/run/melt-db/pg",
        ],
    );
    let root = host.start(&[&bare_app, &dirs_app]);
    let _broker = UnixListener::bind(root.join(format!("v/data/pg/.s.PGSQL.{PORT}"))).unwrap();
    for (layout, app) in [(&bare, &bare_app), (&dirs, &dirs_app)] {
        let (code, text) = host.deploy(layout, app, &[]);
        assert_eq!(code, Some(2), "{text}");
        assert!(
            text.contains("refused: services.web.secrets.token: ")
                && text.contains("/run/secrets/token"),
            "{text}"
        );
        assert_eq!(
            host.server_state_holds(app),
            0,
            "a create reached the server"
        );
    }
    assert!(
        host.registry.log.lock().unwrap().is_empty(),
        "a push was made"
    );
    // DEFEAT (`NativeDefeat::SkipPointsCheck`, debug builds): the same deploy goes through melt, and the shipped
    // server is the one that refuses it.
    let (code, text) = host.deploy(&dirs, &dirs_app, &[("MELT_DEFEAT_SKIP_POINTS_CHECK", "1")]);
    assert_ne!(code, Some(0), "{text}");
    assert!(
        text.contains("files.path") && text.contains("file-delivery"),
        "{text}"
    );
    assert!(host.server_state_holds(&dirs_app) > 0);
}
