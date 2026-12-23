//! A native `melt deploy` that pushes to a running `melt registry serve`, run by the shipped `fastenv serve`
//! pulling from it (feature `melt-registry-serve-accepts-digest-push`).
//!
//! Canonical docs: "Node registry" in `melt/docs/design/deploy.md` and "The node registry pull, as implemented" in
//! `crates/fastenv/docs/service-seam.md`.
//!
//! REAL: the shipped `melt registry serve`, `melt image build` and `melt deploy`; the shipped `fastenv serve` and
//! `fastenv watchdog` with the installed `fastenv-ns`, its relay and pinned trees; the shipped
//! `fastenv run-enrolled`, which runs `melt deploy` with a deploy token. The service is a layout image `melt deploy`
//! pushes. The job's image is shaped as an upstream image, a two-platform index, which this test pushes under the
//! node registry's name before the deploy. The defeat run puts a stand-in in the registry's place that answers every
//! write 405, as flowd's pull-only registry does.
//!
//! With `FASTENV_HOST_GRANT=1` on a host with a delegated cgroup v2 subtree (`grant_host_*`) the tests run, and a
//! missing prerequisite fails them. Elsewhere they print `not run:`. Both are named in `ci/not-run-in-ci.tsv`.
//! Advisory developer-host evidence, never protected-runner proof.

// Only the image builder is used here, not the TLS upstream registry.
#[allow(dead_code)]
mod support_registry;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fastenv::conformance::registry_stand_in::job_root_layer;
use fastenv::wire_serve::{operator_socket, placement_for, OperatorConfig};
use melt_runtime::{Digest, Registry, Trust};
use serde_json::{json, Value};
use support_registry::{two_platform_image, UpstreamImage};

const PRINCIPAL: &str = "melt-deploy";
const DEPLOYMENT: &str = "registry-serve";
/// The job computes it, so the text is in no spec, image or request.
const GREETING: &str = "greeting-through-the-node-registry-42";

/// The service: it serves its health check.
const PROBE: &str = r#"
use std::io::{Read, Write};

fn main() {
    let listener = std::net::TcpListener::bind("0.0.0.0:8080").expect("listen");
    for conn in listener.incoming() {
        let Ok(mut conn) = conn else { continue };
        let _ = conn.read(&mut [0u8; 1024]);
        let _ = conn.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    }
}
"#;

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

/// A running `melt registry serve`. Drop kills it.
struct MeltRegistry {
    child: Child,
    host: String,
}

impl MeltRegistry {
    fn start(store: &Path) -> MeltRegistry {
        let mut child = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
            .args(["registry", "serve", "--listen", "127.0.0.1:0", "--store"])
            .arg(store)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let host = line
            .trim_end()
            .strip_prefix("listening: ")
            .unwrap_or_else(|| panic!("no listening line, got {line:?}"))
            .to_owned();
        MeltRegistry { child, host }
    }
}

impl Drop for MeltRegistry {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A pull-only registry: it holds nothing and answers every write 405. Returns its address and the request lines
/// it was sent.
fn pull_only() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let host = listener.local_addr().unwrap().to_string();
    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen = log.clone();
    std::thread::spawn(move || {
        for mut conn in listener.incoming().flatten() {
            let mut r = BufReader::new(conn.try_clone().unwrap());
            let mut line = String::new();
            if r.read_line(&mut line).unwrap_or(0) == 0 {
                continue;
            }
            let mut len = 0u64;
            loop {
                let mut h = String::new();
                if r.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                    break;
                }
                if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
            }
            let _ = std::io::copy(&mut r.take(len), &mut std::io::sink());
            let status = if line.starts_with("GET ") || line.starts_with("HEAD ") {
                "404 Not Found"
            } else {
                "405 Method Not Allowed"
            };
            seen.lock().unwrap().push(line.trim_end().to_owned());
            let _ = write!(
                conn,
                "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
        }
    });
    (host, log)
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

/// [`PROBE`] as a layout `melt image build` writes under `dir`. Returns the layout and its digest.
fn service_layout(dir: &Path) -> (PathBuf, String) {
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
    let layout = dir.join("layout");
    let out = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
        .args(["image", "build", "--binary"])
        .arg(&bin)
        .arg("--out")
        .arg(&layout)
        .output()
        .unwrap();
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

/// An upstream-shaped image with this host's `/bin/sh`, written as a layout that holds this host's platform only,
/// as a pull leaves it.
fn job_image(dir: &Path) -> (UpstreamImage, PathBuf) {
    let image = two_platform_image(&[job_root_layer(&["/bin/sh"]).unwrap()]);
    let layout = dir.join("upstream-layout");
    std::fs::create_dir_all(layout.join("blobs/sha256")).unwrap();
    std::fs::write(
        layout.join("oci-layout"),
        br#"{"imageLayoutVersion":"1.0.0"}"#,
    )
    .unwrap();
    for d in &image.host {
        let hex = d.strip_prefix("sha256:").unwrap();
        std::fs::write(layout.join("blobs/sha256").join(hex), &image.blobs[d]).unwrap();
    }
    (image, layout)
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

/// One run: the shipped server naming the node registry at `node`, and `melt deploy` of a layout service and an
/// upstream-shaped job through `fastenv run-enrolled`.
struct Run {
    // Dropped in this order: the server before the directories it serves.
    _serve: Serve,
    root: Dir,
    app: String,
    deployed: (Option<i32>, String),
}

impl Run {
    fn new(tag: &str, build: &Dir, node: &str, image: &UpstreamImage) -> Run {
        let root = Dir::new(&format!("nr{tag}"));
        let r = root.0.clone();
        std::fs::create_dir_all(r.join("melt")).unwrap();
        let fastenv = fastenv_binary();
        let (layout, app) = service_layout(&build.0);
        let cfg = json!({
            "state_dir": r.join("op"),
            "cgroup_root": format!("fe-nr{tag}-{}", std::process::id()),
            "images": {
                "cache_dir": r.join("cache"), "node_registry": format!("http://{node}"),
                "policy_revision": 1,
                "principals": {PRINCIPAL: [format!("{node}/acme/app"), format!("{node}/library/greeter")]},
                "max_bytes": 1u64 << 30, "max_files": 100_000, "max_secs": 120,
            },
            "capture": {"max_raw_bytes": 1u64 << 20},
            "relay": [{"name": "web-health", "class": "health",
                       "to": {"kind": "job_port", "port": 8080}, "slots": 8,
                       "max_buffer_bytes": 65536, "health_paths": ["/healthz"]}],
            "controllers": {PRINCIPAL: {
                "ops": ["capabilities", "status", "operation", "pull", "create", "prepare",
                        "activate", "replace", "stop", "remove", "snapshot", "events", "logs"],
                "deployments": [DEPLOYMENT], "services": ["web", "greet"],
                "images": [app, image.index],
                "mounts": [], "profiles": ["native-worker"], "tiers": ["grant"],
                "ceilings": {"memory_bytes": 1u64 << 40, "cpus": 8_000, "pids": 4_096,
                             "disk_bytes": 1u64 << 40, "wall_clock_secs": 86_400},
            }},
        });
        std::fs::write(r.join("op.json"), cfg.to_string()).unwrap();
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

        let limits = "    profile: native-worker\n    limits: {memory_mb: 256, pids: 64, cpu_millis: 1000, disk_mb: 64}\n";
        let spec = r.join("deploy.yaml");
        std::fs::write(
            &spec,
            format!(
                "release: r1\nprovider: fastenv\ntier: grant\nfastenv: {{socket: {r}/v1.sock, token_file: {r}/token, deployment: {DEPLOYMENT}, registry: 'http://{node}'}}\nruntime:\n  root: {r}/melt\n  cgroup: /sys/fs/cgroup/melt\njobs:\n  - name: greet\n    image: {node}/library/greeter@{index}\n    entrypoint: [/bin/sh, -c, 'echo greeting-through-the-node-registry-$((6*7))']\n    timeout_secs: 60\n{limits}services:\n  - name: web\n    image: registry.example/acme/app:1@{app}\n    layout: {layout}\n    entrypoint: [/app/probe]\n    health: {{kind: http, port: 8080, path: /healthz, deadline_secs: 30}}\n{limits}",
                r = r.display(),
                index = image.index,
                layout = layout.display(),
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
            app,
            deployed: (out.status.code(), text),
        }
    }
}

#[test]
fn grant_host_melt_deploy_pushes_to_melt_registry_serve_and_the_shipped_serve_runs_it() {
    let name = "grant_host_melt_deploy_pushes_to_melt_registry_serve_and_the_shipped_serve_runs_it";
    if !host_ready(name) {
        return;
    }
    let build = Dir::new("nrb-ok");
    let node = MeltRegistry::start(&build.0.join("registry"));
    let (image, upstream_layout) = job_image(&build.0);
    Registry::new(&node.host, Trust::PlainHttp)
        .unwrap()
        .push_host_image(
            &upstream_layout,
            "library/greeter",
            &Digest::parse(&image.index).unwrap(),
        )
        .expect("push the job's image beforehand");
    let run = Run::new("ok", &build, &node.host, &image);
    let (code, text) = &run.deployed;
    assert_eq!(*code, Some(0), "{text}");
    assert!(text.contains("web: healthy"), "{text}");
    assert!(text.contains("job greet: ran to exit 0"), "{text}");
    // The deploy pushed the layout into the running registry.
    let client = Registry::new(&node.host, Trust::PlainHttp).unwrap();
    assert!(client
        .has_manifest("acme/app", &Digest::parse(&run.app).unwrap())
        .unwrap());
    // What the job printed is in the server's capture of its output.
    assert!(
        holds(&run.root.0.join("op"), GREETING.as_bytes()),
        "the job did not print its greeting"
    );
}

#[test]
fn grant_host_defeat_a_pull_only_registry_refuses_the_push() {
    let name = "grant_host_defeat_a_pull_only_registry_refuses_the_push";
    if !host_ready(name) {
        return;
    }
    // DEFEAT: the registry the spec names takes no write, as flowd's does.
    let build = Dir::new("nrb-no");
    let (node, log) = pull_only();
    let (image, _) = job_image(&build.0);
    let run = Run::new("no", &build, &node, &image);
    let (code, text) = &run.deployed;
    assert_eq!(*code, Some(1), "{text}");
    assert!(text.contains("nothing was changed"), "{text}");
    assert!(text.contains("status code 405"), "{text}");
    assert!(
        log.lock()
            .unwrap()
            .iter()
            .any(|l| l.starts_with("POST /v2/acme/app/blobs/uploads/")),
        "the deploy never tried to push"
    );
    assert!(!holds(&run.root.0.join("op"), GREETING.as_bytes()));
}
