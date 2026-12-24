//! A native `melt deploy` of a `layout` service and a job from an upstream image, through the shipped
//! `fastenv serve` (feature `melt-deploy-imports-upstream-images-into-node-registry`).
//!
//! Canonical docs: "Native replacements" in `melt/docs/design/deploy.md` and "The node registry pull, as
//! implemented" in `crates/fastenv/docs/service-seam.md`.
//!
//! REAL: the shipped `melt image build` and `melt deploy`; the shipped `fastenv serve` and `fastenv watchdog` with
//! the installed `fastenv-ns`, its relay and pinned trees; the shipped `fastenv run-enrolled`, which runs
//! `melt deploy` with a deploy token. The upstream registry is a TLS registry in this test process, trusted through
//! `SSL_CERT_FILE`. The node registry is a stand-in in this test process that accepts pushes. Its image holds a
//! two-platform index whose job program is reached through an absolute symlink.
//!
//! With `FASTENV_HOST_GRANT=1` on a host with a delegated cgroup v2 subtree (`grant_host_*`) the tests run, and a
//! missing prerequisite fails them. Elsewhere they print `not run:`. With `MELT_UPSTREAM_REAL=1` the advisory test
//! pulls the carbonext postgres digest from Docker Hub. All three are named in `ci/not-run-in-ci.tsv`. Advisory
//! developer-host evidence, never protected-runner proof.

mod support_registry;

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fastenv::backend::ImageRef;
use fastenv::conformance::registry_stand_in::job_root_layer;
use fastenv::socket_grant::AdmittedAuthority;
use fastenv::wire_serve::{
    operator_socket, placement_for, server_config, CgroupPlacement, OperatorConfig,
};
use serde_json::{json, Value};
use support_registry::{sha, two_platform_image, Upstream, UpstreamImage};

const PRINCIPAL: &str = "melt-deploy";
const DEPLOYMENT: &str = "upstream-import";
/// The job computes it, so the text is in no spec, image or request.
const GREETING: &str = "greeting-from-upstream-42";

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

// ---- the node registry stand-in ----------------------------------------------------------------

/// Keeps what it is sent, checks each digest and serves it back.
#[derive(Clone)]
struct NodeRegistry {
    port: u16,
    blobs: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
}

impl NodeRegistry {
    fn start() -> NodeRegistry {
        let l = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let reg = NodeRegistry {
            port: l.local_addr().unwrap().port(),
            blobs: Arc::default(),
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
        let mut parts = line.trim_end().split(' ');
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

/// An upstream image with this host's `/bin/sh` and, in a second layer, `/usr/local/bin/greet`, an absolute link
/// to it.
fn upstream_image() -> UpstreamImage {
    let base = job_root_layer(&["/bin/sh"]).unwrap();
    let mut top = tar::Builder::new(Vec::new());
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(tar::EntryType::Symlink);
    h.set_mode(0o777);
    h.set_size(0);
    top.append_link(&mut h, "usr/local/bin/greet", "/bin/sh")
        .unwrap();
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(&top.into_inner().unwrap()).unwrap();
    two_platform_image(&[base, gz.finish().unwrap()])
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

/// One run: the images, both registries, the run's own root and the shipped server started with `serve_env`.
struct Run {
    // Dropped in this order: the server before the directories it serves.
    _serve: Serve,
    root: Dir,
    build: Dir,
    node: NodeRegistry,
    image: UpstreamImage,
    deployed: (Option<i32>, String),
}

impl Run {
    /// Start the server with `serve_env` and run `melt deploy` through `fastenv run-enrolled`.
    fn new(tag: &str, serve_env: &[(&str, &str)]) -> Run {
        let build = Dir::new(&format!("nub-{tag}"));
        let root = Dir::new(&format!("nu{tag}"));
        let r = root.0.clone();
        std::fs::create_dir_all(r.join("melt")).unwrap();
        let fastenv = fastenv_binary();
        let (layout, app) = service_layout(&build.0);
        let node = NodeRegistry::start();
        let image = upstream_image();
        let ca = build.0.join("upstream-ca.pem");
        let upstream = Upstream::start(&image, &ca);
        let n = node.host();
        let cfg = json!({
            "state_dir": r.join("op"),
            "cgroup_root": format!("fe-nu{tag}-{}", std::process::id()),
            "images": {
                "cache_dir": r.join("cache"), "node_registry": format!("http://{n}"),
                "policy_revision": 1,
                "principals": {PRINCIPAL: [format!("{n}/acme/app"), format!("{n}/library/greeter")]},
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
                .envs(serve_env.iter().copied())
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
                "release: r1\nprovider: fastenv\ntier: grant\nfastenv: {{socket: {r}/v1.sock, token_file: {r}/token, deployment: {DEPLOYMENT}, registry: 'http://{n}'}}\nruntime:\n  root: {r}/melt\n  cgroup: /sys/fs/cgroup/melt\njobs:\n  - name: greet\n    image: {up}/library/greeter:1@{index}\n    entrypoint: [/usr/local/bin/greet, -c, 'echo greeting-from-upstream-$((6*7))']\n    timeout_secs: 60\n{limits}services:\n  - name: web\n    image: registry.example/acme/app:1@{app}\n    layout: {layout}\n    entrypoint: [/app/probe]\n    health: {{kind: http, port: 8080, path: /healthz, deadline_secs: 30}}\n{limits}",
                r = r.display(),
                up = upstream.host(),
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
            .env("SSL_CERT_FILE", &ca)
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
            build,
            node,
            image,
            deployed: (out.status.code(), text),
        }
    }
}

#[test]
fn grant_host_a_layout_and_an_upstream_image_deploy_through_the_shipped_serve() {
    let name = "grant_host_a_layout_and_an_upstream_image_deploy_through_the_shipped_serve";
    if !host_ready(name) {
        return;
    }
    let run = Run::new("ok", &[]);
    let (code, text) = &run.deployed;
    assert_eq!(*code, Some(0), "{text}");
    assert!(text.contains("web: healthy"), "{text}");
    assert!(text.contains("job greet: ran to exit 0"), "{text}");
    assert!(
        text.contains(&format!(
            "into the node registry as {}/library/greeter@{}",
            run.node.host(),
            run.image.index
        )),
        "{text}"
    );
    for d in &run.image.host {
        assert!(run.node.blobs.lock().unwrap().contains_key(d), "{d}");
    }
    for d in &run.image.other {
        assert!(!run.node.blobs.lock().unwrap().contains_key(d), "{d}");
    }
    // What the job printed is in the server's capture of its output, and in nothing the run was given.
    assert!(
        holds(&run.root.0.join("op"), GREETING.as_bytes()),
        "the job did not print its greeting"
    );
    assert!(!holds(&run.build.0, GREETING.as_bytes()));
}

#[test]
fn grant_host_defeat_without_the_link_rewrite_the_upstream_image_is_refused() {
    let name = "grant_host_defeat_without_the_link_rewrite_the_upstream_image_is_refused";
    if !host_ready(name) {
        return;
    }
    // DEFEAT (`layer_cache::Defeat::RefuseAbsoluteLinks`, debug builds): the shipped server refuses the link.
    let run = Run::new("no", &[("FASTENV_DEFEAT_REFUSE_ABSOLUTE_LINKS", "1")]);
    let (code, text) = &run.deployed;
    assert_ne!(*code, Some(0), "{text}");
    // The server's image admission, which only `prepare` runs.
    assert!(
        text.contains("refused image: unsafe-path (missing capability image-admission)"),
        "{text}"
    );
    assert!(!holds(&run.root.0.join("op"), GREETING.as_bytes()));
}

// ---- advisory: the carbonext postgres digest ----------------------------------------------------

const POSTGRES: &str = "registry-1.docker.io/library/postgres@sha256:ca0bd484cb98bf4b24eb1010e73fb3fcbd6714d240fbc1a10eea5b7dbecb641d";

#[test]
fn advisory_the_carbonext_postgres_digest_imports_and_expands() {
    let name = "advisory_the_carbonext_postgres_digest_imports_and_expands";
    if std::env::var("MELT_UPSTREAM_REAL").as_deref() != Ok("1") {
        fastenv::conformance::record_skip(
            env!("CARGO_CRATE_NAME"),
            &format!("{name}: pulls from Docker Hub, set MELT_UPSTREAM_REAL=1"),
        );
        return;
    }
    let dir = Dir::new("nur-");
    let bundle = std::env::var("SSL_CERT_FILE")
        .unwrap_or_else(|_| "/etc/ssl/certs/ca-certificates.crt".into());
    let roots = std::fs::read(&bundle).unwrap();
    let image = melt_runtime::ImageRef::parse(POSTGRES).unwrap();
    let (host, repository) = (image.registry().unwrap(), image.repository().unwrap());
    let upstream =
        melt_runtime::Registry::new(host, melt_runtime::Trust::Authority(roots)).unwrap();
    let store = melt_runtime::ImageStore::open(dir.0.join("images")).unwrap();
    store.pull(&upstream, &image).expect("pull from Docker Hub");
    let node = NodeRegistry::start();
    melt_runtime::Registry::new(&node.host(), melt_runtime::Trust::PlainHttp)
        .unwrap()
        .push_host_image(store.root(), repository, image.digest())
        .expect("push into the node registry");
    // fastenv's LayerCache, through the admission the operator file wires.
    let repo = format!("{}/{repository}", node.host());
    let cfg = OperatorConfig::parse(
        &json!({"state_dir": dir.0.join("op"),
            "images": {"cache_dir": dir.0.join("cache"),
                "node_registry": format!("http://{}", node.host()), "policy_revision": 1,
                "principals": {PRINCIPAL: [repo]},
                "max_bytes": 1u64 << 32, "max_files": 200_000, "max_secs": 600}})
        .to_string(),
    )
    .unwrap();
    let placement = CgroupPlacement {
        root: "/cg".into(),
        reported: "/r".into(),
    };
    let admission = server_config(&cfg, "boot", &placement)
        .unwrap()
        .images
        .unwrap();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let authority = AdmittedAuthority {
        token_id: "t".into(),
        principal: PRINCIPAL.into(),
        incarnation: None,
        job: "j".into(),
        svc_gen: "1".into(),
        // SAFETY: getuid cannot fail.
        host_uid: unsafe { libc::getuid() },
        images: [image.digest().to_string()].into(),
        expires_ms: now.as_millis() as u64 + 900_000,
    };
    let wanted = ImageRef {
        repository: repo,
        digest: image.digest().to_string(),
    };
    admission
        .admit(&authority, &wanted, "inc-1", now.as_secs())
        .unwrap_or_else(|why| panic!("fastenv refuses the image: {why}"));
    let root = admission
        .job_root("inc-1", true)
        .unwrap()
        .expect("a pinned tree");
    assert!(root.join("usr/lib/postgresql/16/bin/postgres").is_file());
    println!("passed: {POSTGRES} imported and expanded");
}
